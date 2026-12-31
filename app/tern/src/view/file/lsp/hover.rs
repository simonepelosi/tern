//! Language-server documentation, anchored to the symbol's row. Plugins
//! listening to `editor_hover` hear the word first; the first one to reply
//! fills the card instead of the server.

use serde_json::json;
use stencil_lsp::{position::byte_to_position, types::Hover};
use stencil_markdown_view::{Builder, Hooks};
use stencil_ui::{
	Document, NodeId, TimerId,
	css::Property as P,
	gfx,
	top_layer::{InputTrap, KeyScope, LayerTier},
	ui,
};

use super::{Pending, caret_rect_of, focused_code_context};
use crate::view::{Tern, file::views::file_handle};

const GAP: f32 = 4.0;
const MAX_HEIGHT: f32 = 360.0;

const DWELL_MS: f64 = 350.0;
const LEAVE_MS: f64 = 180.0;

/// One target from the moment a request starts through reading its card.
struct Active {
	block:  u64,
	anchor: gfx::Rect,
	/// The `editor_hover` round it opened (0: no plugin was asked).
	seq:    u64,
	body:   Body,
}

enum Body {
	/// Only a plugin may still answer; nothing shows yet.
	Plugins,
	Request {
		ticket:  u64,
		doc:     u64,
		version: u64,
	},
	Card {
		root:  NodeId,
		leave: Option<TimerId>,
	},
}

#[derive(Default)]
pub(super) struct State {
	dwell:   Option<(u64, NodeId, TimerId)>,
	active:  Option<Active>,
	/// The last `editor_hover` round.
	seq:     u64,
	/// Where the plugins' replies wait.
	plugins: crate::plugins::HoverSink,
}

impl State {
	/// A request or card is up (a silent wait on plugins does not take Esc).
	pub(super) fn has_active(&self) -> bool {
		self
			.active
			.as_ref()
			.is_some_and(|a| !matches!(a.body, Body::Plugins))
	}
}

/// Actions emitted by the documentation card.
#[derive(Clone, Copy)]
enum HoverAction {
	Stay,
	Leave,
	Hide,
}

/// Moving inside a target keeps both its request and its scroll position.
pub(in crate::view::file) fn moved(app: &mut Tern, block: u64, point: Option<gfx::Vec2>) {
	let state = &mut app.files.lsp.hover;
	if let Some((_, owner, timer)) = state
		.dwell
		.take_if(|(id, ..)| *id == block || point.is_some())
	{
		app.ui.cancel_timer_for(owner, timer);
	}
	if let Some(active) = &state.active {
		if active.block == block && point.is_some_and(|p| active.anchor.contains(p)) {
			stay(app);
			return;
		}
		if active.block == block || point.is_some() {
			leave(app);
		}
	}
	if let Some(point) = point {
		let owner = app.stage.pane_root(block).unwrap_or_else(|| app.ui.body());
		let timer = app.ui.after_for(owner, DWELL_MS, move |doc| {
			crate::view::defer(doc, move |app| {
				app.files.lsp.hover.dwell = None;
				dwell(app, block, point);
			});
		});
		app.files.lsp.hover.dwell = Some((block, owner, timer));
	}
}

fn dwell(app: &mut Tern, block: u64, point: gfx::Vec2) {
	let Some(file) = file_handle(app, block) else {
		return;
	};
	let Some(code) = file.view(&app.ui).and_then(stencil_editor::FileView::code) else {
		return;
	};
	let Some(doc) = app.files.doc_of_block(block) else {
		return;
	};
	let Some(text) = &doc.text else { return };
	let text = text.borrow();
	let Some((byte, rect, inlay)) = code
		.with_view(&mut app.ui, |ui, view| {
			let hit = view.hover_target(ui, &text, point)?;
			let inlay = hit
				.markdown
				.map(|markdown| card(ui, file.root(), block, hit.rect, markdown));
			Some((hit.byte, hit.rect, inlay))
		})
		.flatten()
	else {
		return;
	};
	let id = doc.id;
	drop(text);
	if let Some(inlay) = inlay {
		app.files.lsp.hover.active = Some(inlay);
		super::publish_requests(app);
	} else {
		start(app, block, id, byte, rect);
	}
}

/// The keyboard command shares the pointer card without waiting for dwell.
pub(super) fn at_caret(app: &mut Tern) {
	let Some((block, doc, _, byte)) = focused_code_context(app) else {
		return;
	};
	let Some(anchor) = caret_rect_of(app, block, doc) else {
		return;
	};
	close(app);
	start(app, block, doc, byte, anchor);
}

/// Asks the plugins' `editor_hover` handlers, then the language server,
/// about `byte`; a plugin's reply wins over the server's.
fn start(app: &mut Tern, block: u64, doc: u64, byte: usize, anchor: gfx::Rect) {
	hide(app);
	let seq = ask_plugins(app, block, doc, byte, anchor);
	let waiting = app
		.files
		.lsp
		.hover
		.active
		.as_ref()
		.is_some_and(|a| a.seq == seq && matches!(a.body, Body::Plugins));
	if seq == 0 || waiting {
		request(app, block, doc, byte, anchor, seq);
	}
}

/// Hands the word at `byte` to the plugins' `editor_hover` handlers; the
/// round it opened, or 0 when none listens or no word is there. A reply
/// given during the call is already on screen when it returns.
fn ask_plugins(app: &mut Tern, block: u64, doc: u64, byte: usize, anchor: gfx::Rect) -> u64 {
	if !app.plugins.editor_hover() {
		return 0;
	}
	let Some(d) = app.files.doc(doc) else {
		return 0;
	};
	let Some(text) = d.text.clone() else {
		return 0;
	};
	let (revision, word, position, range) = {
		let t = text.borrow();
		let Some(word) = stencil_textbuf::segment::identifier_at(&t.text, byte) else {
			return 0;
		};
		let at = |b| {
			let p = byte_to_position(&t.text, b);
			(p.line, p.character)
		};
		let range = (at(word.start), at(word.end));
		(t.version, t.text.text(word).into_owned(), at(byte), range)
	};
	let host = app
		.session
		.host(d.file.host)
		.map_or_default(|h| h.name.clone());
	let language = super::doc_language(d, app.files.client.lsp_config()).map(str::to_owned);
	let uri = stencil_lsp::uri::path_to_uri(&d.file.path);
	let path = d.file.path.to_string_lossy().into_owned();
	let state = &mut app.files.lsp.hover;
	state.seq += 1;
	let seq = state.seq;
	state.plugins.open(seq);
	state.active = Some(Active { block, anchor, seq, body: Body::Plugins });
	let hover = crate::plugins::EditorHover {
		pane: block,
		host,
		path,
		uri,
		language,
		revision,
		byte,
		position,
		range,
		word,
		text,
		seq,
		sink: state.plugins.clone(),
	};
	crate::plugins::editor_hover(app, &hover);
	seq
}

/// Shows the plugin reply to the open round, unless the pointer already
/// left its word or the pane closed.
#[cfg(native)]
pub(in crate::view::file) fn plugin_replies(app: &mut Tern) {
	let state = &app.files.lsp.hover;
	let Some((seq, markdown)) = state.plugins.take() else {
		return;
	};
	let Some(block) = state
		.active
		.as_ref()
		.filter(|a| a.seq == seq && !matches!(a.body, Body::Card { leave: Some(_), .. }))
		.map(|a| a.block)
	else {
		return;
	};
	let Some(file) = file_handle(app, block).filter(|_| app.files.doc_of_block(block).is_some())
	else {
		hide(app);
		return;
	};
	let Some(Active { anchor, body, .. }) = app.files.lsp.hover.active.take() else {
		return;
	};
	match body {
		Body::Plugins => {},
		Body::Request { ticket, .. } => {
			app.files.lsp.pending.remove(&ticket);
			app.files.client.lsp_cancel(ticket);
		},
		Body::Card { root, .. } => app.ui.remove(root),
	}
	app.files.lsp.hover.active =
		Some(Active { seq, ..card(&mut app.ui, file.root(), block, anchor, &markdown) });
	super::publish_requests(app);
}

/// The server failed the request; a plugin may still answer it.
pub(super) fn failed(app: &mut Tern) {
	if let Some(Active { block, anchor, seq, body: Body::Request { .. } }) = app
		.files
		.lsp
		.hover
		.active
		.take_if(|a| matches!(a.body, Body::Request { .. }))
	{
		wait_for_plugins(app, block, anchor, seq);
	} else {
		close(app);
	}
}

/// Keeps waiting on round `seq`'s plugins once the server gave nothing.
fn wait_for_plugins(app: &mut Tern, block: u64, anchor: gfx::Rect, seq: u64) {
	let state = &mut app.files.lsp.hover;
	if state.plugins.waits(seq) {
		state.active = Some(Active { block, anchor, seq, body: Body::Plugins });
	}
	super::publish_requests(app);
}

fn request(app: &mut Tern, block: u64, doc: u64, byte: usize, anchor: gfx::Rect, seq: u64) {
	if !app.session.settings.lsp.enabled
		|| !app.session.settings.lsp.hover
		|| !app.files.lsp.capabilities(doc).is_some_and(|c| c.hover)
		|| !app.files.client.lsp_synced(doc)
	{
		return;
	}
	let Some(text) = app.files.doc(doc).and_then(|d| d.text.as_ref()) else {
		return;
	};
	let version = text.borrow().version;
	let params = json!({ "byte": byte }).to_string();
	if let Some(ticket) = app.files.client.lsp_request(doc, "hover", params) {
		app.files.lsp.pending.insert(ticket, Pending::Hover);
		app.files.lsp.hover.active =
			Some(Active { block, anchor, seq, body: Body::Request { ticket, doc, version } });
		super::publish_requests(app);
	}
}

/// Only a live ticket can reach here; an edit can still invalidate its byte.
pub(super) fn response(app: &mut Tern, payload: &str) -> bool {
	let Some(Active { block, anchor, seq, body: Body::Request { doc, version, .. } }) =
		app.files.lsp.hover.active.take()
	else {
		return false;
	};
	if !app.files.doc_of_block(block).is_some_and(|d| {
		d.id == doc
			&& d
				.text
				.as_ref()
				.is_some_and(|t| t.borrow().version == version)
	}) {
		super::publish_requests(app);
		return false;
	}
	let Ok(hover) = serde_json::from_str::<Hover>(payload) else {
		wait_for_plugins(app, block, anchor, seq);
		return false;
	};
	let markdown = hover.contents.to_markdown();
	if markdown.trim().is_empty() {
		wait_for_plugins(app, block, anchor, seq);
		return false;
	}
	app.files.lsp.hover.active = file_handle(app, block)
		.map(|file| Active { seq, ..card(&mut app.ui, file.root(), block, anchor, &markdown) });
	super::publish_requests(app);
	app.files.lsp.hover.active.is_some()
}

fn stay(app: &mut Tern) {
	if let Some(Active { body: Body::Card { root, leave }, .. }) = &mut app.files.lsp.hover.active
		&& let Some(timer) = leave.take()
	{
		let root = *root;
		app.ui.cancel_timer_for(root, timer);
	}
}

// Give the pointer time to cross the gap in either direction, without
// postponing dismissal on every move.
fn leave(app: &mut Tern) {
	let Some(active) = &mut app.files.lsp.hover.active else {
		return;
	};
	match &mut active.body {
		Body::Plugins | Body::Request { .. } => hide(app),
		Body::Card { root, leave } => {
			let card_root = *root;
			leave.get_or_insert_with(|| {
				app.ui.after_for(card_root, LEAVE_MS, move |doc| {
					doc.emit(card_root, HoverAction::Hide);
				})
			});
		},
	}
}

fn hide(app: &mut Tern) {
	app.files.lsp.hover.plugins.close();
	let Some(active) = app.files.lsp.hover.active.take() else {
		return;
	};
	super::publish_requests(app);
	match active.body {
		Body::Plugins => {},
		Body::Request { ticket, .. } => {
			app.files.lsp.pending.remove(&ticket);
			app.files.client.lsp_cancel(ticket);
		},
		Body::Card { root, leave } => {
			if let Some(timer) = leave {
				app.ui.cancel_timer_for(root, timer);
			}
			app.ui.remove(root);
		},
	}
}

/// Dismiss the overlay when its editor changes selection.
pub(in crate::view::file) fn dismiss_for(app: &mut Tern, block: u64) {
	let state = &app.files.lsp.hover;
	if state.active.as_ref().is_some_and(|a| a.block == block)
		|| state.dwell.is_some_and(|(id, ..)| id == block)
	{
		close(app);
	}
}

/// Cancels even an unfired dwell; only a request or open card consumes Esc.
pub(super) fn close(app: &mut Tern) -> bool {
	if let Some((_, owner, timer)) = app.files.lsp.hover.dwell.take() {
		app.ui.cancel_timer_for(owner, timer);
	}
	let active = app.files.lsp.hover.has_active();
	hide(app);
	active
}

fn card(
	ui: &mut Document,
	parent: NodeId,
	block: u64,
	anchor: gfx::Rect,
	markdown: &str,
) -> Active {
	let mut body = NodeId::default();
	let root = ui!(retain ui, parent =>
		<div class="lsp-pop lsp-hover" role="tooltip"
			on:pointerenter={HoverAction::Stay}
			on:pointerleave={HoverAction::Leave}>
			<div ref={&mut body} class="lsp-hover-body md"/>
		</div>
	);
	ui.attach_component_sheets(root, "tn-lsp", &[super::LSP]);
	ui.on_action::<HoverAction>(root, |doc, &action| {
		crate::view::defer(doc, move |app| match action {
			HoverAction::Stay => stay(app),
			HoverAction::Leave => leave(app),
			HoverAction::Hide => hide(app),
		});
		true
	});
	// Highlight fenced code without resolving images from server content.
	let mut fills = Vec::new();
	Builder::new(ui, &Hooks::default(), &mut fills)
		.build(body, &stencil_markdown::parse(markdown, &Default::default()));
	if !fills.is_empty() {
		ui.set_state(body, fills);
	}

	// Measure at the card's natural width before choosing a side. Prefer
	// above when it fits; a longer document gets the side with more room.
	let size = ui.rect(root).raw();
	let z = ui.zoom_of(root);
	let edge = z.window(8.0);
	let gfx::Size { w, h } = ui.viewport;
	let left = anchor.x.min(w - edge - size.w).max(edge);
	let top = anchor.y + anchor.h + GAP;
	let above = anchor.y - GAP - edge;
	let below = h - edge - top;
	let (side, inset, room) = if above >= size.h.min(z.window(MAX_HEIGHT)) || above >= below {
		(P::Bottom, h - anchor.y + GAP, above)
	} else {
		(P::Top, top, below)
	};
	ui.style(root)
		.set(P::Left, z.local(left))
		.set(side, z.local(inset))
		.set(P::MaxHeight, z.local(room).clamp(0.0, MAX_HEIGHT));
	// Paint above floating editors while keeping presses inside their
	// light-dismiss boundary.
	ui.show_top_layer(root, LayerTier::Popover, InputTrap::None);
	ui.set_layer_key_scope(root, KeyScope::Passive);
	Active { block, anchor, seq: 0, body: Body::Card { root, leave: None } }
}

#[cfg(test)]
mod tests {
	use stencil_ui::{InputEvent, Pointer, ScrollPhase};

	use super::*;
	use crate::{session::Session, settings::Settings};

	#[test]
	fn documentation_over_a_floating_editor_stays_open_across_the_gap_and_scrolls() {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let ui = &mut app.ui;
		ui.set_viewport(640.0, 400.0, 1.0);
		let parent = ui.body();
		let editor = ui!(retain ui, parent =>
			<section style="position: fixed; inset: 220px 0 0; overflow: hidden"/>
		);
		ui.show_top_layer(editor, LayerTier::StageOverlay, InputTrap::OverStage);
		let anchor = gfx::Rect::new(584.0, 335.0, 40.0, 18.0);
		let markdown =
			format!("```rust\nv: &Rc<str>\n```\n\n---\n\n{}", "**Size**: `8`\n\n".repeat(40));
		app.files.lsp.hover.active = Some(card(ui, editor, 1, anchor, &markdown));
		app.ui.update(0.0);
		let root = app.ui.query_all(".lsp-hover").unwrap()[0];
		let rect = app.ui.rect(root).raw();
		assert!(rect.bottom() <= anchor.y && rect.y >= 0.0 && rect.right() <= 640.0, "{rect:?}");
		assert!(!app.ui.query_all(".lsp-hover pre code").unwrap().is_empty());
		assert!(!app.ui.query_all(".lsp-hover strong").unwrap().is_empty());
		let advance = |app: &mut Tern, ms| {
			app.ui.update(ms);
			app.ui.run_callbacks();
			app.drain_deferred();
		};
		let point = rect.center();
		// Outside the floating editor's clip, and over the editor itself.
		let over = gfx::Vec2::new(point.x, rect.bottom() - 4.0);
		let top = app.ui.rect_now(editor).raw().y;
		assert!(point.y < top && over.y > top, "{rect:?}");
		for p in [point, over] {
			assert!(
				app.ui
					.hit_test(p.x, p.y)
					.is_some_and(|hit| app.ui.inclusive_ancestors(hit).any(|node| node == root)),
				"the floating editor covers the documentation at {p:?}"
			);
		}
		let move_to = |app: &mut Tern, p: gfx::Vec2| {
			app.ui.handle_input(InputEvent::PointerMove {
				x:       p.x,
				y:       p.y,
				pointer: Pointer::MOUSE,
				mods:    Default::default(),
			});
			app.drain_deferred();
		};
		moved(&mut app, 1, Some(anchor.center()));
		moved(&mut app, 1, None);
		advance(&mut app, 60.0);
		move_to(&mut app, point);
		advance(&mut app, 500.0);
		assert!(app.ui.contains(root));
		app.ui.handle_input(InputEvent::Wheel {
			x:        point.x,
			y:        point.y,
			dx:       0.0,
			dy:       80.0,
			precise:  true,
			phase:    ScrollPhase::Changed,
			momentum: ScrollPhase::None,
			mods:     Default::default(),
		});
		app.drain_deferred();
		advance(&mut app, 550.0);
		assert!(app.ui.node(root).scroll.y > 0.0);
		move_to(&mut app, anchor.center());
		moved(&mut app, 1, Some(anchor.center()));
		advance(&mut app, 1100.0);
		assert!(app.ui.contains(root) && app.ui.node(root).scroll.y > 0.0);
		moved(&mut app, 1, None);
		advance(&mut app, 1500.0);
		assert!(!app.ui.contains(root));
	}
}
