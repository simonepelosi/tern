//! The fit pass and what follows layout: reveals, scroll requests, focus,
//! clip fades and the fits of measured kinds (see the module docs).

use super::*;

/// Limit list viewports, not their data. Measure the pane before Summon's clip:
/// opening a menu must not itself switch the menu to a different row budget.
pub(super) fn fit_popup_rows(cx: &mut Cx<'_>) -> bool {
	let layer = cx.st.regions[2];
	let rows = if cx.env.phone || cx.st.look.skin.is_none() || cx.ui.children(layer).is_empty() {
		None
	} else {
		let pane = if cx.env.compact {
			cx.ui.closest(layer, ".tv").unwrap_or(layer)
		} else {
			layer
		};
		let size = cx.ui.box_size(pane) / cx.st.zoom;
		if size.h <= 420.0 || size.w <= 480.0 {
			Some(2)
		} else if cx.env.compact || size.w <= 800.0 || size.h <= 540.0 {
			Some(3)
		} else {
			None
		}
	};
	if rows == cx.st.popup_rows {
		return false;
	}
	cx.st.popup_rows = rows;
	cx.ui.toggle_class(layer, "sf-short-list", rows.is_some());
	if let Some(rows) = rows {
		cx.ui.style(layer).var("--sf-popup-rows", f32::from(rows));
	} else {
		cx.ui.style(layer).clear_var("--sf-popup-rows");
	}
	true
}

/// Redraws the nodes whose focus changed (editors show their caret). What the
/// focus takes is read each time: its containers' props may change alone.
pub(super) fn refocus(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	cx.st.editing.markdown_prompt = doc
		.focus()
		.and_then(|id| doc.get(id))
		.is_some_and(|node| kinds::editor::takes_markdown_prompt(doc, node));
	let focus = cx.doc().focus().map(str::to_owned);
	if focus == cx.st.editing.focus {
		return false;
	}
	let old = std::mem::replace(&mut cx.st.editing.focus, focus.clone());
	cx.st.editing.focus_moved = focus.is_some();
	for id in [old, focus].into_iter().flatten() {
		let Some(node) = cx.doc().get(&id) else {
			continue;
		};
		let Some((key, mut m)) = cx.st.nodes.remove_entry(&id) else {
			continue;
		};
		if matches!(cx.ui.node(m.el).tag(), Some(stencil_ui::Tag::Input | stencil_ui::Tag::Textarea))
		{
			if cx.st.editing.focus.as_deref() == Some(id.as_str()) {
				cx.ui.focus(m.el);
			} else if cx.ui.focused() == Some(m.el) {
				cx.ui.blur();
			}
		}
		kinds::render(cx, node, &mut m, Pass::REDRAW);
		cx.st.nodes.insert(key, m);
	}
	true
}

/// Sends the program, once its link is back, the drafts its editors kept
/// while it was lost ([`View::set_offline`], [`kinds::editor::resend`]),
/// and has those it now shows draw its text again.
pub(super) fn send_unsent(cx: &mut Cx<'_>) {
	if cx.st.host.offline {
		return;
	}
	let mut fields = Vec::new();
	for kind in [Kind::Editor, Kind::Input] {
		fields.extend(
			cx.st
				.nodes
				.entries_of_kind(kind)
				.filter(|&(_, m)| kinds::editor::unsent(m))
				.map(|(id, _)| id.clone()),
		);
	}
	let now = cx.env.now;
	for id in fields {
		let Some(program) = cx.doc().get(&id).map(Node::text) else {
			continue;
		};
		let Some(m) = cx.st.nodes.get_mut(&id) else {
			continue;
		};
		if let Some(Value::Object(mut event)) = kinds::editor::resend(m, &id, program, now) {
			event.insert("sf".into(), Value::String(cx.st.sf.clone()));
			cx.st.out.push(Output::Event(Value::Object(event)));
		}
		if !kinds::editor::unsent(m) {
			cx.st.editing.redraw.push(id);
		}
	}
	cx.st.editing.waiting = [Kind::Editor, Kind::Input]
		.into_iter()
		.any(|kind| cx.st.nodes.of_kind(kind).any(kinds::editor::unsent));
}

/// Draws again the editors whose drawing changed here since the last sync
/// ([`Editing::redraw`]); true when any did.
pub(super) fn redraw_edited(cx: &mut Cx<'_>) -> bool {
	let ids = std::mem::take(&mut cx.st.editing.redraw);
	let mut changed = false;
	for id in ids {
		let Some(node) = cx.doc().get(&id) else {
			continue;
		};
		let Some((key, mut m)) = cx.st.nodes.remove_entry(&id) else {
			continue;
		};
		kinds::render(cx, node, &mut m, Pass::REDRAW);
		cx.st.nodes.insert(key, m);
		changed = true;
	}
	changed
}

/// Handles a new `reveal` request: lists scroll their own item; for a
/// node in `main`, the work fold first shows the step holding it
/// ([`fold::open`]), then a page scrolls its own `main` and the host scrolls
/// the pane for the others; a node in `dock` or `layer` (a sheet's section)
/// scrolls the containers it sits in, the pane staying put. True when the
/// fold changed the DOM.
pub(super) fn reveal(cx: &mut Cx<'_>) -> bool {
	let surface = cx.surface;
	let Some(r) = surface.reveal() else {
		return false;
	};
	let instance = surface.doc().epoch().instance();
	match cx.st.scrolling.revealed.replace((instance, r.serial)) {
		// Handled in this instance.
		Some((at, serial)) if at == instance && r.serial <= serial => return false,
		// A document read anew (a restore, a reconnect): its request was made
		// before this view saw it, whatever its serial.
		Some((at, _)) if at != instance => return false,
		_ => {},
	}
	let doc = cx.doc();
	let (mut listed, mut in_main) = (false, false);
	// The node and its ancestors under `main`.
	let mut chain = vec![r.id.as_str()];
	let mut at = doc.get(&r.id).and_then(Node::parent);
	while let Some(parent) = at {
		let Some(node) = doc.get(parent) else { break };
		if !listed
			&& node.kind() == Kind::List
			&& let Some((key, mut m)) = cx.st.nodes.remove_entry(parent)
		{
			kinds::list::reveal(cx, node, &mut m, &r.id, r.at);
			cx.st.nodes.insert(key, m);
			listed = true;
		}
		in_main |= parent == "main";
		if !in_main {
			chain.push(parent);
		}
		at = node.parent();
	}
	let unfolded = in_main && fold::open(cx.ui, cx.st, &chain);
	let block = match r.at {
		RevealAt::Start => ScrollBlock::Start,
		RevealAt::End => ScrollBlock::End,
		RevealAt::Nearest => ScrollBlock::Nearest,
	};
	if !in_main {
		if let Some(el) = cx.st.nodes.get(&r.id).map(|m| m.el) {
			cx.ui.scroll_into_view(el, block);
		}
		return false;
	}
	if cx.env.surfaces.covers(surface) {
		cx.st.scrolling.pin = Some(Pin::Node(r.id.clone(), block));
	} else {
		cx.st
			.out
			.push(Output::Reveal { id: r.id.clone(), span: None, at: r.at });
	}
	unfolded
}

/// Brings the node the focus moved to into view, after the fits so heights
/// are current, as a `reveal` to `nearest` would: a field the program
/// focuses below the fold of a form or a sheet scrolls into it. Only inside
/// a scroll view of `dock` or `layer`, so the composer and what sits beside
/// it never move, and the pane stays put; a node in `main` is the host's to
/// scroll.
pub(super) fn reveal_focus(cx: &mut Cx<'_>) {
	if !std::mem::take(&mut cx.st.editing.focus_moved) {
		return;
	}
	let focused = cx
		.st
		.editing
		.focus
		.as_ref()
		.and_then(|id| cx.st.nodes.get(id));
	let Some(el) = focused.map(|m| m.el) else {
		return;
	};
	let regions = cx.st.regions;
	let mut scrolls = false;
	let region = cx.ui.inclusive_ancestors(el).skip(1).find(|&at| {
		if regions.contains(&at) {
			return true;
		}
		scrolls |= cx.ui.user_scrollable(at)[1];
		false
	});
	if scrolls && region.is_some_and(|region| region != regions[0]) {
		cx.ui.scroll_into_view(el, ScrollBlock::Nearest);
	}
}

/// Handles a new `scroll` request, after the fits so heights are current:
/// moves the nearest scroll container at or above the node (an `ansi`
/// block that scrolls itself, a list, a picker pane, a screen surface's
/// `main`) by a line, a page less a line, or to an end. The scroll event it
/// queues lets a following `ansi` block unpin or, at the end, follow again.
/// An inline surface's `main` scrolls with the pane, which the program
/// doesn't drive.
pub(super) fn scroll(cx: &mut Cx<'_>) {
	let request = cx.surface.scroll();
	let serial = request.map_or_default(|s| s.serial);
	let instance = cx.surface.doc().epoch().instance();
	let Some((at, handled)) = cx.st.scrolling.scrolled.replace((instance, serial)) else {
		return;
	};
	// A document read anew: its requests were made before this view saw it.
	if at != instance {
		return;
	}
	let Some(s) = request.filter(|s| s.serial > handled) else {
		return;
	};
	// Key repeat between two syncs: every step since the last one handled.
	let steps = (s.serial - handled).min(s.steps);
	let (id, by) = (s.id.clone(), s.by);
	// From the node's slot: a `scroll` node scrolls the view inside it.
	let Some(mut at) = cx.st.nodes.get(&id).map(|m| m.slot.unwrap_or(m.el)) else {
		return;
	};
	let scroller = loop {
		let scrolls = matches!(
			cx.ui.node(at).style().computed.keyword(Property::OverflowY),
			Some(Keyword::Auto | Keyword::Scroll)
		);
		if scrolls && cx.ui.max_scroll(at)[1] > 0.5 {
			break at;
		}
		if cx.st.regions.contains(&at) {
			return;
		}
		match cx.ui.parent(at) {
			Some(parent) => at = parent,
			None => return,
		}
	};
	let (left, top) = {
		let s = cx.ui.node(scroller).scroll;
		(s.x, s.y)
	};
	let line = cx.st.line_css().max(1.0);
	let page = (cx.ui.client_size(scroller).h - line).max(line);
	#[expect(clippy::cast_precision_loss, reason = "a handful of key presses")]
	let steps = steps as f32;
	let to = match by {
		ScrollBy::LineUp => top - line * steps,
		ScrollBy::LineDown => top + line * steps,
		ScrollBy::PageUp => top - page * steps,
		ScrollBy::PageDown => top + page * steps,
		ScrollBy::Start => 0.0,
		ScrollBy::End => cx.ui.max_scroll(scroller)[1],
	};
	if scroller == cx.st.regions[0] {
		cx.st.scrolling.pin = None;
	}
	// A `scroll` node's view that moves shows no thumb for it: it flashes
	// for the user's scrolling only.
	if to.clamp(0.0, cx.ui.max_scroll(scroller)[1]) != top
		&& let Some(m) = cx.st.nodes.values_mut().find(|m| m.slot == Some(scroller))
	{
		crate::kinds::scroll::program_scrolled(cx.ui, m);
	}
	cx.ui.scroll_to(scroller, left, to, ScrollBehavior::Instant);
}

/// Scrolls a screen surface's `main` to its pinned `reveal` node once it
/// is drawn, after the fits, and lets it go: scroll anchoring holds it in
/// view as blocks above it settle to their heights.
///
/// Until then, while `main`'s window leaves out the unit holding the
/// node's block ([`Blocks`]), scrolls to the unit's place as the engine
/// holds it ([`stencil_ui::Document::reveal_item`]) for the next layout to
/// mount, again after every fit: the blocks a seek mounts trade their
/// estimated heights for measured ones while anchoring holds the line above
/// them, moving the block away from where it was sought (on a long session,
/// past the window). While the units are about to change (a step the fold
/// just opened takes units of its own) it waits for them. A node gone from
/// the document, or not drawn by its mounted unit, lets go.
pub(super) fn repin(cx: &mut Cx<'_>) {
	let Some(pin) = cx.st.scrolling.pin.take() else {
		return;
	};
	let (id, block) = match &pin {
		Pin::Node(id, block) => (id.as_str(), *block),
		Pin::RewindPick => {
			let Some(id) = cx.st.chrome.rewind.picked.as_deref() else {
				return;
			};
			(id, ScrollBlock::Nearest)
		},
	};
	if let Some(el) = cx.st.nodes.get(id).map(|m| m.el) {
		cx.ui.scroll_into_view(el, block);
		return;
	}
	let main = cx.st.regions[0];
	let blocks = &cx.st.transcript.blocks;
	if blocks.regroup {
		cx.st.scrolling.pin = Some(pin);
		return;
	}
	let Some(unit) = State::block_index(cx.doc(), id).and_then(|index| blocks.unit(index)) else {
		return;
	};
	if cx.ui.mounted_items(main).contains(&unit) {
		return;
	}
	cx.ui.reveal_item(main, unit, block);
	cx.st.scrolling.pin = Some(pin);
}

/// Takes `main`'s spacing ([`spacing`]) and width from the layout as it
/// is; true when either changed since its extents were taken (a reflow:
/// [`blocks`] estimates the blocks never laid out again).
pub(super) fn respace(cx: &mut Cx<'_>) -> bool {
	let main = cx.st.regions[0];
	let spacing = spacing(cx.ui, main);
	let width = cx.ui.node(main).layout().width;
	let reflow = cx.st.transcript.spacing != spacing || cx.st.transcript.flow != width;
	cx.st.transcript.spacing = spacing;
	cx.st.transcript.flow = width;
	reflow
}

/// `main`'s resolved row gap and content top (px), after layout.
pub(super) fn spacing(ui: &stencil_ui::Document, main: NodeId) -> (f32, f32) {
	let main = ui.node(main);
	(
		main.style().computed.px(Property::RowGap, 0.0),
		main.layout().border.top + main.layout().padding.top,
	)
}

/// Collect the triggers once, on the host's layout of the new blocks, bar
/// and reveal. Intermediate natural widths must not retrigger this pass.
fn due_fits(cx: &mut Cx<'_>) -> Vec<String> {
	let widths = cx.st.regions.map(|el| cx.ui.box_size(el).w);
	let resized = widths != cx.st.fit.widths;
	cx.st.fit.widths = widths;
	let regions = cx.st.regions;
	let layout = regions.map(|el| cx.ui.layout_revision(el));
	let placement = cx.ui.placement_epoch();
	// No box in any region moved since the last pass left the fitters
	// fitted: only those watching their box, scrolling, rows or every pass
	// can be due (a box size is compared with the one the last check took).
	let still = !resized && cx.st.fit.layout == Some(layout);
	// No layout pass, scroll or viewport change since the last pass: no
	// box's visible interval or box size moved, so skip ancestor walks.
	let same_placement = still && cx.st.fit.placement == Some(placement);
	// A fitter registered while the fits run clears it again.
	cx.st.fit.layout = Some(layout);
	cx.st.fit.placement = Some(placement);
	let mut due = std::mem::take(&mut cx.st.refit);
	due.append(&mut cx.st.fit.due);
	let ui = &*cx.ui;
	for (id, when) in &cx.st.fit.fitters {
		if same_placement && !when.always && when.items.is_none() {
			continue;
		}
		if still && !when.box_size && !when.scroll && !when.always && when.items.is_none() {
			continue;
		}
		let mut m = cx.st.nodes.get_mut(id);
		let laid_out = m
			.as_ref()
			.is_some_and(|m| ui.layout_revision(m.el) != m.layout);
		let region_moved = when.regions
			&& m
				.as_ref()
				.is_some_and(|m| [layout[1], layout[2]] != m.region_rev);
		// Taken on every pass, so a size is compared with the last one seen
		// even when another trigger runs the fit.
		let boxed = !same_placement
			&& when.box_size
			&& m.as_mut().is_some_and(|m| {
				let size = ui.box_size(m.el);
				std::mem::replace(&mut m.size, size) != size
			});
		let scrolled = !same_placement
			&& when.scroll
			&& m.as_mut().is_some_and(|m| {
				let sight = ui.visible_part(m.el);
				std::mem::replace(&mut m.sight, sight) != sight
			});
		let windowed = when.items.is_some_and(|c| {
			let revision = ui.items_revision(c);
			let moved = m
				.as_mut()
				.is_some_and(|m| std::mem::replace(&mut m.items, revision) != revision);
			moved || ui.items_pending(c)
		});
		if laid_out
			|| region_moved
			|| boxed
			|| scrolled
			|| windowed
			|| (resized && when.resize)
			|| when.always
		{
			due.push(id.clone());
		}
	}
	due
}

/// One depth at a time: siblings share their natural layout and the layout
/// of their fitted contents. Only the last of these snapshots is recorded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
	Restore,
	Fit,
	Settle,
	Record,
}

struct Target {
	id:    String,
	el:    NodeId,
	kind:  Kind,
	depth: usize,
}

/// Resumes at the first unread measurement, not at the beginning of a
/// trial. The host owns layout and the bound on layouts in one frame.
pub(super) struct FitBatch {
	doc:     EpochId,
	targets: Vec<Target>,
	stage:   Stage,
}

impl Fits {
	/// A sync can replace a node under its old id. Carry only the request
	/// across it, never a phase or a measurement from the earlier tree.
	pub(super) fn restart(&mut self) {
		if let Some(batch) = self.pending.take() {
			self.due.extend(batch.targets.into_iter().map(|t| t.id));
			self.layout = None;
			self.placement = None;
		}
	}
}

/// Runs as many levels as this layout permits. The next host pass resumes
/// only after the writes of the last stage have been laid out.
pub(super) fn fit_pass(cx: &mut Cx<'_>) -> bool {
	let before = cx.ui.generation();
	// A batch resumed on a new layout finishes what it began; the fitters
	// that layout made due (a list whose wanted rows moved, an `always`
	// fitter) run after it in this pass, not a frame later.
	let mut resumed = cx.st.fit.pending.is_some();
	let mut batch = cx.st.fit.pending.take().unwrap_or_else(|| {
		let due = due_fits(cx);
		FitBatch { doc: cx.doc().epoch(), targets: targets(cx, due), stage: Stage::Restore }
	});
	// Rounds this call has run: a batch resumed on a new layout spent its
	// earlier rounds on earlier layouts, which the host bounds.
	let mut round = 0;
	loop {
		if !batch.run(cx) {
			cx.st.fit.pending = Some(batch);
			break;
		}
		// A fit can expose skipped descendants. Drain their new revisions
		// before considering the pass settled, even at unchanged widths.
		let now = cx.st.regions.map(|el| cx.ui.layout_revision(el));
		if cx.st.fit.layout != Some(now) {
			cx.st.fit.placement = None;
			for (id, when) in &cx.st.fit.fitters {
				if cx.st.nodes.get(id).is_some_and(|m| {
					cx.ui.layout_revision(m.el) != m.layout
						|| (when.regions && [now[1], now[2]] != m.region_rev)
				}) {
					cx.st.refit.push(id.clone());
				}
			}
			if cx.st.fit.layout.is_some() {
				cx.st.fit.layout = Some(now);
			}
		}
		// A virtual row mounted during a fit can register new descendants
		// after the initial trigger scan. They need the same next snapshot.
		cx.st.refit.append(&mut cx.st.fit.due);
		if std::mem::take(&mut resumed) {
			let due = due_fits(cx);
			cx.st.refit.extend(due);
		}
		if cx.st.refit.is_empty() || round + 1 == FIT_ROUNDS {
			break;
		}
		let due = std::mem::take(&mut cx.st.refit);
		batch.targets = targets(cx, due);
		round += 1;
	}
	cx.ui.generation() != before
}

/// Marks each `max.h`-bounded node whose content runs past its bound
/// `sf-clipped`, which fades its last lines out (`surface.css`): a cut then
/// reads as more below, not as a broken view. Forgets nodes no longer drawn.
pub(super) fn clip_fades(cx: &mut Cx<'_>) {
	if cx.st.fit.clips.is_empty() {
		return;
	}
	let (ui, st) = (&mut *cx.ui, &mut *cx.st);
	st.fit.clips.retain(|id| {
		let Some(m) = st.nodes.get(id) else {
			return false;
		};
		let cut = ui.max_scroll(m.el)[1] > 0.5;
		ui.toggle_class(m.el, "sf-clipped", cut);
		true
	});
}

/// Fit rounds one [`fit_pass`] runs at most.
const FIT_ROUNDS: usize = 3;

/// Whether `kind` restores natural geometry in [`kinds::unfit`].
const fn has_unfit(kind: Kind) -> bool {
	matches!(kind, Kind::Text | Kind::Status | Kind::Breadcrumb)
}

/// Whether `kind` runs layout-dependent work in [`kinds::fit`].
const fn has_fit(kind: Kind) -> bool {
	matches!(
		kind,
		Kind::Card
			| Kind::Text
			| Kind::Diff
			| Kind::Code
			| Kind::Shell
			| Kind::Ansi
			| Kind::Rows
			| Kind::Kv
			| Kind::Table
			| Kind::Tree
			| Kind::Json
			| Kind::Md
			| Kind::Doc
			| Kind::Editor
			| Kind::Input
			| Kind::Status
			| Kind::Overlay
			| Kind::Picker
			| Kind::Effort
			| Kind::Prefs
			| Kind::Tool
			| Kind::Checklist
			| Kind::Chart
			| Kind::Breadcrumb
			| Kind::Nav
			| Kind::Skeleton
			| Kind::Select
			| Kind::Web
			| Kind::Col
			| Kind::Menu
			| Kind::Menubar
	)
}

/// Whether `kind` runs post-fit settling in [`kinds::settle`].
const fn has_settle(kind: Kind) -> bool {
	matches!(
		kind,
		Kind::Ansi
			| Kind::Rows
			| Kind::Editor
			| Kind::Input
			| Kind::Code
			| Kind::List
			| Kind::Tabs
			| Kind::Md
			| Kind::Scroll
	)
}

/// Preserve queue order among siblings; consume levels from the end.
fn targets(cx: &mut Cx<'_>, due: Vec<String>) -> Vec<Target> {
	let doc = cx.doc();
	let mut seen = HashSet::default();
	let dedup = due.len() > 1;
	let mut items = Vec::with_capacity(due.len());
	for id in due {
		let Some(m) = cx.st.nodes.get_mut(&id) else {
			continue;
		};
		if dedup && !seen.insert(m.el) {
			continue;
		}
		if !cx.ui.layout_ready(m.el) {
			// Placeholder geometry cannot fit content. Becoming laid out changes
			// this revision and schedules the callback with real dimensions.
			m.layout = cx.ui.layout_revision(m.el);
			continue;
		}
		let kind = m.kind;
		let mut depth = 0_usize;
		let mut at = doc.get(&id).and_then(Node::parent);
		while let Some(parent) = at {
			depth += 1;
			at = doc.get(parent).and_then(Node::parent);
		}
		items.push(Target { depth, kind, id, el: m.el });
	}
	items.sort_by_key(|t| t.depth);
	items
}

impl FitBatch {
	pub(super) fn current(&self, doc: &Document) -> bool {
		self.doc == doc.epoch()
	}

	fn run(&mut self, cx: &mut Cx<'_>) -> bool {
		while let Some(last) = self.targets.last() {
			let start = self.targets.partition_point(|t| t.depth < last.depth);
			let level = &self.targets[start..];
			while self.stage != Stage::Record {
				let at = cx.ui.generation();
				for t in level {
					let run: fn(&mut Cx<'_>, &Node, &mut Mounted) = match self.stage {
						Stage::Restore if has_unfit(t.kind) => kinds::unfit,
						Stage::Fit if has_fit(t.kind) => kinds::fit,
						Stage::Settle if has_settle(t.kind) => kinds::settle,
						_ => continue,
					};
					with_mounted(cx, &t.id, |cx, node, m| {
						if m.el == t.el && cx.ui.layout_ready(m.el) {
							// Record the interval the painter actually reads. Its
							// writes can yield to layout and move the viewport before
							// Stage::Record.
							if m.fit.is_some_and(|when| when.scroll)
								&& (self.stage == Stage::Settle || !has_settle(t.kind))
							{
								m.sight = cx.ui.visible_part(m.el);
							}
							run(cx, node, m);
						}
					});
				}
				self.stage = match self.stage {
					Stage::Restore => Stage::Fit,
					Stage::Fit => Stage::Settle,
					Stage::Settle => Stage::Record,
					Stage::Record => unreachable!(),
				};
				if cx.ui.generation() != at && cx.ui.needs_flush() {
					return false;
				}
			}
			let region_rev =
				[cx.ui.layout_revision(cx.st.regions[1]), cx.ui.layout_revision(cx.st.regions[2])];
			for t in level {
				if let Some(m) = cx.st.nodes.get_mut(&t.id).filter(|m| m.el == t.el) {
					m.layout = cx.ui.layout_revision(m.el);
					m.region_rev = region_rev;
				}
			}
			self.targets.truncate(start);
			self.stage = Stage::Restore;
		}
		true
	}
}

/// Runs `f` on node `id` and its mounted state, when both exist.
pub fn with_mounted(cx: &mut Cx<'_>, id: &str, f: impl FnOnce(&mut Cx<'_>, &Node, &mut Mounted)) {
	let Some(node) = cx.doc().get(id) else {
		return;
	};
	let Some((key, mut m)) = cx.st.nodes.remove_entry(id) else {
		return;
	};
	f(cx, node, &mut m);
	if let Some(when) = m.fit {
		cx.st.fitter(id, when);
	}
	cx.st.nodes.insert(key, m);
}
