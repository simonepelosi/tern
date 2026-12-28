//! Stashed `PiPs` and decks: the stash tabs, the decks' `+N` chips, a deck
//! fanned out, and a stashed card brought back.

use stencil_i18n::tr;
use stencil_icons::AnyIcon;
use stencil_ui::PointerType;

use super::*;

const RESTORE_DISTANCE: f32 = 32.0;

/// A finger that went down on a phone stash tab, which holds it until it
/// lifts: only where it lifts decides whether the card comes back.
struct Pull {
	pointer: u32,
	side:    Side,
	start:   Vec2,
}

impl Pull {
	fn begin(doc: &mut Document, ev: &Event, side: Side) {
		let node = ev.current;
		doc.set_state(node, Self { pointer: ev.pointer.id, side, start: Vec2::new(ev.x, ev.y) });
		doc.set_pointer_capture(node);
	}

	fn end(doc: &mut Document, ev: &Event) -> Option<Self> {
		let node = ev.current;
		doc.state::<Self>(node)
			.filter(|pull| pull.pointer == ev.pointer.id)?;
		doc.take_state::<Self>(node)
	}

	fn restores(&self, ev: &Event, side: Option<Side>) -> bool {
		let delta = Vec2::new(ev.x, ev.y) - self.start;
		let inward = if self.side == Side::Left {
			delta.x
		} else {
			-delta.x
		};
		side == Some(self.side) && inward >= RESTORE_DISTANCE && inward > delta.y.abs()
	}
}

/// A stash tab stays attached to its pane when neighboring cards move.
pub(super) fn sync_tabs(app: &mut Tern, tabs: &[Stashed], prev: &[Placed]) {
	let host = app.pip.tabs;
	let size = app.pip.stage;
	let phone = crate::view::phone::on(app);
	let ui = &mut app.ui;
	let session = &app.session;
	let last = &app.pip.tabs_laid;
	let rows = tabs.iter().map(|t| (host, t.pane, t));
	let draw = |doc: &mut Document, node: NodeId, t: &Stashed| {
		let id = t.pane;
		let right = t.side == Side::Right;
		let pull_side = if phone {
			session.pip(id).and_then(|pip| pip.stashed)
		} else {
			None
		};
		let fresh = !last.iter().any(|x| x.pane == id) && prev.iter().any(|p| p.pane == id);
		let pane = session.pane(id);
		let name = pane.map_or_default(|p| p.label());
		let glyph = pane.map_or_else(|| Icon::Terminal.any(), crate::session::Pane::icon);
		let alert = pane.is_some_and(|p| p.signals.alert.is_some());
		let chev = if right { Icon::Back } else { Icon::ChevR };
		ui!(patch doc, node =>
			<button class="tn-pip-tab on" class:r={right} class:arrive={fresh}
				title={tr!("blocks.pip.show_name_shortcut", name = &name, shortcut = Command::PipStashAll.shortcut())}
				aria-label={tr!("blocks.pip.show_name", name = stencil_i18n::Arg::display(&name))}
				on:pointerdown={move |doc, ev| {
					ev.stop();
					if ev.button == PointerButton::Primary && ev.pointer.kind == PointerType::Touch
						&& let Some(side) = pull_side
					{
						Pull::begin(doc, ev, side);
					}
				}}
				on:pointercancel={|doc, ev| { Pull::end(doc, ev); }}
				on:pointerup={move |doc, ev| {
					// A long press sends a secondary press and release while
					// the finger is still down.
					if ev.button == PointerButton::Primary
						&& let Some(pull) = Pull::end(doc, ev)
						&& pull.restores(ev, pull_side)
					{
						ev.stop();
						super::super::defer(doc, move |app| unstash(app, id));
					}
				}}
				on:click={move |doc, ev| {
					ev.stop();
					super::super::defer(doc, move |app| unstash(app, id));
				}}>
				<i:{chev}/><AnyIcon props={glyph}/>
				if alert { <span class="tn-pip-dot"/> }
			</button>
		);
		doc.set_style(node, box_style(t.bx, &t.frame, Corner::of(right, false), size));
	};
	ui.reconcile_children(
		host,
		rows,
		|doc, parent, _, t| {
			let node = doc.create(stencil_ui::Tag::Button);
			doc.append(parent, node);
			// Over a page, or the page would hide it.
			doc.set_native_hole(node, true);
			draw(doc, node, t);
			node
		},
		|doc, node, _, t| draw(doc, node, t),
	);
}

/// Puts a `+N` chip on each deck's front card.
pub(super) fn sync_chips(app: &mut Tern, placed: &[Placed]) {
	#[derive(PartialEq, Eq, Hash)]
	struct Chip(u64);

	let stage = app.stage.root();
	let size = app.pip.stage;
	let fronts = placed
		.iter()
		.filter(|p| p.deck == Deck::Whole)
		.filter_map(|p| {
			let behind = placed
				.iter()
				.filter(|q| q.owner == p.owner && q.corner == p.corner && q.deck != Deck::Whole)
				.count();
			(behind > 0).then_some((stage, Chip(p.pane), (p, behind)))
		});
	let draw = |doc: &mut Document, node: NodeId, (p, behind): &(&Placed, usize)| {
		let (owner, corner, behind) = (p.owner, p.corner, *behind);
		// On the front card's inner top (or bottom) corner.
		let (cw, ch) = (30.0, 20.0);
		let x = if p.corner.right() {
			p.bx.x - cw / 2.0
		} else {
			p.bx.x + p.bx.w - cw / 2.0
		};
		let y = if p.corner.bottom() {
			p.bx.y - ch / 2.0
		} else {
			p.bx.y + p.bx.h - ch / 2.0
		};
		let s = box_style(gfx::Rect::new(x, y, cw, ch), &p.frame, p.corner, size)
			.with(Property::ZIndex, p.z + 1);
		doc.set_style(node, s);
		let label = tr!(
			"blocks.pip.count_plural_one_picture_in_picture_other_pictures_in",
			count = behind + 1,
			corner = p.corner.label()
		);
		ui!(patch doc, node =>
			<button class="tn-pip-chip on" title={tr!("blocks.pip.show_all")}
				aria-label={tr!("blocks.pip.show_all_label", label = stencil_i18n::Arg::display(&label))}
				on:pointerdown={|_, ev| ev.stop()}
				on:click={move |doc, ev| {
					ev.stop();
					super::super::defer(doc, move |app| fan(app, owner, corner));
				}}>
				{tr!("blocks.pip.behind", behind = behind)}
			</button>
		);
	};
	app.ui.reconcile_children(
		stage,
		fronts,
		|doc, parent, _, item| {
			let node = doc.create(stencil_ui::Tag::Button);
			doc.append(parent, node);
			draw(doc, node, item);
			node
		},
		|doc, node, _, item| draw(doc, node, item),
	);
}

/// Fans the deck in `owner`'s `corner` into an overlapping column.
pub(super) fn fan(app: &mut Tern, owner: u64, corner: Corner) {
	app.pip.fan = Some((owner, corner, None));
	app.render();
}

/// Brings stashed `PiP` `pane` back to its corner.
pub fn unstash(app: &mut Tern, pane: u64) {
	app.pip.unstash = Some(pane);
	app.session.stash_pip(pane, None);
	app.render();
}

// ------------------------------------------------------------ pointer
