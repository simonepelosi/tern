//! The plan: every `PiP` placed in its owner's frame or stashed, guests
//! included.

use super::*;

/// Lays out the active tab's `PiPs` against the stage's current size: every
/// shown `PiP`'s box, deck state and z-order, and the stash tabs. Stored for
/// [`sync`]; the stage asks [`Pips::shows`] meanwhile.
pub fn plan(app: &mut Tern) {
	let _span = tracing::trace_span!("pip_layout").entered();
	let size = app.ui.box_size(app.stage.root());
	app.pip.stage = size;
	let (placed, tabs) = compute(app, size);
	app.pip.next = placed;
	app.pip.next_tabs = tabs;
}

/// [`plan`]'s layout on a stage of `size` px.
pub(super) fn compute(app: &mut Tern, size: stencil_math::Size) -> (Vec<Placed>, Vec<Stashed>) {
	let Some(tab) = app.session.tab() else {
		return (Vec::new(), Vec::new());
	};
	// Not laid out yet (the first frame): nothing to place against.
	if size.w <= 0.0 || size.h <= 0.0 {
		return (Vec::new(), Vec::new());
	}
	let rects = laid_rects(tab);
	let guests = guests(app, tab, &rects);
	if tab.pips.is_empty() && guests.is_empty() {
		return (Vec::new(), Vec::new());
	}
	// The tab's own `PiPs`, then the guests bound to the leaves they show over.
	let pips: Cow<'_, [crate::layout::Pip]> = if guests.is_empty() {
		Cow::Borrowed(&tab.pips)
	} else {
		Cow::Owned(
			tab.pips
				.iter()
				.cloned()
				.chain(guests.iter().map(|(pip, _)| pip.clone()))
				.collect(),
		)
	};
	let guest_of = |pane: u64| guests.iter().find(|(p, _)| p.pane == pane).map(|&(_, o)| o);
	let l = looks(app);
	let head = heads(app, rects.len() > 1);
	let focus = tab.focus;
	let dragged = app.pip.drag.as_ref().filter(|d| d.lifted).map(|d| d.pane);
	let mut placed = Vec::new();
	let mut tabs: Vec<Stashed> = Vec::new();
	let mut crowded = Vec::new();
	for &(owner, o) in &rects {
		let f = framing(o, size, l, head);
		let room = roomy(&f, l);
		let size_of = |app: &Tern, pip: &crate::layout::Pip, mode: Mode| -> Size {
			if mode == Mode::Expanded {
				return f.px.size();
			}
			let aspect = aspect(app, pip.pane, mode);
			let want = match app.pip.sizing.filter(|s| s.pane == pip.pane) {
				Some(s)
					if let Some(a) = aspect
						&& s.axes == (false, true) =>
				{
					a.by_height(s.now.h)
				},
				Some(s) => s.now,
				None if mode == Mode::Glance => pip.size,
				None => pip.focused_size(),
			};
			clamp_size(want, &f, mode, aspect)
		};
		let corner_idx = |c: Corner| usize::from(c.bottom()) * 2 + usize::from(c.right());
		let mut recencies = [0u64; 4];
		for p in pips
			.iter()
			.filter(|p| p.owner == owner && p.stashed.is_none())
		{
			let slot = &mut recencies[corner_idx(p.corner)];
			*slot = (*slot).max(p.raised);
		}
		let recency = |c: Corner| recencies[corner_idx(c)];
		let first = placed.len();
		let mut corner_ranges = [(0usize, 0usize); 4];
		for side_right in [false, true] {
			let top = Corner::of(side_right, false);
			let bottom = Corner::of(side_right, true);
			// Each column: its cards (newest first) with their sizes.
			let column = |c: Corner| -> Vec<(u64, Mode, Size)> {
				crate::layout::stack(&pips, owner, c)
					.into_iter()
					.map(|pane| {
						let pip = pips
							.iter()
							.find(|p| p.pane == pane)
							.expect("stacked PiPs exist");
						let mode = mode_of(app, pane);
						(pane, mode, size_of(app, pip, mode))
					})
					.collect()
			};
			let cols = [(top, column(top)), (bottom, column(bottom))];
			if !room {
				crowded.extend(cols.iter().flat_map(|(_, c)| c.iter().map(|x| x.0)));
				continue;
			}
			let avail = f.px.h - 2.0 * l.inset;
			let height = |c: &[(u64, Mode, Size)], decked: bool| -> f32 {
				if c.is_empty() {
					return 0.0;
				}
				#[expect(clippy::cast_precision_loss, reason = "a handful of cards")]
				let (peeks, gaps) = ((c.len() - 1).min(3) as f32, (c.len() - 1) as f32);
				if decked {
					return c[0].2.h + PEEK * peeks;
				}
				c.iter().map(|x| x.2.h).sum::<f32>() + GAP * gaps
			};
			let mut decked = [false, false];
			let total = |d: [bool; 2]| {
				let (a, b) = (height(&cols[0].1, d[0]), height(&cols[1].1, d[1]));
				a + b + if a > 0.0 && b > 0.0 { GAP } else { 0.0 }
			};
			// The column that changed last collapses first.
			let order = if recency(top) >= recency(bottom) {
				[0, 1]
			} else {
				[1, 0]
			};
			for i in order {
				if total(decked) > avail && cols[i].1.len() > 1 {
					decked[i] = true;
				}
			}
			for (i, (corner, col)) in cols.iter().enumerate() {
				let start = placed.len();
				let other = height(&cols[1 - i].1, decked[1 - i]);
				let fanned = decked[i]
					&& app
						.pip
						.fan
						.is_some_and(|(o, c, _)| o == owner && c == *corner);
				let room_here = avail - if other > 0.0 { other + GAP } else { 0.0 };
				let step = if fanned && col.len() > 1 {
					#[expect(clippy::cast_precision_loss, reason = "few cards")]
					let fit =
						(room_here - col.last().map_or_default(|x| x.2.h)) / (col.len() - 1) as f32;
					let natural = col
						.iter()
						.map(|x| x.2.h + GAP)
						.fold(f32::INFINITY, f32::min);
					Some(fit.min(natural).max(PEEK * 2.0))
				} else {
					None
				};
				let mut off = 0.0;
				for (slot, &(pane, mode, sz)) in col.iter().enumerate() {
					let deck = match (decked[i] && step.is_none(), slot) {
						(false, _) | (true, 0) => Deck::Whole,
						(true, 1..=3) => Deck::Peek(u8::try_from(slot).unwrap_or(3)),
						(true, _) => Deck::Hidden,
					};
					let at = match step {
						#[expect(clippy::cast_precision_loss, reason = "few cards")]
						Some(s) => s * slot as f32,
						None if decked[i] => 0.0,
						None => off,
					};
					let bx = if mode == Mode::Expanded {
						f.px
					} else {
						corner_box(&f, *corner, sz, at, l.inset)
					};
					off += sz.h + GAP;
					let z = if Some(pane) == dragged {
						27
					} else if mode != Mode::Glance || pane == focus {
						26
					} else {
						match deck {
							Deck::Whole if decked[i] => 25,
							Deck::Whole => 24,
							Deck::Peek(n) => 24 - i32::from(n),
							Deck::Hidden => 21,
						}
					};
					placed.push(Placed {
						pane,
						owner,
						guest: guest_of(pane),
						corner: *corner,
						mode,
						frame: f,
						bx,
						slot,
						deck,
						z,
					});
				}
				corner_ranges[corner_idx(*corner)] = (start, placed.len());
			}
		}
		// Columns share no edge across the frame, so a narrow owner can put
		// a left card over a right one (bottom left under bottom right after
		// a dock): the older corner's cards go to stash tabs on their side.
		// Focused and dragged cards may cover others for a while.
		let resting =
			|p: &Placed| p.mode == Mode::Glance && p.deck != Deck::Hidden && Some(p.pane) != dragged;
		let mut bounds: [Option<(Vec2, Vec2)>; 4] = [None; 4];
		for p in placed[first..].iter().filter(|p| resting(p)) {
			let i = corner_idx(p.corner);
			let b = &mut bounds[i];
			*b = Some(match *b {
				Some((lo, hi)) => (lo.min(p.bx.origin()), hi.max(p.bx.max())),
				None => (p.bx.origin(), p.bx.max()),
			});
		}
		let mut eliminated = [false; 4];
		for left in [Corner::TopLeft, Corner::BottomLeft] {
			for right in [Corner::TopRight, Corner::BottomRight] {
				let (li, ri) = (corner_idx(left), corner_idx(right));
				if eliminated[li] || eliminated[ri] {
					continue;
				}
				let (Some((llo, lhi)), Some((rlo, rhi))) = (bounds[li], bounds[ri]) else {
					continue;
				};
				if lhi.x + GAP <= rlo.x || lhi.y <= rlo.y || rhi.y <= llo.y {
					continue;
				}
				let ((ls, le), (rs, re)) = (corner_ranges[li], corner_ranges[ri]);
				let overlap = placed[ls..le].iter().filter(|p| resting(p)).any(|a| {
					placed[rs..re].iter().filter(|p| resting(p)).any(|b| {
						a.bx.x + a.bx.w + GAP > b.bx.x
							&& a.bx.y < b.bx.y + b.bx.h
							&& b.bx.y < a.bx.y + a.bx.h
					})
				});
				if overlap {
					let older = if recency(left) >= recency(right) {
						right
					} else {
						left
					};
					eliminated[corner_idx(older)] = true;
				}
			}
		}
		if eliminated.iter().any(|&e| e) {
			let mut write = first;
			for read in first..placed.len() {
				let p = &placed[read];
				if eliminated[corner_idx(p.corner)] {
					crowded.push(p.pane);
				} else {
					placed.swap(write, read);
					write += 1;
				}
			}
			placed.truncate(write);
		}
		// Stash tabs down each edge, from where the corner slot would be.
		for p in tab.pips.iter().filter(|p| p.owner == owner) {
			let side = match p.stashed {
				Some(side) => side,
				None if crowded.contains(&p.pane) => p.corner.side(),
				None => continue,
			};
			let sz = clamp_size(p.size, &f, Mode::Glance, None);
			let slot = corner_box(&f, p.corner, sz, 0.0, l.inset);
			let x = if side == Side::Right {
				f.px.x + f.px.w - TAB.w
			} else {
				f.px.x
			};
			let lo = f.px.y + 4.0;
			let hi = (f.px.y + f.px.h - TAB.h - 4.0).max(lo);
			let mut y = (slot.center().y - TAB.h / 2.0).clamp(lo, hi);
			while tabs
				.iter()
				.any(|t| t.side == side && t.frame.px == f.px && (t.bx.y - y).abs() < TAB.h + TAB_GAP)
			{
				y += TAB.h + TAB_GAP;
			}
			tabs.push(Stashed {
				pane: p.pane,
				side,
				bx: gfx::Rect::new(x, y.min(hi + TAB.h), TAB.w, TAB.h),
				frame: f,
			});
		}
	}
	// A guest out of room just doesn't show here: its stash tab would be its
	// own tab's.
	crowded.retain(|&pane| guest_of(pane).is_none());
	app.pip.crowded = crowded;
	(placed, tabs)
}

/// The guests of `tab` (laid out as `rects`): browser `PiPs` scripts opened
/// (an agent's page) floating in another tab or session, shown here too
/// while scripts are at work on them
/// ([`busy`](crate::view::automation::Automation::busy)) so the user sees what
/// the agent does wherever they look. The user's own pages scripts took
/// over stay in their tab. Each is bound to the leaf at its corner of the
/// stage and stacked behind the tab's own `PiPs`; it stays a passive card
/// ([`press`] takes the user to its owner). Returned with the block each
/// floats over in its own tab; none while ⌃⌥⌘P hides them.
pub(super) fn guests(
	app: &Tern,
	tab: &crate::session::Tab,
	rects: &[(u64, Rect)],
) -> Vec<(crate::layout::Pip, u64)> {
	if app.pip.guests_hidden {
		return Vec::new();
	}
	app.session
		.tabs
		.iter()
		.filter(|t| t.id != tab.id)
		.flat_map(|t| &t.pips)
		.filter(|p| {
			p.stashed.is_none()
				&& app
					.stage
					.registered::<stencil_kit::browser::Browser>(p.pane)
					.is_some()
				&& app.automation.busy(p.pane, app.ui.now)
				&& !app.automation.adopted(p.pane)
		})
		.filter_map(|p| {
			let host = leaf_at(rects, p.corner)?;
			Some((crate::layout::Pip { owner: host, raised: 0, ..p.clone() }, p.owner))
		})
		.collect()
}

/// The leaf of `rects` (stage fractions) at the stage's `corner`.
pub(super) fn leaf_at(rects: &[(u64, Rect)], corner: Corner) -> Option<u64> {
	let x = if corner.right() { 0.999 } else { 0.001 };
	let y = if corner.bottom() { 0.999 } else { 0.001 };
	rects
		.iter()
		.find(|(_, r)| (r.x..=r.x + r.w).contains(&x) && (r.y..=r.y + r.h).contains(&y))
		.or_else(|| rects.first())
		.map(|&(id, _)| id)
}

// ------------------------------------------------------------ applying
