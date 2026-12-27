//! Curved geometry, tessellated: `NurbsCurve` into line strips, `Line`
//! geometry into its strips, `NurbsSurface` (FBX 6 `Nurb` models) and
//! `Patch` geometry into triangle grids. NURBS evaluate their rational
//! B-spline basis (Cox–de Boor) at `Step` samples per knot span; periodic
//! and closed forms whose knot vectors cover `order − 1` wrapped control
//! points wrap them. Surfaces get texture coordinates over their parameter
//! domain (as Maya maps NURBS) and smooth normals.

use stencil_math::{DVec3, DVec4, Vec2, Vec3};

use super::{
	geometry::{Piece, slot_of},
	tree::Node,
};
use crate::{
	Primitive,
	mesh::{Groups, accumulate_normals, unit},
};

/// Highest order (degree + 1) evaluated.
const MAX_ORDER: usize = 16;
/// Most samples along one parameter direction.
const MAX_SAMPLES: usize = 1024;

/// One parameter sample along a direction: the control points it blends
/// (index along the direction, basis weight) and where it sits in the
/// domain, 0..=1.
struct Sample {
	/// Control point index and weight.
	terms: Vec<(usize, f64)>,
	/// Normalized parameter.
	param: f64,
}

/// Control points as `[x, y, z, w]` from a `Points` array of `count`
/// points, four numbers each (three: unweighted).
fn control_points(values: &[f64], count: usize) -> Option<Vec<DVec4>> {
	if count == 0 {
		return None;
	}
	let stride = if values.len() / 4 >= count { 4 } else { 3 };
	(values.len() / stride >= count).then(|| {
		values
			.chunks_exact(stride)
			.take(count)
			.map(|c| {
				let w = if stride == 4 && c[3] > 0.0 { c[3] } else { 1.0 };
				DVec4::new(c[0], c[1], c[2], w)
			})
			.collect()
	})
}

/// B-spline samples along one direction of `points` control points:
/// `order`, the knot vector, whether the form wraps, and samples per span.
fn spline(
	order: i64,
	knots: &[f64],
	points: usize,
	periodic: bool,
	step: usize,
) -> Option<Vec<Sample>> {
	let order = usize::try_from(order)
		.ok()
		.filter(|o| (1..=MAX_ORDER).contains(o))?;
	let p = order - 1;
	let m = knots.len();
	// Closed and periodic forms list up to `order − 1` more knots than the
	// open form: as many control points wrap around (Maya writes all of
	// them for periodic curves, one for closed ones).
	let count = match m.checked_sub(order) {
		Some(count) if count == points || (periodic && count > points && count - points <= p) => {
			count
		},
		_ => {
			tracing::debug!(knots = m, points, order, "fbx nurbs knot vector does not fit");
			return None;
		},
	};
	if points == 0 || knots.array_windows().any(|&[a, b]| b < a || !a.is_finite()) {
		return None;
	}
	let (lo, hi) = (knots[p], knots[count]);
	if hi <= lo {
		return None;
	}
	let spans = (p..count)
		.filter(|&k| knots[k + 1] > knots[k])
		.count()
		.max(1);
	let mut params = if spans > MAX_SAMPLES {
		let mut out = Vec::with_capacity(MAX_SAMPLES + 1);
		for s in 0..MAX_SAMPLES {
			let t = s as f64 / MAX_SAMPLES as f64;
			out.push(lo * (1.0 - t) + hi * t);
		}
		out
	} else {
		let step = step.clamp(1, (MAX_SAMPLES / spans).max(1));
		let mut out = Vec::with_capacity(spans * step + 1);
		for k in (p..count).filter(|&k| knots[k + 1] > knots[k]) {
			for s in 0..step {
				out.push(knots[k] + (knots[k + 1] - knots[k]) * s as f64 / step as f64);
			}
		}
		out
	};
	params.push(hi);
	Some(
		params
			.into_iter()
			.map(|t| {
				let mut span = p;
				while span + 1 < count && knots[span + 1] <= t {
					span += 1;
				}
				let mut n = [0.0; MAX_ORDER];
				let (mut left, mut right) = ([0.0; MAX_ORDER], [0.0; MAX_ORDER]);
				n[0] = 1.0;
				for j in 1..=p {
					left[j] = t - knots[span + 1 - j];
					right[j] = knots[span + j] - t;
					let mut saved = 0.0;
					for r in 0..j {
						let denom = right[r + 1] + left[j - r];
						let temp = if denom == 0.0 { 0.0 } else { n[r] / denom };
						n[r] = saved + right[r + 1] * temp;
						saved = left[j - r] * temp;
					}
					n[j] = saved;
				}
				let terms = (0..=p).map(|r| ((span - p + r) % points, n[r])).collect();
				Sample { terms, param: (t - lo) / (hi - lo) }
			})
			.collect(),
	)
}

/// Samples along one direction of a patch of `points` control points of
/// FBX `PatchType` `kind` (0 Bezier, 1 quadratic Bezier, 2 cardinal, 3
/// uniform B-spline, 4 linear), `steps` per segment.
fn patch_axis(kind: i64, points: usize, closed: bool, steps: usize) -> Option<Vec<Sample>> {
	let steps = steps.clamp(1, 64);
	let at = |i: isize| -> usize {
		let n = points as isize;
		if closed {
			i.rem_euclid(n) as usize
		} else {
			i.clamp(0, n - 1) as usize
		}
	};
	let (segments, stride) = match kind {
		0 => (
			if closed {
				points / 3
			} else {
				points.saturating_sub(1) / 3
			},
			3,
		),
		1 => (
			if closed {
				points / 2
			} else {
				points.saturating_sub(1) / 2
			},
			2,
		),
		2 | 4 => (
			if closed {
				points
			} else {
				points.saturating_sub(1)
			},
			1,
		),
		3 => (
			if closed {
				points
			} else {
				points.saturating_sub(3)
			},
			1,
		),
		_ => return None,
	};
	if segments == 0 || segments.checked_mul(steps).is_none_or(|n| n > MAX_SAMPLES) {
		return None;
	}
	let total = segments * steps;
	Some(
		(0..=total)
			.map(|k| {
				let segment = (k / steps).min(segments - 1);
				let t = (k - segment * steps) as f64 / steps as f64;
				let s = (segment * stride) as isize;
				let (u, v) = (1.0 - t, t);
				let terms: Vec<(usize, f64)> = match kind {
					0 => vec![
						(at(s), u * u * u),
						(at(s + 1), 3.0 * u * u * v),
						(at(s + 2), 3.0 * u * v * v),
						(at(s + 3), v * v * v),
					],
					1 => vec![(at(s), u * u), (at(s + 1), 2.0 * u * v), (at(s + 2), v * v)],
					2 => {
						let (t2, t3) = (t * t, t * t * t);
						vec![
							(at(s - 1), 0.5 * (-t3 + 2.0 * t2 - t)),
							(at(s), f64::midpoint(3.0 * t3 - 5.0 * t2, 2.0)),
							(at(s + 1), 0.5 * (-3.0 * t3 + 4.0 * t2 + t)),
							(at(s + 2), 0.5 * (t3 - t2)),
						]
					},
					3 => {
						let (t2, t3) = (t * t, t * t * t);
						vec![
							(at(s), u * u * u / 6.0),
							(at(s + 1), (3.0 * t3 - 6.0 * t2 + 4.0) / 6.0),
							(at(s + 2), (-3.0 * t3 + 3.0 * t2 + 3.0 * t + 1.0) / 6.0),
							(at(s + 3), t3 / 6.0),
						]
					},
					_ => vec![(at(s), u), (at(s + 1), v)],
				};
				Sample { terms, param: k as f64 / total as f64 }
			})
			.collect(),
	)
}

/// The pair of integers child `name` holds.
fn pair(node: Node, names: &[&[u8]]) -> Option<(i64, i64)> {
	let child = node.child_any(names)?;
	Some((child.int(0)?, child.int(1).or_else(|| child.int(0))?))
}

/// Whether an FBX `Form` string wraps.
const fn wraps(form: Option<&[u8]>) -> bool {
	matches!(form, Some(b"Periodic" | b"Closed"))
}

/// Tessellates `NurbsCurve` geometry `node` into a line strip.
pub fn curve(node: Node, piece: &mut Piece) {
	let order = node.child(b"Order").and_then(|n| n.int(0)).unwrap_or(4);
	let knots = node.child_floats(b"KnotVector").unwrap_or_default();
	let values = node.child_floats(b"Points").unwrap_or_default();
	let periodic = wraps(node.child(b"Form").and_then(|n| n.string(0)));
	let count = if values.len().is_multiple_of(4) {
		values.len() / 4
	} else {
		values.len() / 3
	};
	let samples = control_points(&values, count)
		.and_then(|cps| spline(order, &knots, cps.len(), periodic, 8).map(|s| (cps, s)));
	let Some((cps, samples)) = samples else {
		piece.mesh.stats.skipped += 1;
		return;
	};
	let positions: Vec<Vec3> = samples
		.iter()
		.map(|s| blend(&cps, s.terms.iter().copied()))
		.collect();
	let mut lines = Vec::new();
	strip(piece, positions, &mut lines);
	finish_lines(piece, lines);
}

/// Appends `positions` as one line strip, its segments to `lines`.
fn strip(piece: &mut Piece, positions: Vec<Vec3>, lines: &mut Vec<u32>) {
	let first = piece.mesh.positions.len() as u32;
	let n = positions.len() as u32;
	if n < 2 {
		return;
	}
	let m = &mut piece.mesh;
	m.normals
		.extend(std::iter::repeat_n(Vec3::ZERO, positions.len()));
	m.positions.extend(positions);
	m.stats.lines += (n - 1) as usize;
	m.stats.faces += 1;
	for i in first..first + n - 1 {
		lines.extend([i, i + 1]);
	}
}

/// Makes `lines` the piece's one part.
fn finish_lines(piece: &mut Piece, lines: Vec<u32>) {
	let slot = slot_of(&mut piece.slots, (Some(0), None));
	let mut groups = Groups::default();
	groups
		.target_unmapped(Primitive::Lines, Some(slot))
		.extend(lines);
	piece.finish(groups);
}

/// The point the weighted control points `terms` blend to (rational).
fn blend(cps: &[DVec4], terms: impl Iterator<Item = (usize, f64)>) -> Vec3 {
	let mut sum = DVec3::ZERO;
	let mut weight = 0.0;
	for (i, b) in terms {
		if let Some(c) = cps.get(i) {
			sum += c.truncate() * (b * c.w);
			weight += b * c.w;
		}
	}
	if weight == 0.0 {
		Vec3::ZERO
	} else {
		(sum / weight).as_vec3()
	}
}

/// Tessellates `Line` geometry `node`: `PointsIndex` runs, each ending at
/// the `EndPointsIndex` positions, as line strips.
pub fn line(node: Node, piece: &mut Piece) {
	let values = node.child_floats(b"Points").unwrap_or_default();
	let stride = if !values.len().is_multiple_of(3) && values.len().is_multiple_of(4) {
		4
	} else {
		3
	};
	let points: Vec<Vec3> = values
		.chunks_exact(stride)
		.map(|c| DVec3::new(c[0], c[1], c[2]).as_vec3())
		.collect();
	let index = node
		.child(b"PointsIndex")
		.and_then(Node::ints)
		.unwrap_or_default();
	let ends = node
		.child(b"EndPointsIndex")
		.and_then(Node::ints)
		.unwrap_or_default();
	let mut start = 0usize;
	let ends = ends
		.iter()
		.filter_map(|&e| usize::try_from(e).ok())
		.chain([index.len().saturating_sub(1)]);
	let mut lines = Vec::new();
	for end in ends {
		if end < start || end >= index.len() {
			continue;
		}
		let run: Vec<Vec3> = index[start..=end]
			.iter()
			.filter_map(|&i| usize::try_from(i).ok().and_then(|i| points.get(i)).copied())
			.collect();
		start = end + 1;
		strip(piece, run, &mut lines);
	}
	finish_lines(piece, lines);
}

/// A surface: its control points, points per row and the samples along
/// both directions.
type Surface = (Vec<DVec4>, usize, Vec<Sample>, Vec<Sample>);

/// Reads the NURBS surface of `node`.
fn read_surface(node: Node) -> Option<Surface> {
	let (ou, ov) = pair(node, &[b"NurbsSurfaceOrder", b"NurbOrder"])?;
	let (nu, nv) = pair(node, &[b"Dimensions"])?;
	let (nu, nv) = (usize::try_from(nu).ok()?, usize::try_from(nv).ok()?);
	let (su, sv) = pair(node, &[b"Step"]).unwrap_or((4, 4));
	let form = node.child(b"Form");
	let (fu, fv) = (form.and_then(|f| f.string(0)), form.and_then(|f| f.string(1)));
	let cps = control_points(&node.child_floats(b"Points")?, nu.checked_mul(nv)?)?;
	let ku = node.child_floats(b"KnotVectorU")?;
	let kv = node.child_floats(b"KnotVectorV")?;
	let step = |s: i64| usize::try_from(s).unwrap_or(4).max(1);
	let u = spline(ou, &ku, nu, wraps(fu), step(su))?;
	let v = spline(ov, &kv, nv, wraps(fv), step(sv))?;
	Some((cps, nu, u, v))
}

/// Reads the patch of `node`.
fn read_patch(node: Node) -> Option<Surface> {
	let types = node.child(b"PatchType")?;
	let kind = |i: usize| {
		types.int(i).or_else(|| {
			Some(match types.string(i)? {
				b"Bezier" | b"eBezier" => 0,
				b"BezierQuadric" | b"eBezierQuadric" => 1,
				b"Cardinal" | b"eCardinal" => 2,
				b"BSpline" | b"eBSpline" => 3,
				b"Linear" | b"eLinear" => 4,
				_ => return None,
			})
		})
	};
	let (tu, tv) = (kind(0)?, kind(1).or_else(|| kind(0))?);
	let (nu, nv) = pair(node, &[b"Dimensions"])?;
	let (nu, nv) = (usize::try_from(nu).ok()?, usize::try_from(nv).ok()?);
	let (su, sv) = pair(node, &[b"Steps", b"Step"]).unwrap_or((4, 4));
	let (cu, cv) = pair(node, &[b"Closed"]).unwrap_or((0, 0));
	let cps = control_points(&node.child_floats(b"Points")?, nu.checked_mul(nv)?)?;
	let step = |s: i64| usize::try_from(s).unwrap_or(4);
	let u = patch_axis(tu, nu, cu != 0, step(su))?;
	let v = patch_axis(tv, nv, cv != 0, step(sv))?;
	Some((cps, nu, u, v))
}

/// Tessellates `NurbsSurface` geometry (or an FBX 6 `Nurb` model) `node`.
pub fn surface(node: Node, piece: &mut Piece) {
	let Some((cps, nu, u, v)) = read_surface(node) else {
		piece.mesh.stats.skipped += 1;
		return;
	};
	let flip = node
		.child(b"FlipNormals")
		.and_then(|n| n.int(0))
		.is_some_and(|f| f != 0);
	grid(piece, &cps, nu, &u, &v, flip);
}

/// Tessellates `Patch` geometry (or an FBX 6 `Patch` model) `node`.
pub fn patch(node: Node, piece: &mut Piece) {
	let Some((cps, nu, u, v)) = read_patch(node) else {
		piece.mesh.stats.skipped += 1;
		return;
	};
	grid(piece, &cps, nu, &u, &v, false);
}

/// Evaluates the surface over the samples (`u` along rows of `nu` control
/// points) and triangulates the grid, normals along `∂u × ∂v` (reversed
/// when `flip`).
fn grid(piece: &mut Piece, cps: &[DVec4], nu: usize, u: &[Sample], v: &[Sample], flip: bool) {
	const MAX_GRID_VERTICES: usize = 262_144;
	let (a, b) = (u.len(), v.len());
	if a < 2 || b < 2 || a.checked_mul(b).is_none_or(|n| n > MAX_GRID_VERTICES) {
		piece.mesh.stats.skipped += 1;
		return;
	}
	let mut positions = Vec::with_capacity(a * b);
	let mut uvs = Vec::with_capacity(a * b);
	for sv in v {
		for su in u {
			let terms = sv
				.terms
				.iter()
				.flat_map(|&(j, wv)| su.terms.iter().map(move |&(i, wu)| (j * nu + i, wu * wv)));
			positions.push(blend(cps, terms));
			uvs.push(Vec2::new(su.param as f32, sv.param as f32));
		}
	}
	let mut indices = Vec::with_capacity((a - 1) * (b - 1) * 6);
	for j in 0..b - 1 {
		for i in 0..a - 1 {
			let at = |i: usize, j: usize| (j * a + i) as u32;
			let (p00, p10, p11, p01) = (at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1));
			if flip {
				indices.extend([p00, p11, p10, p00, p01, p11]);
			} else {
				indices.extend([p00, p10, p11, p00, p11, p01]);
			}
		}
	}
	let mut acc = vec![Vec3::ZERO; positions.len()];
	accumulate_normals(&positions, std::iter::once(indices.as_slice()), &mut acc, Some);
	let m = &mut piece.mesh;
	m.stats.faces += (a - 1) * (b - 1);
	m.stats.triangles += indices.len() / 3;
	m.positions = positions;
	m.normals = acc.into_iter().map(unit).collect();
	m.uvs = Some(uvs);
	let slot = slot_of(&mut piece.slots, (Some(0), None));
	let mut groups = Groups::default();
	groups
		.target(Primitive::Triangles, Some(slot))
		.extend(indices);
	piece.finish(groups);
}
