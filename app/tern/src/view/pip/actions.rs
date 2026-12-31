//! Commands and queries on the `PiPs`: pop out and dock, expand, keyed resizes,
//! stash, the menu, state.

use stencil_i18n::tr;

use super::*;
use crate::view::keymap::command_label;

/// ⌃⌘P: pops the focused split pane out, or docks the focused `PiP` back.
///
/// A pane pops out over the block taking its place, in the corner nearest it. A
/// `PiP` docks where it came from when that split is still there, else beside
/// its owner. The glimpse floats over its owner. A tab of one block has
/// nothing to float over: a toast says so.
pub fn toggle(app: &mut Tern) {
	let Some(id) = app.session.focus_id() else {
		return;
	};
	if app.session.is_glimpse(id) {
		crate::view::glimpse::keep(app, crate::view::file::Where::Pip);
		return;
	}
	if app.session.is_pip(id) {
		dock_focused(app, None);
		return;
	}
	if !app.session.can_float(id) {
		stencil_kit::toast(
			&mut app.ui,
			&tr!("blocks.pip.picture_in_picture_needs_a_second_block"),
			&tr!(
				"blocks.pip.split_first_d_then_p_floats_a_block_over",
				split = command_label(Command::SplitRight, "cmd+d"),
				pip = command_label(Command::Pip, "ctrl+cmd+p"),
			),
		);
		return;
	}
	app.session.float(id, None, None);
	tracing::debug!(id, "picture in picture floated");
	app.render();
}

/// Docks the focused `PiP` (`dir`: beside its owner that way; `None`: back
/// where it came from, else on the side its corner faces), taking about its
/// own size of the owner.
pub fn dock_focused(app: &mut Tern, dir: Option<Dir>) {
	let Some(id) = app.session.focus_id().filter(|&id| app.session.is_pip(id)) else {
		return;
	};
	let share = app.pip.laid.iter().find(|p| p.pane == id).map(|p| {
		let horizontal = dir.is_none_or(|d| matches!(d, Dir::Left | Dir::Right));
		if horizontal {
			p.bx.w / p.frame.px.w.max(1.0)
		} else {
			p.bx.h / p.frame.px.h.max(1.0)
		}
	});
	app.pip.expanded = None;
	if app.session.dock_pip(id, None, dir, share) {
		tracing::debug!(id, "picture in picture docked");
		app.render();
	}
}

/// ⇧⌘↵ on a focused `PiP`: fills its frame, or back.
pub fn toggle_expand(app: &mut Tern) {
	let Some(id) = app.session.focus_id().filter(|&id| app.session.is_pip(id)) else {
		return;
	};
	app.pip.expanded = if app.pip.expanded == Some(id) {
		None
	} else {
		Some(id)
	};
	tracing::debug!(id, expanded = app.pip.expanded.is_some(), "picture in picture resized");
	app.render();
}

/// ⌃⌘←↑→↓ on a focused `PiP`: grows or shrinks it by [`KEY_STEP`] away from
/// its anchored corner.
pub fn key_resize(app: &mut Tern, dir: Dir) {
	let Some(id) = app.session.focus_id().filter(|&id| app.session.is_pip(id)) else {
		return;
	};
	let Some(p) = app.pip.laid.iter().find(|p| p.pane == id).cloned() else {
		return;
	};
	let right = p.corner.right();
	let bottom = p.corner.bottom();
	let (mut w, mut h) = (p.bx.w, p.bx.h);
	match dir {
		Dir::Left => w += if right { KEY_STEP } else { -KEY_STEP },
		Dir::Right => w += if right { -KEY_STEP } else { KEY_STEP },
		Dir::Up => h += if bottom { KEY_STEP } else { -KEY_STEP },
		Dir::Down => h += if bottom { -KEY_STEP } else { KEY_STEP },
	}
	let aspect = aspect(app, id, p.mode);
	let want = if let Some(a) = aspect.filter(|_| matches!(dir, Dir::Up | Dir::Down)) {
		a.by_height(h)
	} else {
		Size::new(w, h)
	};
	let size = clamp_size(want, &p.frame, p.mode, aspect);
	app.pip.expanded = None;
	app.session.resize_pip(id, size, p.mode != Mode::Glance);
	app.render();
}

/// Where tab `tab`'s shown `PiPs` sit on a stage of `stage` px, as fractions
/// (tab peek's thumbnails): each owner's corner columns, as the stage lays
/// them out without decks.
pub fn thumbs(tab: &crate::session::Tab, stage: stencil_math::Size) -> Vec<(u64, Rect)> {
	let (sw, sh) = (stage.w, stage.h);
	if sw <= 0.0 || sh <= 0.0 {
		return Vec::new();
	}
	let l = Looks { inset: 12.0, head: 0.0, tilt: (TILT_Y, TILT_X), lean: LEAN, r: 12.0 };
	let mut out = Vec::new();
	for (owner, o) in laid_rects(tab) {
		let f = framing(o, stage, l, false);
		for corner in Corner::ALL {
			let mut off = 0.0;
			for pane in crate::layout::stack(&tab.pips, owner, corner) {
				let Some(p) = tab.pip(pane) else {
					continue;
				};
				let sz = clamp_size(p.size, &f, Mode::Glance, None);
				if off + sz.h > f.px.h - 2.0 * l.inset {
					break;
				}
				let b = corner_box(&f, corner, sz, off, l.inset);
				off += sz.h + GAP;
				out.push((pane, Rect { x: b.x / sw, y: b.y / sh, w: b.w / sw, h: b.h / sh }));
			}
		}
	}
	out
}

/// `PiP` `id`'s box as fractions of the stage, while it shows (overlays that
/// sit on a block's corner, like the find bar, follow it).
pub fn rect_of(app: &Tern, id: u64) -> Option<Rect> {
	let p = app
		.pip
		.laid
		.iter()
		.find(|p| p.pane == id && p.deck != Deck::Hidden)?;
	let (sw, sh) = (app.pip.stage.w, app.pip.stage.h);
	(sw > 0.0 && sh > 0.0).then_some(Rect {
		x: p.bx.x / sw,
		y: p.bx.y / sh,
		w: p.bx.w / sw,
		h: p.bx.h / sh,
	})
}

/// A plugin's glance size for `PiP` `pane` (`cx.layout:float`'s `size`) in
/// outer CSS px.
///
/// Each axis up to 1 is that share of its owner's frame, above 1 about that
/// many terminal cells (columns wide; rows tall under the head strip). The
/// layout still clamps it ([`clamp_size`]). `Err` says why not:
/// it does not float, the window has not laid out yet (a share), or no
/// terminal has measured its cell yet (cells).
#[cfg(native)]
pub fn requested_size(app: &Tern, pane: u64, want: Size) -> Result<Size, Cow<'static, str>> {
	let (tab, owner) = app
		.session
		.tab_of(pane)
		.map(|at| &app.session.tabs[at])
		.and_then(|tab| tab.pip(pane).map(|pip| (tab, pip.owner)))
		.ok_or_else(|| tr!("blocks.pip.size_not_floating"))?;
	let gfx::Size { w: sw, h: sh } = app.ui.box_size(app.stage.root());
	let frame = (sw > 0.0 && sh > 0.0).then(|| {
		let rects = laid_rects(tab);
		let o = rects
			.iter()
			.find(|(id, _)| *id == owner)
			.map_or(crate::layout::FULL, |&(_, r)| r);
		let f = framing(o, gfx::Size { w: sw, h: sh }, looks(app), heads(app, rects.len() > 1));
		f.px.size()
	});
	let strip = STRIP * crate::view::zoom::factor(app);
	sized(want, frame, crate::view::stage::cell(app), strip)
}

/// [`requested_size`] against an owner frame of `frame` px and a terminal
/// cell of `cell` px, under a head strip `strip` px tall.
#[cfg(native)]
pub(super) fn sized(
	want: Size,
	frame: Option<Size>,
	cell: Option<Size>,
	strip: f32,
) -> Result<Size, Cow<'static, str>> {
	let axis = |v: f32, span: Option<f32>, unit: Option<f32>, pad: f32| {
		if v <= 1.0 {
			span
				.map(|f| (v * f).round())
				.ok_or_else(|| tr!("blocks.pip.size_no_layout"))
		} else {
			unit
				.map(|c| v.mul_add(c, pad).round())
				.ok_or_else(|| tr!("blocks.pip.size_no_cell"))
		}
	};
	Ok(Size::new(
		axis(want.w, frame.map(|f| f.w), cell.map(|c| c.w), 0.0)?,
		axis(want.h, frame.map(|f| f.h), cell.map(|c| c.h), strip)?,
	))
}

/// Whether the focused block floats (keys that act on `PiPs` apply).
pub fn focused(app: &Tern) -> bool {
	app.session
		.focus_id()
		.is_some_and(|id| app.session.is_pip(id))
}

/// ⌃⌥⌘P: hides every `PiP` of the tab against its side, and the agents'
/// pages shown from other tabs ([`guests`](super::place::guests)), or brings
/// them all back.
pub fn stash_all(app: &mut Tern) {
	// Decided by the active tab: hide while one of its floats shows, else
	// bring its hidden ones back. The guests' flag is the window's, so it
	// decides only for a tab without floats of its own.
	let hide = match app.session.tab().filter(|t| !t.pips.is_empty()) {
		Some(tab) => tab.pips.iter().any(|p| p.stashed.is_none()),
		None => !app.pip.guests_hidden,
	};
	app.session.stash_all(hide);
	app.pip.guests_hidden = hide;
	app.render();
}

/// ⌥⇧⌘B: a blank browser block born floating over the focused block
/// (bottom right), focused with its address field ready.
pub fn new_browser(app: &mut Tern, url: &str) {
	let _span = tracing::debug_span!("pip_browser_open").entered();
	crate::view::browser::navigating(0, url);
	if app.session.new_browser_pip(url).is_none() {
		stencil_kit::toast(
			&mut app.ui,
			&tr!("blocks.pip.no_block_to_float_over"),
			&tr!("blocks.pip.open_a_tab_first_t", shortcut = command_label(Command::NewTab, "cmd+t")),
		);
		return;
	}
	tracing::debug!("browser picture in picture opened");
	app.render();
	if url.is_empty() {
		crate::view::browser::focus_field(app);
	}
}

/// Moves the focused `PiP` to `corner` of its owner.
pub fn to_corner(app: &mut Tern, corner: Corner) {
	let Some(p) = app
		.session
		.focused()
		.and_then(|p| app.session.pip(p.id))
		.cloned()
	else {
		return;
	};
	if app.session.place_pip(p.pane, p.owner, corner) {
		app.render();
	}
}

/// Leaves this window's per-PiP state consistent after a render: expand
/// ends with focus, a fan with its deck.
pub(super) fn tidy(app: &mut Tern) {
	if app
		.pip
		.expanded
		.is_some_and(|id| app.session.focus_id() != Some(id))
	{
		app.pip.expanded = None;
	}
}

/// Per frame: folds a fanned deck back once the pointer left it, ends the
/// typing dodge, and re-lays `PiPs` when the stage changed size.
///
/// Their sizes and decks depend on it; positions follow in CSS. True while a
/// dwell or fold is pending.
pub fn tick(app: &mut Tern) -> bool {
	let _span = tracing::trace_span!("pip_tick").entered();
	tidy(app);
	let leaning = step_leans(app);
	if let Some((owner, corner, left)) = app.pip.fan {
		let over = app.pip.hover.is_some_and(|h| {
			app.pip
				.laid
				.iter()
				.any(|p| p.pane == h && p.owner == owner && p.corner == corner)
		});
		match (over, left) {
			(true, Some(_)) => app.pip.fan = Some((owner, corner, None)),
			(false, None) => {
				let now = app.ui.now;
				app.pip.fan = Some((owner, corner, Some(now)));
				app.ui.wake_at(now + FAN_LINGER_MS);
			},
			(false, Some(t)) if app.ui.now - t >= FAN_LINGER_MS => {
				app.pip.fan = None;
				app.render();
			},
			(false, Some(t)) => {
				app.ui.wake_at(t + FAN_LINGER_MS);
			},
			(true, None) => {},
		}
	}
	leaning
}

/// Re-fits floating cards when the stage's committed size changes.
pub fn fit(app: &mut Tern) {
	let floating = !app.pip.laid.is_empty() || app.session.tab().is_some_and(|t| !t.pips.is_empty());
	if floating && app.pip.drag.is_none() {
		let size = app.ui.box_size(app.stage.root());
		if size != app.pip.stage {
			app.render();
		}
	}
}

// ------------------------------------------------------------ menu

#[cfg(test)]
mod tick_tests {
	use crate::{layout::Corner, session::Session, settings::Settings, view::Tern};

	#[test]
	fn fanned_pip_does_not_busy_loop_while_hovered_and_wakes_once_on_leave() {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		app.ui.update(1000.0);
		let owner = 1;
		let corner = Corner::BottomRight;
		app.pip.fan = Some((owner, corner, None));

		// Leaving the deck records leave time and schedules a single wake instead
		// of busy-looping.
		assert!(!super::tick(&mut app), "fanned deck must not request continuous frames");
		assert_eq!(app.pip.fan, Some((owner, corner, Some(1000.0))));
		assert_eq!(app.ui.app_wake(), Some(1000.0 + super::FAN_LINGER_MS));

		// Before the linger deadline passes, still no continuous frame loop.
		app.ui.set_time(1200.0);
		assert!(!super::tick(&mut app));
		assert!(app.pip.fan.is_some());

		// At the deadline, the fan folds cleanly.
		app.ui.set_time(1000.0 + super::FAN_LINGER_MS);
		assert!(!super::tick(&mut app));
		assert!(app.pip.fan.is_none(), "fanned deck folds once linger elapses");
	}
}

/// `PiP` `id`'s menu: focus, return to split; Dock (a side of the split)
/// and Corner as rows of icon buttons, the current corner on the plate,
/// then float over another block; the program's own rows (Copy over a
/// selection, Paste; a terminal's Find, Clear and Restart, which a chat
/// stands over, and a lost host's text only Find); Close. Opened from toggle
/// control `invoker` when one opened it (its grip).
pub fn pip_menu(app: &mut Tern, id: u64, invoker: Option<NodeId>, x: f32, y: f32) {
	let Some(p) = app.session.pip(id).cloned() else {
		return;
	};
	let item = |label: Cow<'static, str>, icon: Icon, keys: String, f: Rc<dyn Fn(&mut Tern)>| {
		MenuItem::new(label)
			.lead(icon)
			.keys(&keys)
			.on_click(move |doc| {
				let f = Rc::clone(&f);
				super::super::defer(doc, move |app| f(app));
			})
	};
	let mut items = vec![
		item(
			tr!("blocks.pip.focus"),
			Icon::Expand,
			Command::NextPane.shortcut(),
			Rc::new(move |app| {
				app.session.focus(id);
				app.render();
			}),
		),
		item(
			tr!("blocks.pip.return_to_split"),
			Icon::PipExit,
			Command::Pip.shortcut(),
			Rc::new(move |app| {
				app.session.focus(id);
				dock_focused(app, None);
			}),
		),
		MenuItem::separator(),
	];
	let docks = [Dir::Left, Dir::Right, Dir::Up, Dir::Down].map(|dir| {
		let command = Command::PipDock(dir);
		menus::RowButton {
			icon:  command.icon(),
			title: command.label().into_owned(),
			on:    false,
			run:   Rc::new(move |app| {
				app.session.focus(id);
				dock_focused(app, Some(dir));
			}),
		}
	});
	items.push(menus::icon_row(tr!("blocks.pip.dock"), Icon::Split, docks.into()));
	let corners = Corner::ALL.map(|corner| {
		let command = Command::PipCorner(corner);
		menus::RowButton {
			icon:  command.icon(),
			title: command.label().into_owned(),
			on:    corner == p.corner,
			run:   Rc::new(move |app| {
				app.session.focus(id);
				to_corner(app, corner);
			}),
		}
	});
	items.push(menus::icon_row(tr!("blocks.pip.corner"), Icon::Pip, corners.into()));
	items.push(item(
		Command::PipOver.label(),
		Command::PipOver.icon(),
		String::new(),
		Rc::new(move |app| {
			app.session.focus(id);
			crate::view::picker::open_pip_over(app);
		}),
	));
	items.push(MenuItem::separator());
	let pane = app.session.pane(id);
	if pane.is_some_and(|p| p.body.is_program()) {
		// Copy only over a selection (the grid's, or the chat's text); a
		// chat stands over the terminal's scrollback and shell.
		let grid = pane
			.and_then(crate::session::Pane::navigable)
			.and_then(|t| t.screen().selection_text())
			.is_some_and(|t| !t.is_empty());
		let selected = grid || !stencil_ui::input::selection_text(&app.ui).is_empty();
		let chat = pane.is_some_and(crate::session::Pane::shows_chat);
		let kept = pane.is_some_and(crate::session::Pane::keeps_text);
		let commands = [
			(Command::Copy, selected),
			(Command::Paste, !kept),
			(Command::Find, !chat),
			(Command::Clear, !chat && !kept),
			(Command::Restart, !chat && app.session.restartable(id)),
		];
		for (command, _) in commands.into_iter().filter(|&(_, shown)| shown) {
			items.push(item(
				command.label(),
				command.icon(),
				command.shortcut(),
				Rc::new(move |app| {
					app.session.focus(id);
					command.run(app);
				}),
			));
		}
		items.push(MenuItem::separator());
	}
	items.push(item(
		tr!("core.menus.close"),
		Icon::X,
		Command::ClosePane.shortcut(),
		Rc::new(move |app| {
			crate::view::guard::close(app, crate::view::guard::Target::Pane(id));
		}),
	));
	match invoker {
		Some(invoker) => {
			menus::toggle_at(app, invoker, x, y, items);
		},
		None => {
			menus::open_at(app, x, y, items);
		},
	}
}

// ------------------------------------------------------------ state

/// The `state` JSON of the active tab's `PiPs`.
#[cfg(native)]
pub fn state(app: &Tern) -> serde_json::Value {
	let Some(tab) = app.session.tab() else {
		return serde_json::Value::Array(Vec::new());
	};
	tab.pips
		.iter()
		.map(|pip| {
			let laid = app.pip.laid.iter().find(|p| p.pane == pip.pane);
			let tab_box = app.pip.tabs_laid.iter().find(|t| t.pane == pip.pane);
			let focus_size = pip.focused_size();
			serde_json::json!({
				"id": pip.pane,
				"owner": pip.owner,
				"corner": pip.corner.code(),
				"slot": laid.map(|p| p.slot),
				"rect": laid.map(|p| [p.bx.x, p.bx.y, p.bx.w, p.bx.h]),
				"mode": laid.map_or("hidden", |p| p.mode.name()),
				"deck": laid.map(|p| match p.deck {
					Deck::Whole => serde_json::json!("whole"),
					Deck::Peek(n) => serde_json::json!(format!("peek{n}")),
					Deck::Hidden => serde_json::json!("hidden"),
				}),
				"tilt": laid.map(|p| { let (y, x) = rest_tilt(p); [y, x] }),
				"stage_frame": laid.map(|p| p.frame.stage),
				"stashed": pip.stashed.map(|s| if s == Side::Left { "left" } else { "right" }),
				"crowded": app.pip.crowded.contains(&pip.pane),
				"tab": tab_box.map(|t| [t.bx.x, t.bx.y, t.bx.w, t.bx.h]),
				"size": [pip.size.w, pip.size.h],
				"focus_size": [focus_size.w, focus_size.h],
				"flying": app.pip.flights.iter().any(|f| f.pane == pip.pane && app.ui.now < f.t0 + f.ms),
			})
		})
		.collect()
}

#[cfg(all(test, native))]
mod tests {
	use stencil_i18n::{Locale, with_locale};

	use super::{requested_size, sized, *};
	use crate::{session::Session, settings::Settings};

	#[test]
	fn i18n_sizing_errors_follow_the_active_locale() {
		let app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let pane = app.session.focus_id().expect("a focused tiled pane");
		let errors = || {
			[
				requested_size(&app, pane, Size::new(0.5, 0.5)).unwrap_err(),
				sized(Size::new(0.5, 0.5), None, None, 24.0).unwrap_err(),
				sized(Size::new(80.0, 24.0), None, None, 24.0).unwrap_err(),
			]
		};
		assert_eq!(with_locale(Locale::EN, errors), [
			"size not applied: block is not floating",
			"size not applied: the window has not laid out yet",
			"size not applied: no terminal has measured its cell yet",
		]);
		assert_eq!(with_locale(Locale::parse("ja").unwrap(), errors), [
			"サイズを適用できません：ブロックがフローティング表示されていません",
			"サイズを適用できません：ウィンドウのレイアウトがまだ完了していません",
			"サイズを適用できません：セルの大きさを計測したターミナルがまだありません",
		]);
		assert!(
			with_locale(Locale::EN_XA, errors)
				.iter()
				.all(|error| error.starts_with('[') && error.ends_with(']'))
		);
	}
}
