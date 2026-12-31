//! Panes and new blocks dragged onto a Workplane.
//!
//! The stage's drag between splits ([`panedrag`]) asks here what a drag
//! over a Workplane, or over a card on its plane, would do, shows it on its
//! overlay and performs the drop:
//!
//! - Over the plane itself, what can lie there (a terminal block of any tab, a
//!   parked one, the block strip's terminal) lands as a sheet where it is
//!   dropped: the pointer holds the middle of its header, and the sheet takes
//!   the free place nearest that. The camera stays where the user looks, moving
//!   only as far as showing the sheet whole takes.
//! - Over a sheet or one of its tiles, any pane and any of the strip's blocks
//!   hangs off that sheet as a tile.
//!
//! Anything else finds no place: a block that is no terminal over the bare
//! plane, a sheet over itself or over what hangs off it, a pane of another
//! host.

use stencil_i18n::tr;
use stencil_math::Vec2;

use super::{Tern, arrive, local, reveal, tab_of};
use crate::{
	layout::{
		Corner, Place, Rect,
		sheet::{self, Sheet},
	},
	session::hosts::host_of,
	view::{
		addstrip::{self, Block},
		commands::Command,
		panedrag::{self, Dragged},
	},
};

/// How far under a sheet's top edge the pointer holds it as it is dropped
/// (plane px): the middle of its header.
const HELD: f32 = 18.0;

/// Where a drag over a Workplane would land.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Landing {
	/// On the plane as a sheet, centered on this point of it.
	Sheet(Vec2),
	/// Off this sheet, as a tile.
	Tile(u64),
}

/// Where `dragged` would land, held at window point `at` over pane `over`
/// of Workplane `id` (the Workplane itself, or a card on its plane);
/// `None` when it has no place there.
pub fn landing(app: &Tern, id: u64, over: u64, dragged: Dragged, at: Vec2) -> Option<Landing> {
	let tab = tab_of(app, id)?;
	if let Some(sheet) = tab.sheet_of(over) {
		let hangs = match dragged {
			Dragged::Pane(pane) => {
				!sheet.holds(pane)
					&& !app.session.indivisible(pane)
					&& host_of(pane) == host_of(sheet.pane)
			},
			Dragged::Block(_) => true,
		};
		return hangs.then_some(Landing::Tile(sheet.pane));
	}
	let lies = match dragged {
		Dragged::Pane(pane) => {
			app.session.can_lie(pane) && host_of(pane) == host_of(id) && tab.sheet(pane).is_none()
		},
		Dragged::Block(block) => block == Block::Command(Command::NewShellBlock),
	};
	if !lies {
		return None;
	}
	let held = app
		.stage
		.registered::<crate::view::workplane::WorkplaneView>(id)?
		.to_plane(local(app, id, at.x, at.y)?);
	let near = held + Vec2::new(0.0, sheet::SIZE.h / 2.0 - HELD);
	Some(Landing::Sheet(sheet::spot(&tab.sheets, near)))
}

/// Shows on the drop overlay where a drag over Workplane `id` would land:
/// the sheet it would lie as, or the sheet it would hang off. `None` hides
/// the overlay.
pub fn show(app: &mut Tern, id: u64, landing: Option<Landing>) {
	let zone = landing.and_then(|landing| {
		let (frame, label) = match landing {
			Landing::Sheet(at) => (Sheet::new(0, at, 0).frame(), tr!("stage.panedrag.sheet")),
			Landing::Tile(sheet) => {
				(tab_of(app, id)?.sheet(sheet)?.frame(), tr!("stage.panedrag.tile"))
			},
		};
		let lens = app
			.stage
			.registered::<crate::view::workplane::WorkplaneView>(id)?
			.lens();
		let corner = lens.to_stage(Vec2::new(frame.x, frame.y));
		let stage = app.ui.box_size(app.stage.root());
		(stage.w > 0.0 && stage.h > 0.0).then(|| {
			let zone = Rect {
				x: corner.x / stage.w,
				y: corner.y / stage.h,
				w: frame.w * lens.cam.k / stage.w,
				h: frame.h * lens.cam.k / stage.h,
			};
			(zone, label)
		})
	});
	panedrag::show_zone(app, zone.as_ref().map(|(zone, label)| (*zone, &**label)));
}

/// Lands `dragged` on Workplane `id` where `landing` says: a pane moves
/// there, a strip's block opens there. Whether anything landed.
pub fn commit(app: &mut Tern, id: u64, dragged: Dragged, landing: Landing) -> bool {
	let came = match (dragged, landing) {
		(Dragged::Pane(pane), Landing::Sheet(at)) => {
			app.session.lay(pane, id, Some(at)).then_some(pane)
		},
		(Dragged::Pane(pane), Landing::Tile(sheet)) => app
			.session
			.move_pane(pane, sheet, Place::Float(Corner::TopRight))
			.then_some(pane),
		(Dragged::Block(_), Landing::Sheet(at)) => addstrip::lay(app, id, at),
		(Dragged::Block(block), Landing::Tile(sheet)) => addstrip::hang(app, block, sheet),
	};
	let Some(came) = came else {
		return false;
	};
	// A sheet lies where the user put it: no flight frames it.
	if matches!(landing, Landing::Sheet(_))
		&& let Some(known) = app
			.stage
			.registered_mut::<crate::view::workplane::WorkplaneView>(id)
			.and_then(|view| view.known.as_mut())
	{
		known.push(came);
	}
	app.render();
	arrive(app, came);
	// A tile hangs beside its sheet, which may be out of sight.
	if matches!(landing, Landing::Tile(_)) {
		reveal(app, id, came);
	}
	true
}

#[cfg(test)]
mod tests {
	use stencil_ui::{DragData, DragOps, DropOp, InputEvent, Modifiers, input::DragKinds};

	use super::*;
	use crate::{session::Session, settings::Settings};

	/// A window on an empty Workplane, two shells split in the tab before
	/// it: the app, the shells and the Workplane.
	fn window() -> (Tern, [u64; 2], u64) {
		let settings = Settings { shell: String::from("/bin/sh"), ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		Command::SplitRight.run(&mut app);
		let shells = app.session.tab().expect("a tab").root.leaves();
		let plane = app.session.new_workplane();
		app.ui.update(1000.0);
		settle(&mut app);
		(app, [shells[0], shells[1]], plane)
	}

	/// Drags pane `pane` to window point (`x`, `y`) and drops it there, the
	/// panes' motion over by the time it returns; what the window answered
	/// the drag hovering there.
	fn drop_at(app: &mut Tern, pane: u64, x: f32, y: f32) -> Option<DropOp> {
		panedrag::begin(app, Dragged::Pane(pane));
		let (mods, allowed) = (Modifiers::default(), DragOps::MOVE);
		let kinds = DragKinds { text: true, ..DragKinds::default() };
		app.ui
			.handle_input(InputEvent::DragEnter { x, y, kinds, allowed, mods });
		app.drain_deferred();
		let answer = app.ui.input().drop_operation();
		let text = Some(format!("{}{pane}", panedrag::PAYLOAD));
		let data = DragData { text, ..DragData::default() };
		app.ui
			.handle_input(InputEvent::Drop { x, y, data, op: DropOp::Move });
		app.drain_deferred();
		settle(app);
		answer
	}

	/// Lets what moves come to rest: frames a second apart, each with the
	/// window's post-layout pass (the size observers measure the surface).
	fn settle(app: &mut Tern) {
		for _ in 0..4 {
			app.render();
			let now = app.ui.now;
			app.ui.update(now + 1000.0);
			app.ui.begin_layout_batch();
			app.ui.finish_layout(|_| {});
			app.ui.run_callbacks();
			app.drain_deferred();
		}
	}

	#[test]
	fn a_terminal_lies_where_it_is_dropped_and_a_pane_hangs_off_the_sheet_it_is_dropped_on() {
		let (mut app, [first, second], plane) = window();
		let surface = app
			.stage
			.registered::<crate::view::workplane::WorkplaneView>(plane)
			.expect("the view")
			.root;
		let r = app.ui.rect(surface).raw();
		let (x, y) = (r.x + r.w * 0.3, r.y + r.h * 0.2);
		assert_eq!(drop_at(&mut app, first, x, y), Some(DropOp::Move), "the plane takes it");
		let tab = tab_of(&app, plane).expect("the Workplane's tab");
		assert_eq!(tab.sheets.iter().map(|s| s.pane).collect::<Vec<_>>(), [first]);
		// The pointer holds the middle of its header.
		let card = app
			.ui
			.rect(app.stage.pane_root(first).expect("its view"))
			.raw();
		assert!((card.center().x - x).abs() < 1.5, "{card:?} is centered under {x}");
		assert!((y - card.y - HELD).abs() < 1.5, "{card:?} hangs by its header from {y}");

		// On the sheet, the other shell hangs off it and its tab is gone.
		let Vec2 { x, y } = card.center();
		assert_eq!(drop_at(&mut app, second, x, y), Some(DropOp::Move), "the sheet takes it");
		let tab = tab_of(&app, plane).expect("the Workplane's tab");
		let tiles: Vec<u64> = tab.sheets[0].tiles.iter().map(|t| t.pane).collect();
		assert_eq!((tiles, app.session.tabs.len()), (vec![second], 1));
	}

	#[test]
	fn the_strips_terminal_starts_a_sheet_on_the_plane_and_a_tile_on_a_sheet() {
		let (mut app, _, plane) = window();
		let r = app
			.ui
			.rect(
				app.stage
					.registered::<crate::view::workplane::WorkplaneView>(plane)
					.expect("the view")
					.root,
			)
			.raw();
		let at = Vec2::new(r.x + r.w * 0.4, r.y + r.h * 0.3);
		let terminal = Dragged::Block(Block::Command(Command::NewShellBlock));
		let on_plane = landing(&app, plane, plane, terminal, at).expect("a place");
		assert!(commit(&mut app, plane, terminal, on_plane));
		let sheets: Vec<u64> = tab_of(&app, plane)
			.expect("the Workplane's tab")
			.sheets
			.iter()
			.map(|s| s.pane)
			.collect();
		let &[sheet] = sheets.as_slice() else {
			panic!("one sheet lies there, not {sheets:?}");
		};
		assert!(app.session.can_lie(sheet), "a shell");

		let on_sheet = landing(&app, plane, sheet, terminal, at).expect("the sheet");
		assert_eq!(on_sheet, Landing::Tile(sheet));
		assert!(commit(&mut app, plane, terminal, on_sheet));
		let tab = tab_of(&app, plane).expect("the Workplane's tab");
		assert_eq!((tab.sheets.len(), tab.sheets[0].tiles.len()), (1, 1));
		assert_eq!(app.session.tabs.len(), 2, "no tab opened for either");
	}

	#[test]
	fn only_what_can_lie_finds_a_place_on_the_bare_plane_and_a_sheet_takes_any_block_but_itself() {
		let (mut app, [first, second], plane) = window();
		let r = app
			.ui
			.rect(
				app.stage
					.registered::<crate::view::workplane::WorkplaneView>(plane)
					.expect("the view")
					.root,
			)
			.raw();
		let at = Vec2::new(r.x + r.w * 0.5, r.y + r.h * 0.5);
		let browser = Dragged::Block(Block::Command(Command::NewBrowserBlock));
		let on_plane = |app: &Tern, dragged| landing(app, plane, plane, dragged, at);
		assert_eq!(on_plane(&app, browser), None, "a page is no sheet");
		assert_eq!(on_plane(&app, Dragged::Pane(plane)), None, "nor is the Workplane");
		assert!(matches!(
			on_plane(&app, Dragged::Block(Block::Command(Command::NewShellBlock))),
			Some(Landing::Sheet(_))
		));
		assert!(app.session.lay(first, plane, None));
		let on_sheet = |app: &Tern, dragged| landing(app, plane, first, dragged, at);
		assert_eq!(on_sheet(&app, browser), Some(Landing::Tile(first)));
		assert_eq!(on_sheet(&app, Dragged::Pane(second)), Some(Landing::Tile(first)));
		assert_eq!(on_sheet(&app, Dragged::Pane(first)), None, "not off itself");
		assert_eq!(on_plane(&app, Dragged::Pane(first)), None, "it lies there already");
	}
}
