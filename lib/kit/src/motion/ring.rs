//! A ring of cards turning in depth: the carousel an agent's run shows its
//! subagents on, each card placed by its angle from the front and seen in
//! perspective.
//!
//! A ring of equal cards about a horizontal axis,
//! [`S`] degrees apart, the front card flat and at its full size, the others
//! smaller, tilted, fogged and blurred by their distance from the front.
//! Points project into px about the ring's axis (the front card's center);
//! a host adds where that axis sits. All math is `f64` like JavaScript's, so
//! formatted transforms match Chrome's strings digit for digit.

/// The perspective a ring is seen in (px): the eye's distance from the
/// front card (`G.P`).
pub const PERSPECTIVE: f64 = 1150.0;
/// Angular spacing between ring slots in degrees (`G.S`).
pub const S: f64 = 40.0;
/// Ring depth radius (px, `G.Rz`).
pub const RZ: f64 = 320.0;
/// Scale of the cards one slot from the front (`G.s1`).
pub const S1: f64 = 0.5;
/// Degrees → radians (`DEG`).
pub const DEG: f64 = std::f64::consts::PI / 180.0;
/// Tilt per slot of angular distance (`G.TILT`).
const TILT: f64 = 0.95;
/// Maximum card tilt in degrees (`G.TMAX`).
const TMAX: f64 = 66.0;
/// How far the cards one slot away tuck under the front card (px,
/// `G.overlap`).
const OVERLAP: f64 = 26.0;
/// How far outside the cards a rail runs (px).
const RAIL_OUT: f64 = 24.0;
/// The step [`Ring::solve`] shrinks the front card by (px).
const SOLVE_STEP: f64 = 6.0;
/// The margin [`Ring::solve`] keeps the ±2 cards inside their box (px).
const SOLVE_MARGIN: f64 = 18.0;
/// The shortest front card [`Ring::solve`] settles for (px).
const SOLVE_MIN: f64 = 320.0;

/// Ring slots handed out in order (`SLOTS`): alternating sides, nearest
/// first.
pub const SLOTS: [f64; 7] = [1.0, -1.0, 2.0, -2.0, 3.0, -3.0, 4.0];

/// A ring's dimensions, from the size of its front card.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ring {
	/// Front card height (`G.H`).
	pub h:    f64,
	/// Ring height radius (`G.Ry`): the cards one slot away tuck
	/// [`OVERLAP`] px under the front one.
	pub ry:   f64,
	/// Half-distance between the two rails (`G.rail`): just outside the
	/// cards one slot away.
	pub rail: f64,
}

impl Ring {
	/// The ring for a front card of `w`×`h` px.
	pub fn new(w: f64, h: f64) -> Self {
		let a = S * DEG;
		let f1 = PERSPECTIVE / (PERSPECTIVE - RZ * (a.cos() - 1.0));
		let ph = h * S1 * f1 * ((S * TILT).min(TMAX) * DEG).cos();
		let ry = (h / 2.0 + ph / 2.0 - OVERLAP) / (a.sin() * f1);
		Self { h, ry, rail: w / 2.0 * S1 + RAIL_OUT }
	}

	/// `solveRing`: the ring whose front card, `w` wide and at most `h`
	/// tall, is as tall as it can be (in 6 px steps) while the ±2 cards' far
	/// edge stays 18 px inside a box `box_h` tall centered on the axis.
	pub fn solve(w: f64, h: f64, box_h: f64) -> Self {
		let mut h = h;
		loop {
			let ring = Self::new(w, h);
			let g2 = ring.geom(2.0 * S);
			let top = (box_h / 2.0 + proj_local(&g2, 0.0, -h / 2.0, None).y)
				.min(box_h / 2.0 + proj_local(&g2, 0.0, h / 2.0, None).y);
			if top >= SOLVE_MARGIN || h <= SOLVE_MIN {
				return ring;
			}
			h -= SOLVE_STEP;
		}
	}

	/// Where a card `alpha` degrees around the ring from the front sits
	/// (`geom(alpha)`).
	pub fn geom(&self, alpha: f64) -> Geom {
		let ar = alpha * DEG;
		let d = alpha.abs() / S;
		// Tilt grows slower past ±1 so the ±2 cards stay legible strips
		// instead of going edge-on.
		let td = d.min(1.0) * S * TILT + (d - 1.0).max(0.0) * 12.0;
		Geom {
			y: -self.ry * ar.sin(),
			z: RZ * (ar.cos() - 1.0),
			tilt: sign(alpha) * td.min(TMAX),
			s: scale_at(d),
			d,
		}
	}
}

/// Where a card sits on the ring ([`Ring::geom`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Geom {
	/// Vertical offset from the ring axis (px).
	pub y:    f64,
	/// Depth offset (px, ≤ 0: away from the viewer).
	pub z:    f64,
	/// Tilt about the horizontal axis in degrees.
	pub tilt: f64,
	/// Scale.
	pub s:    f64,
	/// Angular distance from the front in slots.
	pub d:    f64,
}

/// Pointer parallax tilting a whole ring, eased toward its target each
/// frame (`par`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Par {
	/// Current tilt about the horizontal axis in degrees.
	pub x:  f64,
	/// Current tilt about the vertical axis in degrees.
	pub y:  f64,
	/// Target horizontal tilt.
	pub tx: f64,
	/// Target vertical tilt.
	pub ty: f64,
}

/// A point projected about the ring's axis (px) plus its depth.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Projected {
	/// Right of the axis.
	pub x: f64,
	/// Below the axis.
	pub y: f64,
	/// Depth after parallax.
	pub z: f64,
}

/// Hermite smoothstep on `0..=1` (`smooth`).
pub fn smooth(t: f64) -> f64 {
	t * t * (3.0 - 2.0 * t)
}

/// Wraps an angle in degrees into `-180..180` (`wrap`), with JavaScript's
/// remainder.
pub fn wrap(a: f64) -> f64 {
	((a + 180.0) % 360.0 + 360.0) % 360.0 - 180.0
}

/// Card scale at ring distance `d` in slots (`scaleAt`).
pub fn scale_at(d: f64) -> f64 {
	if d <= 1.0 {
		1.0 - (1.0 - S1) * smooth(d)
	} else {
		S1 - 0.06 * (d - 1.0).min(2.5)
	}
}

/// Card opacity at ring distance `d` (`opacityAt`).
pub fn opacity_at(d: f64) -> f64 {
	if d <= 1.0 {
		1.0 - 0.04 * d
	} else if d <= 2.0 {
		0.96 - 0.26 * (d - 1.0)
	} else {
		(0.7 - 0.3 * (d - 2.0)).max(0.08)
	}
}

/// Fog over a card at ring distance `d` (0 to 1, `fogAt`).
pub fn fog_at(d: f64) -> f64 {
	if d <= 1.0 {
		0.16 * smooth(d)
	} else {
		(0.16 + 0.22 * (d - 1.0)).min(0.8)
	}
}

/// Depth-of-field blur in px at ring distance `d` (`blurAt`).
pub fn blur_at(d: f64) -> f64 {
	if d <= 1.0 {
		0.35 * d * d
	} else {
		(0.35 + 1.1 * (d - 1.0) + 1.6 * (d - 2.0).max(0.0)).min(6.0)
	}
}

/// Projects ring-space (`x`, `y`, `z`) into px about the ring's axis
/// (`proj3`), tilted by `par` about the ring's center; `None` leaves it
/// flat.
pub fn proj3(x: f64, y: f64, z: f64, par: Option<&Par>) -> Projected {
	let (mut x, mut y, mut z) = (x, y, z + RZ);
	if let Some(par) = par {
		let (s, c) = (par.x * DEG).sin_cos();
		(y, z) = (y * c - z * s, y * s + z * c);
		let (s, c) = (par.y * DEG).sin_cos();
		(x, z) = (x * c + z * s, -x * s + z * c);
	}
	z -= RZ;
	let f = PERSPECTIVE / (PERSPECTIVE - z);
	Projected { x: x * f, y: y * f, z }
}

/// Projects card-local (`lx`, `ly`) (origin at the card's center) of a card
/// placed at `g` (`projLocal`).
pub fn proj_local(g: &Geom, lx: f64, ly: f64, par: Option<&Par>) -> Projected {
	let (x, y) = (lx * g.s, ly * g.s);
	let (s, c) = (g.tilt * DEG).sin_cos();
	let (y, z) = (y * c, y * s);
	proj3(x, y + g.y, z + g.z, par)
}

/// The slot a new card takes on a ring whose cards hold `used` (`assignSlot`).
///
/// A child of the card at slot `parent` stays on that card's side; children
/// of the front card (`parent` 0, of which `kids` came before) alternate
/// sides. Past [`SLOTS`] cards spread by 1.5 slots per card, falling back
/// to the widest open gap when that would put one on the front sheet or
/// on an earlier card.
pub fn slot(used: &[f64], parent: f64, kids: usize) -> f64 {
	let order: Vec<f64> = if parent == 0.0 {
		if kids % 2 == 1 {
			SLOTS
				.iter()
				.copied()
				.filter(|&k| k < 0.0)
				.chain(SLOTS)
				.collect()
		} else {
			SLOTS.to_vec()
		}
	} else {
		let side = sign(parent);
		SLOTS
			.iter()
			.copied()
			.filter(|&k| sign(k) == side)
			.chain(SLOTS)
			.collect()
	};
	if let Some(named) = order.into_iter().find(|k| !used.contains(k)) {
		return named;
	}
	overflow_slot(used)
}

/// Keep the usual spread where it fits, then fill open gaps.
fn overflow_slot(used: &[f64]) -> f64 {
	const FRONT: f64 = S * 0.75;
	// The first overflow card at 60° still peeks out above the front sheet.
	#[expect(clippy::cast_precision_loss, reason = "card counts are tiny")]
	let spread = used.len() as f64 * 1.5;
	let angle = wrap(spread * S);
	if angle.abs() >= FRONT && used.iter().all(|&k| wrap(k * S - angle).abs() > 1e-6) {
		return spread;
	}

	let mut angles = Vec::with_capacity(used.len() + 1);
	angles.push(0.0);
	angles.extend(used.iter().map(|&k| wrap(k * S)));
	angles.sort_by(f64::total_cmp);

	let mut best_mid = 180.0_f64;
	let mut best_gap = -1.0_f64;
	for i in 0..angles.len() {
		let a = angles[i];
		let b = if i + 1 < angles.len() {
			angles[i + 1]
		} else {
			angles[0] + 360.0
		};
		let gap = b - a;
		let mid = wrap(a + gap / 2.0);
		if mid.abs() < FRONT {
			continue;
		}
		// Prefer wider gaps; break near-ties toward the back of the ring
		// (larger `|mid|`, e.g. `-160°` / `180°` before filling front edges).
		let better = gap > best_gap + 1e-6
			|| ((gap - best_gap).abs() <= 1e-6 && mid.abs() > best_mid.abs() + 1e-6);
		if better {
			best_gap = gap;
			best_mid = mid;
		}
	}
	best_mid / S
}

/// JavaScript's `Math.sign` (0 stays 0).
pub fn sign(x: f64) -> f64 {
	if x > 0.0 {
		1.0
	} else if x < 0.0 {
		-1.0
	} else {
		0.0
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn solves_640px_sheets_in_an_860px_cluster() {
		let r = Ring::solve(640.0, 580.0, 860.0);
		assert!((r.h - 454.0).abs() < 1e-12, "H {}", r.h);
		assert!((r.ry - 472.200_229_090_511_1).abs() < 1e-9, "Ry {}", r.ry);
		assert!((r.rail - 184.0).abs() < 1e-12);
	}

	#[test]
	fn a_taller_front_card_spreads_the_ring() {
		let short = Ring::new(640.0, 454.0);
		let tall = Ring::new(640.0, 580.0);
		assert!(tall.ry > short.ry);
		// The ±1 cards still tuck under the front card, by about the overlap.
		for ring in [short, tall] {
			let g = ring.geom(S);
			let near = proj_local(&g, 0.0, ring.h / 2.0, None).y;
			let tuck = near + ring.h / 2.0;
			assert!(tuck > 0.0 && tuck < 2.0 * OVERLAP, "{tuck} under a {} px card", ring.h);
		}
	}

	#[test]
	fn the_front_card_is_flat_and_centered() {
		let ring = Ring::new(640.0, 580.0);
		let g = ring.geom(0.0);
		assert_eq!(g, Geom { y: 0.0, z: 0.0, tilt: 0.0, s: 1.0, d: 0.0 });
		let p = proj_local(&g, 0.0, 0.0, Some(&Par::default()));
		assert!(p.x.abs() < 1e-12 && p.y.abs() < 1e-12);
	}

	#[test]
	fn wrap_matches_javascript_remainder() {
		assert!((wrap(190.0) + 170.0).abs() < 1e-12);
		assert!((wrap(-190.0) - 170.0).abs() < 1e-12);
		assert!((wrap(180.0) + 180.0).abs() < 1e-12);
		assert!((wrap(-40.0) + 40.0).abs() < 1e-12);
	}

	#[test]
	fn distance_curves_are_continuous_at_slot_boundaries() {
		for f in [scale_at, opacity_at, fog_at, blur_at] {
			for d in [1.0_f64, 2.0] {
				assert!((f(d - 1e-9) - f(d + 1e-9)).abs() < 1e-6, "discontinuity at {d}");
			}
		}
	}

	#[test]
	fn slots_alternate_sides_and_children_keep_their_parents_side() {
		let mut used = Vec::new();
		for kids in 0..4 {
			let s = slot(&used, 0.0, kids);
			used.push(s);
		}
		assert_eq!(used, [1.0, -1.0, 2.0, -2.0]);
		// A child of the card below the front stays below.
		assert_eq!(slot(&used, -1.0, 0), -3.0);
		// Keep the first free spread position, but never wrap onto the
		// front sheet or another card.
		let mut ring_used: Vec<f64> = SLOTS.to_vec();
		for kids in SLOTS.len()..30 {
			let s = slot(&ring_used, 0.0, kids);
			if kids == SLOTS.len() {
				assert!((s - 10.5).abs() < 1e-12, "the eighth card stays visible at 60°");
			}
			let alpha = wrap(s * S);
			assert!(
				alpha.abs() >= S * 0.75,
				"overflow slot {s} (card #{kids}) wrapped onto front band at {alpha}°"
			);
			for &prev in &ring_used {
				let dist = wrap(alpha - wrap(prev * S)).abs();
				assert!(dist > 1e-3, "overflow slot {s} ({alpha}°) collided with existing slot {prev}");
			}
			ring_used.push(s);
		}
	}
}
