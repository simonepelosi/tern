//! VRML97 geometry nodes in local coordinates: indexed sets resolved per
//! corner (colors, normals, texture coordinates), primitives tessellated,
//! `ElevationGrid` and `Extrusion` built per the VRML97 algorithms, `Text`
//! from font outlines ([`super::text`]). The scene transforms and emits them,
//! cutting faces into triangles with [`Polys::triangulate`] and generating
//! missing normals with [`Polys::crease_normals`].
//!
//! Field values outside their spec ranges that leave no defined shape
//! (non-positive primitive sizes and grid spacings, negative dimensions or
//! extrusion scales) draw nothing and count a skip.
//!
//! Collision is the caller's concern: `Text` (§6.47.3), `IndexedLineSet`
//! and `PointSet` never collide, whatever they build into here.

use std::{f32::consts::TAU, ops::Range};

use stencil_color::Rgba8;
use stencil_math::{Mat3, Quat, Vec2, Vec3};

use super::{syntax::Fields, text};
use crate::{Files, polygon::Triangulator};

/// Segments around a curved primitive.
const SEGMENTS: usize = 32;
/// Rings from pole to pole of a sphere.
const RINGS: usize = 16;
/// Largest grid or extrusion built (points).
const MAX_POINTS: usize = 1 << 24;
/// Opaque white: corners without a color.
pub const WHITE: Rgba8 = Rgba8::new(255, 255, 255, 255);

/// Polygons over shared points, attributes resolved per corner.
#[derive(Debug, Default)]
pub struct Polys {
	/// Points, local coordinates.
	pub points:  Vec<Vec3>,
	/// Point index per corner, faces one after another.
	pub corners: Vec<u32>,
	/// Corners per face (each at least 3).
	pub sizes:   Vec<u32>,
	/// Color per corner, when the node has colors.
	pub colors:  Option<Vec<Rgba8>>,
	/// Texture coordinates per corner, when the shape is textured.
	pub uvs:     Option<Vec<Vec2>>,
	/// Given normals per corner (local); None: computed per `crease`.
	pub normals: Option<Vec<Vec3>>,
	/// `creaseAngle`: 0 flat, π or more fully smooth.
	pub crease:  f32,
	/// Faces wind counterclockwise seen from their front.
	pub ccw:     bool,
	/// The `convex` hint (§4.6.3.4); [`Polys::triangulate`] says what it
	/// changes.
	pub convex:  bool,
	/// Back faces are not drawn (`solid`, closed primitives).
	pub solid:   bool,
	/// The point each point is for smoothing (normals across an edge join
	/// when its ends are the same points here): an extrusion's closing
	/// cross-section point and spine ring are the opening ones. None: each
	/// point itself.
	pub weld:    Option<Vec<u32>>,
}

/// Polylines over shared points.
#[derive(Debug, Default)]
pub struct Strokes {
	/// Points, local coordinates.
	pub points:  Vec<Vec3>,
	/// Point index per corner, polylines one after another.
	pub corners: Vec<u32>,
	/// Corners per polyline (each at least 2).
	pub sizes:   Vec<u32>,
	/// Color per corner, when the node has colors.
	pub colors:  Option<Vec<Rgba8>>,
}

/// Points.
#[derive(Debug, Default)]
pub struct Dots {
	/// Points, local coordinates.
	pub points: Vec<Vec3>,
	/// Color per point, when the node has colors.
	pub colors: Option<Vec<Rgba8>>,
}

/// A geometry node, built.
#[derive(Debug)]
pub enum Geometry {
	/// Faces.
	Polys(Polys),
	/// Lines.
	Strokes(Strokes),
	/// Points.
	Dots(Dots),
}

impl Geometry {
	/// Whether a `Color` node colors it (which replaces the diffuse color).
	pub const fn colored(&self) -> bool {
		match self {
			Self::Polys(p) => p.colors.is_some(),
			Self::Strokes(s) => s.colors.is_some(),
			Self::Dots(d) => d.colors.is_some(),
		}
	}
}

/// What [`build`] made of a geometry node.
#[derive(Debug, Default)]
pub struct Built {
	/// The geometry; None: nothing to draw (yet, or at all).
	pub geometry:      Option<Geometry>,
	/// Faces, lines, glyphs or whole nodes skipped (malformed, or field
	/// values outside their spec ranges).
	pub skipped:       usize,
	/// A `Text` node drew nothing for want of fonts: [`Files`] has no
	/// [`crate::FontSource`], or no face maps any of its characters. The
	/// viewer says so (it is also counted in `skipped`).
	pub fonts_missing: bool,
}

impl Built {
	/// Geometry built with `skipped` parts left out.
	const fn some(geometry: Geometry, skipped: usize) -> Self {
		Self { geometry: Some(geometry), skipped, fonts_missing: false }
	}

	/// Nothing to draw; `skipped` counted.
	const fn none(skipped: usize) -> Self {
		Self { geometry: None, skipped, fonts_missing: false }
	}
}

/// Why a node built no faces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Nothing {
	/// It has none, legitimately (an `ElevationGrid` under 2 × 2 points).
	Empty,
	/// It is malformed or a field is outside its spec range: one skip.
	Invalid,
}

impl From<Result<Polys, Nothing>> for Built {
	fn from(made: Result<Polys, Nothing>) -> Self {
		match made {
			Ok(polys) => Self::some(Geometry::Polys(polys), 0),
			Err(Nothing::Empty) => Self::none(0),
			Err(Nothing::Invalid) => Self::none(1),
		}
	}
}

/// Builds geometry `node` (`textured`: compute texture coordinates; `files`
/// carries the fonts `Text` draws with). Partial: primitives,
/// `ElevationGrid`, `Extrusion` and `Text` wait for their `}`.
pub fn build<'a>(node: impl Fields<'a>, textured: bool, partial: bool, files: &Files) -> Built {
	let waiting = partial && !node.closed();
	match node.kind() {
		b"IndexedFaceSet" => {
			let (polys, skipped) = indexed_faces(node, textured, partial);
			Built::some(Geometry::Polys(polys), skipped)
		},
		b"IndexedLineSet" => {
			let (strokes, skipped) = indexed_lines(node, partial);
			Built::some(Geometry::Strokes(strokes), skipped)
		},
		b"PointSet" => Built::some(Geometry::Dots(point_set(node)), 0),
		_ if waiting => Built::none(0),
		b"Box" => cuboid(node, textured).into(),
		b"Sphere" => sphere(node, textured).into(),
		b"Cylinder" => cylinder(node, textured).into(),
		b"Cone" => cone(node, textured).into(),
		b"ElevationGrid" => elevation_grid(node, textured).into(),
		b"Extrusion" => extrusion(node, textured).into(),
		b"Text" => text::build(node, textured, files.fonts()),
		_ => Built::none(0),
	}
}

impl Polys {
	/// Appends the triangles of one face whose corners (in order) sit at
	/// `corners` to `out`, as positions in `corners` wound like the face;
	/// returns how many (0: nothing to draw).
	///
	/// In `convex` sets a quadrilateral splits along its shorter diagonal,
	/// the flatter split of a non-planar grid, extrusion side or face
	/// (§4.6.3.4 leaves non-planar faces undefined), unless that split folds
	/// (a concave quadrilateral: the diagonal outside it). Every other face,
	/// and every face of a set that is not `convex`, goes through the
	/// [`Triangulator`]: convex ones fan, concave ones are ear-clipped, so an
	/// extrusion cap with a concave cross-section fills only its inside.
	pub fn triangulate(
		&self,
		corners: &[Vec3],
		triangulator: &mut Triangulator,
		out: &mut Vec<u32>,
	) -> usize {
		if !self.convex || corners.len() != 4 {
			return triangulator.run(corners, out);
		}
		let p = |k: usize| corners[k];
		let normal = |a: usize, b: usize, c: usize| (p(b) - p(a)).cross(p(c) - p(a));
		let unfolded = |[a, b, c, d]: [usize; 4]| normal(a, b, c).dot(normal(a, c, d)) > 0.0;
		let along_13 = [1, 2, 3, 0];
		let shorter_13 = p(1).distance_squared(p(3)) < p(0).distance_squared(p(2));
		let use_13 = if shorter_13 {
			unfolded(along_13) || !unfolded([0, 1, 2, 3])
		} else {
			unfolded(along_13) && !unfolded([0, 1, 2, 3])
		};
		if use_13 {
			out.extend([0, 1, 3, 1, 2, 3]);
		} else {
			out.extend([0, 1, 2, 0, 2, 3]);
		}
		2
	}

	/// Normals per corner for faces without given ones (§4.6.3.5), in the
	/// points' own coordinates: faces sharing an edge (its ends the same
	/// points after `weld`) whose normals form an angle less than `crease`
	/// (any, from π) smooth together, transitively around each point; each
	/// corner averages (area-weighted) the faces it smooths with. Faces
	/// meeting only at a point stay apart.
	///
	/// Every pair of faces on an edge is compared, so faces around a
	/// non-manifold edge join whichever of them lie within the angle. Past
	/// [`MAX_EDGE_FAN`] faces on one edge, the later ones are compared with
	/// the first [`MAX_EDGE_FAN`] only, which keeps hostile input linear in
	/// the corners (after a sort of the edges).
	pub fn crease_normals(&self) -> Vec<Vec3> {
		let (points, corners, weld) = (&self.points, &self.corners, self.weld.as_deref());
		let canon = |k: usize| weld.map_or(corners[k], |w| w[corners[k] as usize]);
		let mut area = Vec::with_capacity(self.sizes.len());
		let mut face_of = Vec::with_capacity(corners.len());
		// (edge key, corner, the next corner around its face).
		let mut edges: Vec<(u64, u32, u32)> = Vec::with_capacity(corners.len());
		let mut start = 0;
		for (f, &size) in self.sizes.iter().enumerate() {
			let end = start + size as usize;
			let c = &corners[start..end];
			let a = points[c[0] as usize];
			let n = c[1..]
				.array_windows()
				.map(|&[i, j]| (points[i as usize] - a).cross(points[j as usize] - a))
				.sum::<Vec3>();
			area.push(n);
			face_of.extend(std::iter::repeat_n(f as u32, c.len()));
			for k in start..end {
				let next = if k + 1 == end { start } else { k + 1 };
				let (p, q) = (canon(k), canon(next));
				if p != q {
					let key = (u64::from(p.min(q)) << 32) | u64::from(p.max(q));
					edges.push((key, k as u32, next as u32));
				}
			}
			start = end;
		}
		edges.sort_unstable();
		let dir: Vec<Vec3> = area.iter().map(|n| n.normalize_or_zero()).collect();
		let all = self.crease >= std::f32::consts::PI;
		let crease = self.crease;
		let mut parent: Vec<u32> = (0..corners.len() as u32).collect();
		let mut join = |a: u32, b: u32| {
			let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
			if ra != rb {
				parent[ra.max(rb) as usize] = ra.min(rb);
			}
		};
		for group in edges.chunk_by(|a, b| a.0 == b.0) {
			for (i, y) in group.iter().enumerate().skip(1) {
				for x in &group[..i.min(MAX_EDGE_FAN)] {
					let (fx, fy) = (face_of[x.1 as usize] as usize, face_of[y.1 as usize] as usize);
					if fx == fy || !(all || dir[fx].dot(dir[fy]).clamp(-1.0, 1.0).acos() < crease) {
						continue;
					}
					if canon(x.1 as usize) == canon(y.1 as usize) {
						join(x.1, y.1);
						join(x.2, y.2);
					} else {
						join(x.1, y.2);
						join(x.2, y.1);
					}
				}
			}
		}
		let mut sum = vec![Vec3::ZERO; corners.len()];
		for k in 0..corners.len() {
			let r = root(&mut parent, k as u32);
			sum[r as usize] += area[face_of[k] as usize];
		}
		(0..corners.len())
			.map(|k| sum[root(&mut parent, k as u32) as usize].normalize_or_zero())
			.collect()
	}
}

/// Faces on one edge each compared with this many before it for crease
/// smoothing ([`Polys::crease_normals`]): every pair up to this many faces.
pub const MAX_EDGE_FAN: usize = 64;

/// The representative of `x`'s set (halving the path on the way).
const fn root(parent: &mut [u32], mut x: u32) -> u32 {
	while parent[x as usize] != x {
		let up = parent[parent[x as usize] as usize];
		parent[x as usize] = up;
		x = up;
	}
	x
}

/// Corners and indices a curved primitive emits at most.
const PRIMITIVE_BUDGET: (usize, usize) = (8 * (RINGS + 2) * SEGMENTS, 12 * (RINGS + 2) * SEGMENTS);

/// At most how many vertices and indices geometry `node` emits, from its
/// field sizes, before anything is built: the scene checks its budgets
/// with it.
pub fn estimate<'a>(node: impl Fields<'a>) -> (usize, usize) {
	let dimension =
		|name: &[u8], default: i64| usize::try_from(node.int(name, default)).unwrap_or(0);
	let count = |name: &[u8], per: usize, default: usize| {
		if node.has(name) {
			node.nums(name).0.len() / per
		} else {
			default
		}
	};
	match node.kind() {
		b"IndexedFaceSet" => {
			// A face of k corners has k − 2 triangles.
			let (mut corners, mut triangles, mut run) = (0usize, 0usize, 0usize);
			for &v in node.nums(b"coordIndex").0 {
				if v < 0.0 {
					triangles += run.saturating_sub(2);
					run = 0;
				} else {
					corners += 1;
					run += 1;
				}
			}
			triangles += run.saturating_sub(2);
			(corners, triangles.saturating_mul(3))
		},
		b"IndexedLineSet" => {
			let n = node.nums(b"coordIndex").0.len();
			(n, n.saturating_mul(2))
		},
		b"PointSet" => {
			let n = node
				.child(b"coord")
				.map_or_default(|c| c.nums(b"point").0.len() / 3);
			(n, n)
		},
		b"ElevationGrid" => {
			let quads = dimension(b"xDimension", 0)
				.saturating_sub(1)
				.saturating_mul(dimension(b"zDimension", 0).saturating_sub(1));
			(quads.saturating_mul(4), quads.saturating_mul(6))
		},
		b"Extrusion" => {
			let (nc, ns) = (count(b"crossSection", 2, 5), count(b"spine", 3, 2));
			let sides = nc.saturating_sub(1).saturating_mul(ns.saturating_sub(1));
			let caps = nc.saturating_mul(2);
			(
				sides.saturating_mul(4).saturating_add(caps),
				sides
					.saturating_mul(6)
					.saturating_add(caps.saturating_mul(3)),
			)
		},
		b"Box" | b"Sphere" | b"Cylinder" | b"Cone" => PRIMITIVE_BUDGET,
		b"Text" => text::estimate(node),
		_ => (0, 0),
	}
}

/// `nums` as 3-vectors (a trailing partial tuple dropped).
fn vec3s(nums: &[f64]) -> Vec<Vec3> {
	nums
		.as_chunks::<3>()
		.0
		.iter()
		.map(|c| Vec3::new(c[0] as f32, c[1] as f32, c[2] as f32))
		.collect()
}

/// `nums` as 2-vectors.
fn vec2s(nums: &[f64]) -> Vec<Vec2> {
	nums
		.as_chunks::<2>()
		.0
		.iter()
		.map(|c| Vec2::new(c[0] as f32, c[1] as f32))
		.collect()
}

/// An sRGB 0..=1 color as bytes.
fn rgba(c: &[f64; 3]) -> Rgba8 {
	let channel = |v: f64| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
	Rgba8::new(channel(c[0]), channel(c[1]), channel(c[2]), 255)
}

/// The colors of a `Color` node.
fn colors_of<'a>(node: Option<impl Fields<'a>>) -> Option<Vec<Rgba8>> {
	let node = node.filter(|n| n.is(b"Color"))?;
	Some(
		node
			.nums(b"color")
			.0
			.as_chunks::<3>()
			.0
			.iter()
			.map(rgba)
			.collect(),
	)
}

/// The points of a `Coordinate` node.
fn points_of<'a>(node: Option<impl Fields<'a>>) -> Vec<Vec3> {
	node
		.filter(|n| n.is(b"Coordinate"))
		.map_or_default(|n| vec3s(n.nums(b"point").0))
}

/// A rotation from a VRML axis-angle (a zero axis: none).
pub fn rotation([x, y, z, angle]: [f32; 4]) -> Quat {
	let axis = Vec3::new(x, y, z);
	if axis.length_squared() > 0.0 {
		Quat::from_axis_angle(axis.normalize(), angle)
	} else {
		Quat::IDENTITY
	}
}

/// `v` as an index below `len`.
fn slot(v: f64, len: usize) -> Option<usize> {
	(v >= 0.0 && v.fract() == 0.0 && v < len as f64).then_some(v as usize)
}

/// The faces (or polylines) of `index`: each −1 ends one, so `-1 -1` holds
/// an empty one, which takes its ordinal for per-face attributes (§6.23,
/// §6.24: "−1 indicates that the current face has ended and the next one
/// begins"); a trailing −1 begins none. The last run without a separator
/// only when `take_open`.
fn runs(index: &[f64], take_open: bool) -> Vec<Range<usize>> {
	let mut runs = Vec::new();
	let mut start = 0;
	for (pos, &v) in index.iter().enumerate() {
		if v < 0.0 {
			runs.push(start..pos);
			start = pos + 1;
		}
	}
	if take_open && start < index.len() {
		runs.push(start..index.len());
	}
	runs
}

/// Which entry of an attribute a corner takes: per vertex, `attr_index` runs
/// parallel to the coordinate index (or the point index itself); per face,
/// `attr_index` has one entry per face (or the face ordinal).
fn pick(
	per_vertex: bool,
	attr_index: &[f64],
	pos: usize,
	face: usize,
	point: usize,
) -> Option<usize> {
	let i = match (per_vertex, attr_index.is_empty()) {
		(true, true) => return Some(point),
		(true, false) => *attr_index.get(pos)?,
		(false, true) => return Some(face),
		(false, false) => *attr_index.get(face)?,
	};
	slot(i, usize::MAX)
}

/// The VRML97 default texture mapping of an indexed face set over `points`
/// (every point of its `Coordinate` node, §6.23): the largest bounding-box
/// extent runs along s, the second along t, both scaled by the largest.
fn default_mapping(points: impl Iterator<Item = Vec3>) -> Mapping {
	let (min, max) = points
		.filter(|p| p.is_finite())
		.fold((Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)), |(lo, hi), p| (lo.min(p), hi.max(p)));
	let size = (max - min).max(Vec3::ZERO);
	let mut axes = [0, 1, 2];
	axes.sort_by(|&a, &b| size[b].total_cmp(&size[a]));
	let scale = if size[axes[0]] > 0.0 {
		1.0 / size[axes[0]]
	} else {
		0.0
	};
	Mapping { min, s: axes[0], t: axes[1], scale }
}

/// A default texture mapping ([`default_mapping`]).
struct Mapping {
	/// The bounding box's smallest corner.
	min:   Vec3,
	/// The axis along s.
	s:     usize,
	/// The axis along t.
	t:     usize,
	/// 1 / the largest extent (0 when flat).
	scale: f32,
}

impl Mapping {
	/// The texture coordinate of `p`.
	fn at(&self, p: Vec3) -> Vec2 {
		let (min, s, t) = (self.min, self.s, self.t);
		Vec2::new((p[s] - min[s]) * self.scale, (p[t] - min[t]) * self.scale)
	}
}

/// `IndexedFaceSet`.
fn indexed_faces<'a>(node: impl Fields<'a>, textured: bool, partial: bool) -> (Polys, usize) {
	let points = points_of(node.child(b"coord"));
	let (index, closed) = node.nums(b"coordIndex");
	let colors = colors_of(node.child(b"color"));
	let color_per_vertex = node.flag(b"colorPerVertex", true);
	let color_index = node.nums(b"colorIndex").0;
	let normals = node
		.child(b"normal")
		.filter(|n| n.is(b"Normal"))
		.map(|n| vec3s(n.nums(b"vector").0));
	let normal_per_vertex = node.flag(b"normalPerVertex", true);
	let normal_index = node.nums(b"normalIndex").0;
	let tex = node
		.child(b"texCoord")
		.filter(|n| n.is(b"TextureCoordinate"))
		.map(|n| vec2s(n.nums(b"point").0));
	let tex_index = node.nums(b"texCoordIndex").0;
	let mut polys = Polys {
		colors: colors.is_some().then(Vec::new),
		normals: normals.is_some().then(Vec::new),
		uvs: textured.then(Vec::new),
		crease: node.float(b"creaseAngle", 0.0),
		ccw: node.flag(b"ccw", true),
		convex: node.flag(b"convex", true),
		solid: node.flag(b"solid", true),
		..Polys::default()
	};
	// Faces naming at least three existing points, with their ordinals;
	// empty faces take an ordinal without counting as skipped.
	let all = runs(index, closed || !partial);
	let count = all.iter().filter(|run| !run.is_empty()).count();
	let faces: Vec<(usize, Range<usize>)> = all
		.into_iter()
		.enumerate()
		.filter(|(_, run)| {
			let ids = &index[run.clone()];
			ids.len() >= 3 && ids.iter().all(|&v| slot(v, points.len()).is_some())
		})
		.collect();
	let skipped = count - faces.len();
	// "The local coordinate system bounding box of the shape" (§6.23): the
	// shape is its Coordinate node's points, so ones no face uses still
	// count (and a shared Coordinate maps the same for each set using it).
	let mapping = (textured && tex.is_none()).then(|| default_mapping(points.iter().copied()));
	for (face, run) in faces {
		for pos in run.clone() {
			let point = index[pos] as usize;
			polys.corners.push(point as u32);
			if let (Some(out), Some(colors)) = (&mut polys.colors, &colors) {
				let at = pick(color_per_vertex, color_index, pos, face, point);
				out.push(at.and_then(|i| colors.get(i)).copied().unwrap_or(WHITE));
			}
			if let (Some(out), Some(normals)) = (&mut polys.normals, &normals) {
				let at = pick(normal_per_vertex, normal_index, pos, face, point);
				out.push(
					at.and_then(|i| normals.get(i))
						.copied()
						.unwrap_or(Vec3::ZERO),
				);
			}
			if let Some(out) = &mut polys.uvs {
				let uv = match &tex {
					Some(tex) => pick(true, tex_index, pos, face, point)
						.and_then(|i| tex.get(i))
						.map_or_default(|v| *v),
					None => mapping.as_ref().map_or_default(|m| m.at(points[point])),
				};
				out.push(uv);
			}
		}
		polys.sizes.push(run.len() as u32);
	}
	polys.points = points;
	(polys, skipped)
}

/// `IndexedLineSet`.
fn indexed_lines<'a>(node: impl Fields<'a>, partial: bool) -> (Strokes, usize) {
	let points = points_of(node.child(b"coord"));
	let (index, closed) = node.nums(b"coordIndex");
	let colors = colors_of(node.child(b"color"));
	let per_vertex = node.flag(b"colorPerVertex", true);
	let color_index = node.nums(b"colorIndex").0;
	let mut strokes = Strokes { colors: colors.is_some().then(Vec::new), ..Strokes::default() };
	let mut skipped = 0;
	for (line, run) in runs(index, closed || !partial).into_iter().enumerate() {
		let ids = &index[run.clone()];
		if ids.len() < 2 || ids.iter().any(|&v| slot(v, points.len()).is_none()) {
			skipped += usize::from(!ids.is_empty());
			continue;
		}
		for pos in run.clone() {
			let point = index[pos] as usize;
			strokes.corners.push(point as u32);
			if let (Some(out), Some(colors)) = (&mut strokes.colors, &colors) {
				let at = pick(per_vertex, color_index, pos, line, point);
				out.push(at.and_then(|i| colors.get(i)).copied().unwrap_or(WHITE));
			}
		}
		strokes.sizes.push(run.len() as u32);
	}
	strokes.points = points;
	(strokes, skipped)
}

/// `PointSet`.
fn point_set<'a>(node: impl Fields<'a>) -> Dots {
	let points = points_of(node.child(b"coord"));
	let colors = colors_of(node.child(b"color")).map(|c| {
		(0..points.len())
			.map(|i| c.get(i).copied().unwrap_or(WHITE))
			.collect()
	});
	Dots { points, colors }
}

/// A primitive being tessellated: points carry their normal and texture
/// coordinate, which every corner on them takes.
struct Solid {
	/// The faces.
	polys:   Polys,
	/// Normal per point.
	normals: Vec<Vec3>,
	/// Texture coordinate per point.
	uvs:     Vec<Vec2>,
}

impl Solid {
	/// An empty primitive.
	fn new(textured: bool) -> Self {
		let polys = Polys {
			normals: Some(Vec::new()),
			uvs: textured.then(Vec::new),
			ccw: true,
			convex: true,
			solid: true,
			..Polys::default()
		};
		Self { polys, normals: Vec::new(), uvs: Vec::new() }
	}

	/// Adds a point.
	fn point(&mut self, p: Vec3, normal: Vec3, uv: Vec2) -> u32 {
		self.polys.points.push(p);
		self.normals.push(normal);
		self.uvs.push(uv);
		self.polys.points.len() as u32 - 1
	}

	/// Adds a face over points `ids`.
	fn face(&mut self, ids: &[u32]) {
		for &id in ids {
			self.polys.corners.push(id);
			if let Some(normals) = &mut self.polys.normals {
				normals.push(self.normals[id as usize]);
			}
			if let Some(uvs) = &mut self.polys.uvs {
				uvs.push(self.uvs[id as usize]);
			}
		}
		self.polys.sizes.push(ids.len() as u32);
	}

	/// A surface of revolution around Y through `rings` (radius, y, t,
	/// profile normal (outward, up)), bottom to top. The seam is at −Z and s
	/// runs counterclockwise seen from above (VRML97 texture mapping).
	fn lathe(&mut self, rings: &[(f32, f32, f32, Vec2)]) {
		let base = self.polys.points.len() as u32;
		for &(r, y, t, n) in rings {
			for i in 0..=SEGMENTS {
				let (sin, cos) = (TAU * i as f32 / SEGMENTS as f32).sin_cos();
				let normal = Vec3::new(-n.x * sin, n.y, -n.x * cos).normalize_or_zero();
				self.point(
					Vec3::new(-r * sin, y, -r * cos),
					normal,
					Vec2::new(i as f32 / SEGMENTS as f32, t),
				);
			}
		}
		let width = SEGMENTS as u32 + 1;
		for k in 0..rings.len().saturating_sub(1) {
			for i in 0..SEGMENTS as u32 {
				let a = base + k as u32 * width + i;
				let d = a + width;
				let (b, c) = (a + 1, d + 1);
				if rings[k].0 == 0.0 {
					self.face(&[a, c, d]);
				} else if rings[k + 1].0 == 0.0 {
					self.face(&[a, b, c]);
				} else {
					self.face(&[a, b, c, d]);
				}
			}
		}
	}

	/// A cap of radius `r` at height `y`, facing up or down; textured as seen
	/// from outside with −Z (top) or +Z (bottom) up, +X right.
	///
	/// That is §6.14's "the top texture appears right side up when the top
	/// of the cylinder is tilted toward the +Z-axis": tilting the top toward
	/// +Z (a quarter turn about +X) faces the cap to the default viewer and
	/// turns its −Z edge up, +X staying right. Tilting toward −Z instead
	/// shows the bottom cap with its +Z edge up (§6.14 bottom, §6.11 Cone
	/// bottom). Figures 6.3 and 6.4 do not show cap textures.
	fn disc(&mut self, r: f32, y: f32, up: bool) {
		let normal = if up { Vec3::Y } else { Vec3::NEG_Y };
		let mut ids: Vec<u32> = (0..SEGMENTS)
			.map(|i| {
				let (sin, cos) = (TAU * i as f32 / SEGMENTS as f32).sin_cos();
				let (x, z) = (-r * sin, -r * cos);
				let t = if up {
					0.5 - z / (2.0 * r)
				} else {
					0.5 + z / (2.0 * r)
				};
				self.point(Vec3::new(x, y, z), normal, Vec2::new(0.5 + x / (2.0 * r), t))
			})
			.collect();
		if !up {
			ids.reverse();
		}
		self.face(&ids);
	}
}

/// Whether every one of `values` is in (0, ∞), the range of primitive sizes.
fn positive(values: &[f32]) -> Result<(), Nothing> {
	values
		.iter()
		.all(|&v| v > 0.0 && v.is_finite())
		.ok_or(Nothing::Invalid)
}

/// `Box`; its size components in (0, ∞) (§6.7).
fn cuboid<'a>(node: impl Fields<'a>, textured: bool) -> Result<Polys, Nothing> {
	let size = node.floats(b"size", [2.0; 3]);
	positive(&size)?;
	let half = Vec3::from(size) * 0.5;
	let mut solid = Solid::new(textured);
	// (outward normal, texture right, texture up), each seen from outside.
	let sides = [
		(Vec3::Z, Vec3::X, Vec3::Y),
		(Vec3::NEG_Z, Vec3::NEG_X, Vec3::Y),
		(Vec3::NEG_X, Vec3::Z, Vec3::Y),
		(Vec3::X, Vec3::NEG_Z, Vec3::Y),
		(Vec3::Y, Vec3::X, Vec3::NEG_Z),
		(Vec3::NEG_Y, Vec3::X, Vec3::Z),
	];
	for (n, u, v) in sides {
		let ids = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)].map(|(su, sv)| {
			solid.point(
				(n + u * su + v * sv) * half,
				n,
				Vec2::new(f32::midpoint(su, 1.0), f32::midpoint(sv, 1.0)),
			)
		});
		solid.face(&ids);
	}
	Ok(solid.polys)
}

/// `Sphere`; its radius in (0, ∞) (§6.43).
fn sphere<'a>(node: impl Fields<'a>, textured: bool) -> Result<Polys, Nothing> {
	let radius = node.float(b"radius", 1.0);
	positive(&[radius])?;
	let mut solid = Solid::new(textured);
	let rings: Vec<(f32, f32, f32, Vec2)> = (0..=RINGS)
		.map(|k| {
			let phi = -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * k as f32 / RINGS as f32;
			let (sin, cos) = phi.sin_cos();
			let cos = if k == 0 || k == RINGS { 0.0 } else { cos };
			(radius * cos, radius * sin, k as f32 / RINGS as f32, Vec2::new(cos, sin))
		})
		.collect();
	solid.lathe(&rings);
	Ok(solid.polys)
}

/// `Cylinder`; its radius and height in (0, ∞) (§6.14).
fn cylinder<'a>(node: impl Fields<'a>, textured: bool) -> Result<Polys, Nothing> {
	let r = node.float(b"radius", 1.0);
	let height = node.float(b"height", 2.0);
	positive(&[r, height])?;
	let h = height * 0.5;
	let mut solid = Solid::new(textured);
	if node.flag(b"side", true) {
		solid.lathe(&[(r, -h, 0.0, Vec2::X), (r, h, 1.0, Vec2::X)]);
	}
	if node.flag(b"top", true) {
		solid.disc(r, h, true);
	}
	if node.flag(b"bottom", true) {
		solid.disc(r, -h, false);
	}
	Ok(solid.polys)
}

/// `Cone`; its bottomRadius and height in (0, ∞) (§6.11).
fn cone<'a>(node: impl Fields<'a>, textured: bool) -> Result<Polys, Nothing> {
	let r = node.float(b"bottomRadius", 1.0);
	let height = node.float(b"height", 2.0);
	positive(&[r, height])?;
	let h = height * 0.5;
	let mut solid = Solid::new(textured);
	if node.flag(b"side", true) {
		let n = Vec2::new(height, r);
		solid.lathe(&[(r, -h, 0.0, n), (0.0, h, 1.0, n)]);
	}
	if node.flag(b"bottom", true) {
		solid.disc(r, -h, false);
	}
	Ok(solid.polys)
}

/// `ElevationGrid`: heights over an x/z grid. Fewer than 2 points along an
/// axis is a grid without quadrilaterals (§6.17), not an error; negative
/// dimensions, spacings outside (0, ∞) and too few heights are.
fn elevation_grid<'a>(node: impl Fields<'a>, textured: bool) -> Result<Polys, Nothing> {
	let dimension = |name: &[u8]| usize::try_from(node.int(name, 0)).map_err(|_| Nothing::Invalid);
	let (xd, zd) = (dimension(b"xDimension")?, dimension(b"zDimension")?);
	let (xs, zs) = (node.float(b"xSpacing", 1.0), node.float(b"zSpacing", 1.0));
	positive(&[xs, zs])?;
	if xd < 2 || zd < 2 {
		return Err(Nothing::Empty);
	}
	let heights = node.nums(b"height").0;
	if xd.checked_mul(zd).is_none_or(|n| n > MAX_POINTS) || heights.len() < xd * zd {
		return Err(Nothing::Invalid);
	}
	let colors = colors_of(node.child(b"color"));
	let color_per_vertex = node.flag(b"colorPerVertex", true);
	let normals = node
		.child(b"normal")
		.filter(|n| n.is(b"Normal"))
		.map(|n| vec3s(n.nums(b"vector").0));
	let normal_per_vertex = node.flag(b"normalPerVertex", true);
	let tex = node
		.child(b"texCoord")
		.filter(|n| n.is(b"TextureCoordinate"))
		.map(|n| vec2s(n.nums(b"point").0));
	let mut polys = Polys {
		points: (0..zd)
			.flat_map(|z| (0..xd).map(move |x| (x, z)))
			.map(|(x, z)| Vec3::new(x as f32 * xs, heights[x + z * xd] as f32, z as f32 * zs))
			.collect(),
		colors: colors.is_some().then(Vec::new),
		normals: normals.is_some().then(Vec::new),
		uvs: textured.then(Vec::new),
		crease: node.float(b"creaseAngle", 0.0),
		ccw: node.flag(b"ccw", true),
		convex: true,
		solid: node.flag(b"solid", true),
		..Polys::default()
	};
	for z in 0..zd - 1 {
		for x in 0..xd - 1 {
			let quad = x + z * (xd - 1);
			let a = x + z * xd;
			for point in [a, a + xd, a + xd + 1, a + 1] {
				polys.corners.push(point as u32);
				if let (Some(out), Some(colors)) = (&mut polys.colors, &colors) {
					let at = if color_per_vertex { point } else { quad };
					out.push(colors.get(at).copied().unwrap_or(WHITE));
				}
				if let (Some(out), Some(normals)) = (&mut polys.normals, &normals) {
					let at = if normal_per_vertex { point } else { quad };
					out.push(normals.get(at).copied().unwrap_or(Vec3::ZERO));
				}
				if let Some(out) = &mut polys.uvs {
					let (px, pz) = (point % xd, point / xd);
					let uv = match &tex {
						Some(tex) => tex.get(point).map_or_default(|v| *v),
						None => Vec2::new(px as f32 / (xd - 1) as f32, pz as f32 / (zd - 1) as f32),
					};
					out.push(uv);
				}
			}
			polys.sizes.push(4);
		}
	}
	Ok(polys)
}

/// Fractions of the cumulative length along `points` (by index when it has
/// no length).
fn arc_fractions<T: Copy>(
	points: &[T],
	distance: impl Fn(T, T) -> f32,
) -> Result<Vec<f32>, Nothing> {
	let mut acc = vec![0.0f32];
	for &[a, b] in points.array_windows() {
		let last = acc[acc.len() - 1];
		acc.push(last + distance(a, b));
	}
	let total = acc[acc.len() - 1];
	if !total.is_finite() {
		return Err(Nothing::Invalid);
	}
	let n = (points.len().max(2) - 1) as f32;
	for (i, d) in acc.iter_mut().enumerate() {
		*d = if total > 0.0 {
			*d / total
		} else {
			i as f32 / n
		};
	}
	Ok(acc)
}

/// Whether spine points `a` and `b` are the same point.
fn coincident(a: Vec3, b: Vec3) -> bool {
	a.distance(b) <= 1e-6 * (1.0 + a.length().max(b.length()))
}

/// The spine-aligned cross-section planes (SCPs) of an extrusion, §6.18.2
/// and §6.18.3: columns X, Y (along the spine), Z (the spine's bend
/// normal). `closed`: the spine's ends coincide.
///
/// - Coincident neighbouring points share one SCP, computed over the distinct
///   points.
/// - A spine that is entirely collinear (tested over all its points) turns the
///   Y = 0 plane from +Y to the spine's direction, from its first point to its
///   last (its first segment's when those coincide).
/// - Otherwise a point whose Z-axis is undefined (its neighbours collinear with
///   it, or an open end) takes the previous point's Z; the points before the
///   first defined Z take that one. Each Z is flipped when it points against
///   the previous one.
fn spine_frames(spine: &[Vec3], closed: bool) -> Result<Vec<Mat3>, Nothing> {
	let n = spine.len();
	let mut points: Vec<Vec3> = Vec::with_capacity(n);
	let mut at = Vec::with_capacity(n);
	for &p in spine {
		if points.last().is_none_or(|&q| !coincident(p, q)) {
			points.push(p);
		}
		at.push(points.len() - 1);
	}
	let m = points.len();
	let origin = points[0];
	let reach = points
		.iter()
		.map(|p| p.distance(origin))
		.fold(0.0f32, f32::max);
	// Even points with finite lengths can be too far apart to normalize.
	if !reach.is_finite() {
		return Err(Nothing::Invalid);
	}
	let first_dir = points.get(1).map_or(Vec3::Y, |&p| (p - origin).normalize());
	let collinear = m < 3
		|| points
			.iter()
			.all(|&p| (p - origin).cross(first_dir).length() <= 1e-6 * reach);
	if collinear {
		let span = spine[n - 1] - spine[0];
		let dir = if span.length() > 1e-6 * reach {
			span.try_normalize().ok_or(Nothing::Invalid)?
		} else {
			first_dir
		};
		return Ok(vec![Mat3::from_quat(Quat::from_rotation_arc(Vec3::Y, dir)); n]);
	}
	let end = |i: usize| i == 0 || i == m - 1;
	let y_axis = |i: usize| {
		let d = if closed && end(i) {
			points[1] - points[m - 2]
		} else if i == 0 {
			points[1] - points[0]
		} else if i == m - 1 {
			points[m - 1] - points[m - 2]
		} else {
			points[i + 1] - points[i - 1]
		};
		// A spine folding straight back: along the next segment.
		d.try_normalize()
			.or_else(|| {
				points
					.get(i + 1)
					.and_then(|&q| (q - points[i]).try_normalize())
			})
			.unwrap_or(Vec3::Y)
	};
	let z_axis = |i: usize| {
		let (a, b) = if closed && end(i) {
			(points[1] - points[0], points[m - 2] - points[0])
		} else if end(i) {
			return None;
		} else {
			(points[i + 1] - points[i], points[i - 1] - points[i])
		};
		let z = a.try_normalize()?.cross(b.try_normalize()?);
		(z.length() > 1e-6).then(|| z.normalize())
	};
	let first_z = (0..m).find_map(z_axis).unwrap_or(Vec3::Z);
	let mut previous: Option<Vec3> = None;
	let mut frames: Vec<Mat3> = (0..m)
		.map(|i| {
			let mut z = z_axis(i).or(previous).unwrap_or(first_z);
			if previous.is_some_and(|p| z.dot(p) < 0.0) {
				z = -z;
			}
			previous = Some(z);
			let y = y_axis(i);
			let x = y.cross(z).normalize_or(y.any_orthonormal_vector());
			Mat3::from_cols(x, y, x.cross(y))
		})
		.collect();
	if closed {
		// "The SCP for the first and last points is the same."
		frames[m - 1] = frames[0];
	}
	Ok(at.into_iter().map(|k| frames[k]).collect())
}

/// `Extrusion`: the cross-section swept along the spine, scaled and
/// oriented per spine point, with caps (also on a closed spine, VRML97
/// §6.18.5). A closed cross-section's last point and a closed spine's last
/// ring weld to the first ones for smoothing, keeping their own texture
/// coordinates.
///
/// `convex` (§4.6.3.4) is read: TRUE splits each side quadrilateral along
/// its shorter (unfolded) diagonal, FALSE triangulates every face as
/// possibly concave (a twisting or scaling sweep can fold a side). The caps
/// are the cross-section itself, often concave even when `convex` is left
/// TRUE; as faces of more than four corners they are ear-clipped when
/// concave either way ([`Polys::triangulate`]). A scale of 0 (outside the
/// spec's (0, ∞)) still has a defined shape, the cross-section shrunk to
/// the spine point, and is drawn: files use it for pointed ends; negative
/// scales are invalid.
fn extrusion<'a>(node: impl Fields<'a>, textured: bool) -> Result<Polys, Nothing> {
	let cross = if node.has(b"crossSection") {
		vec2s(node.nums(b"crossSection").0)
	} else {
		[[1.0, 1.0], [1.0, -1.0], [-1.0, -1.0], [-1.0, 1.0], [1.0, 1.0]]
			.map(Vec2::from)
			.to_vec()
	};
	let spine = if node.has(b"spine") {
		vec3s(node.nums(b"spine").0)
	} else {
		vec![Vec3::ZERO, Vec3::Y]
	};
	let (nc, ns) = (cross.len(), spine.len());
	if nc < 2 || ns < 2 || nc.checked_mul(ns).is_none_or(|n| n > MAX_POINTS) {
		return Err(Nothing::Invalid);
	}
	// Check after narrowing to f32. The coincidence tests need finite
	// squared lengths too, or distinct points can compare as ∞ ≤ ∞.
	if spine.iter().any(|p| !p.length_squared().is_finite())
		|| cross.iter().any(|p| !p.length_squared().is_finite())
	{
		return Err(Nothing::Invalid);
	}
	let scales = vec2s(node.nums(b"scale").0);
	if scales[..scales.len().min(ns)]
		.iter()
		.any(|k| !(k.cmpge(Vec2::ZERO).all() && k.is_finite()))
	{
		return Err(Nothing::Invalid);
	}
	let orientations: Vec<Quat> = node
		.nums(b"orientation")
		.0
		.as_chunks::<4>()
		.0
		.iter()
		.map(|c| rotation(c.map(|v| v as f32)))
		.collect();
	let scale = |i: usize| {
		scales
			.get(i)
			.or_else(|| scales.last())
			.copied()
			.unwrap_or(Vec2::ONE)
	};
	let orient = |i: usize| {
		orientations
			.get(i)
			.or_else(|| orientations.last())
			.copied()
			.unwrap_or(Quat::IDENTITY)
	};
	let closed_spine = coincident(spine[0], spine[ns - 1]);
	let closed_cross = cross[0].distance(cross[nc - 1]) <= 1e-6 * (1.0 + cross[0].length());
	let u = arc_fractions(&cross, Vec2::distance)?;
	let v = arc_fractions(&spine, Vec3::distance)?;
	let frames = spine_frames(&spine, closed_spine)?;
	let mut polys = Polys {
		points: Vec::with_capacity(nc * ns),
		uvs: textured.then(Vec::new),
		crease: node.float(b"creaseAngle", 0.0),
		ccw: node.flag(b"ccw", true),
		convex: node.flag(b"convex", true),
		solid: node.flag(b"solid", true),
		..Polys::default()
	};
	for (i, &s) in spine.iter().enumerate() {
		let (k, o, frame) = (scale(i), orient(i), frames[i]);
		for c in &cross {
			polys
				.points
				.push(s + frame * (o * Vec3::new(c.x * k.x, 0.0, c.y * k.y)));
		}
	}
	if closed_cross || closed_spine {
		let points = &polys.points;
		let same =
			|a: usize, b: usize| points[a].distance(points[b]) <= 1e-5 * (1.0 + points[a].length());
		let mut weld: Vec<u32> = (0..points.len() as u32).collect();
		if closed_cross {
			for i in 0..ns {
				let (first, last) = (i * nc, i * nc + nc - 1);
				if same(first, last) {
					weld[last] = first as u32;
				}
			}
		}
		if closed_spine {
			let last = (ns - 1) * nc;
			for j in 0..nc {
				if same(j, last + j) {
					weld[last + j] = weld[j];
				}
			}
		}
		polys.weld = Some(weld);
	}
	let face = |polys: &mut Polys, corners: &[(usize, Vec2)]| {
		for &(p, uv) in corners {
			polys.corners.push(p as u32);
			if let Some(uvs) = &mut polys.uvs {
				uvs.push(uv);
			}
		}
		polys.sizes.push(corners.len() as u32);
	};
	for i in 0..ns - 1 {
		for j in 0..nc - 1 {
			let id = |i: usize, j: usize| (i * nc + j, Vec2::new(u[j], v[i]));
			face(&mut polys, &[id(i, j), id(i, j + 1), id(i + 1, j + 1), id(i + 1, j)]);
		}
	}
	let ring = if closed_cross { nc - 1 } else { nc };
	if ring >= 3 {
		let (min, max) = cross[..ring]
			.iter()
			.fold((Vec2::splat(f32::MAX), Vec2::splat(f32::MIN)), |(lo, hi), &c| {
				(lo.min(c), hi.max(c))
			});
		let size = (max - min).max_element();
		let cap_uv = |c: Vec2| {
			if size > 0.0 {
				(c - min) / size
			} else {
				Vec2::ZERO
			}
		};
		if node.flag(b"beginCap", true) {
			let corners: Vec<_> = (0..ring).rev().map(|j| (j, cap_uv(cross[j]))).collect();
			face(&mut polys, &corners);
		}
		if node.flag(b"endCap", true) {
			let corners: Vec<_> = (0..ring)
				.map(|j| ((ns - 1) * nc + j, cap_uv(cross[j])))
				.collect();
			face(&mut polys, &corners);
		}
	}
	Ok(polys)
}

#[cfg(test)]
mod tests {
	use super::{super::syntax, *};
	use crate::Input;

	#[test]
	fn large_bend_keeps_the_normal_of_the_spine_plane() {
		let spine = [Vec3::ZERO, Vec3::Y * 1e12, Vec3::new(0.0, 1e12, 1e12)];
		let Ok(frames) = spine_frames(&spine, false) else {
			panic!("finite spine")
		};
		for frame in frames {
			assert!(frame.z_axis.abs_diff_eq(Vec3::X, 1e-5));
		}
	}

	/// Builds (textured) the geometry node written in `text`.
	fn built(text: &str) -> Built {
		let files = Files::default();
		let parsed = syntax::parse(text.as_bytes(), Input::Complete, &files);
		build(&*parsed.roots[0], true, false, &files)
	}

	fn polys(text: &str) -> Polys {
		match built(text).geometry {
			Some(Geometry::Polys(p)) => p,
			other => panic!("{text}: {other:?}"),
		}
	}

	#[test]
	fn default_mapping_spans_every_coordinate() {
		// Point 3 is in no face but widens the box along x (s), and t
		// scales by that width too.
		let p = polys(
			"IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 1 1 0, 10 0 0] } coordIndex [0 \
			 1 2] }",
		);
		assert_eq!(p.uvs.unwrap(), [Vec2::ZERO, Vec2::new(0.1, 0.0), Vec2::new(0.1, 0.1)]);
	}

	#[test]
	fn empty_faces_take_their_ordinal() {
		let text = "IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 1 1 0, 0 1 0] } \
		            coordIndex [0 1 2 -1 -1 0 2 3 -1] colorPerVertex FALSE color Color { color [1 0 \
		            0, 0 1 0, 0 0 1] } }";
		let b = built(text);
		assert_eq!(b.skipped, 0, "an empty face is no loss");
		let Some(Geometry::Polys(p)) = b.geometry else {
			panic!()
		};
		let [red, blue] =
			[[255, 0, 0, 255], [0, 0, 255, 255]].map(|c| Rgba8::new(c[0], c[1], c[2], c[3]));
		assert_eq!(p.colors.unwrap(), [red, red, red, blue, blue, blue]);
		// Polylines count the same way.
		let files = Files::default();
		let parsed = syntax::parse(
			b"IndexedLineSet { coord Coordinate { point [0 0 0, 1 0 0] } coordIndex [-1 0 1] \
			  colorPerVertex FALSE color Color { color [1 0 0, 0 0 1] } }",
			Input::Complete,
			&files,
		);
		let b = build(&*parsed.roots[0], false, false, &files);
		let Some(Geometry::Strokes(s)) = b.geometry else {
			panic!()
		};
		assert_eq!((s.colors.unwrap(), b.skipped), (vec![blue, blue], 0));
	}

	#[test]
	fn sizes_outside_their_ranges_draw_nothing() {
		for text in [
			"Box { size 1 0 1 }",
			"Box { size -1 1 1 }",
			"Sphere { radius 0 }",
			"Cylinder { radius -1 }",
			"Cylinder { height 0 }",
			"Cone { bottomRadius 0 }",
			"Cone { height -2 }",
			"ElevationGrid { xDimension 2 zDimension 2 xSpacing 0 height [0 0 0 0] }",
			"ElevationGrid { xDimension -1 zDimension 2 }",
			"Extrusion { scale [1 1, -1 1] }",
		] {
			let b = built(text);
			assert!(b.geometry.is_none() && b.skipped == 1, "{text}: {b:?}");
		}
		// A zero extrusion scale is a pointed end: drawn, the last ring at
		// the spine point.
		let p = polys("Extrusion { scale [1 1, 0 0] }");
		assert!(p.points[5..].iter().all(|&q| q == Vec3::Y));
	}

	#[test]
	fn thin_elevation_grids_are_empty_not_skipped() {
		for text in
			["ElevationGrid { xDimension 1 zDimension 3 height [0 0 0] }", "ElevationGrid { }"]
		{
			let b = built(text);
			assert!(b.geometry.is_none() && b.skipped == 0, "{text}: {b:?}");
		}
	}

	#[test]
	fn extrusion_caps_fill_concave_cross_sections() {
		// An L of area 3, `convex` left TRUE: six side quads, then the caps,
		// each cut into four triangles over the L only.
		let l = "crossSection [0 0, 2 0, 2 1, 1 1, 1 2, 0 2, 0 0]";
		let p = polys(&format!("Extrusion {{ {l} }}"));
		assert!(p.convex);
		assert_eq!(p.sizes[6..], [6, 6]);
		let (mut tri, mut out) = (Triangulator::default(), Vec::new());
		let mut start = 6 * 4;
		for &size in &p.sizes[6..] {
			let run = start..start + size as usize;
			let corners: Vec<Vec3> = p.corners[run.clone()]
				.iter()
				.map(|&k| p.points[k as usize])
				.collect();
			out.clear();
			assert_eq!(p.triangulate(&corners, &mut tri, &mut out), 4);
			let area: f32 = out
				.as_chunks::<3>()
				.0
				.iter()
				.map(|t| {
					let [a, b, c] = t.map(|k| corners[k as usize]);
					(b - a).cross(c - a).length() * 0.5
				})
				.sum();
			assert!((area - 3.0).abs() < 1e-5, "{area}");
			start = run.end;
		}
		assert!(!polys(&format!("Extrusion {{ convex FALSE {l} }}")).convex);
	}

	#[test]
	fn extrusion_spine_frames_follow_6_18_3() {
		let ring = |p: &Polys, i: usize| p.points[i * 5..i * 5 + 5].to_vec();
		// A bend after a doubled point: the last cross-section stands across
		// the last segment (+x); the doubled points share their plane.
		let bent = polys("Extrusion { spine [0 0 0, 0 1 0, 0 1 0, 1 1 0] }");
		assert!(ring(&bent, 3).iter().all(|q| (q.x - 1.0).abs() < 1e-6), "{:?}", ring(&bent, 3));
		assert_eq!(ring(&bent, 1), ring(&bent, 2));
		// An entirely collinear spine turns +y toward its first-to-last
		// direction (up here, though it starts downwards): the cross-section
		// stays as written.
		let straight = polys("Extrusion { spine [0 0 0, 0 -1 0, 0 2 0] }");
		assert_eq!(ring(&straight, 0)[0], Vec3::new(1.0, 0.0, 1.0));
	}

	#[test]
	fn crease_smoothing_joins_faces_across_busy_edges() {
		// Six fins on the edge (0,0,0)–(0,0,1) at 0°, 60°, 120°, 180°, 240°
		// and 10° around it: only the first and last lie within the crease
		// angle of each other.
		let mut points = vec![Vec3::ZERO, Vec3::Z];
		let mut corners = Vec::new();
		for (i, degrees) in [0.0f32, 60.0, 120.0, 180.0, 240.0, 10.0]
			.into_iter()
			.enumerate()
		{
			let (sin, cos) = degrees.to_radians().sin_cos();
			points.push(Vec3::new(cos, sin, 0.5));
			corners.extend([0, 1, 2 + i as u32]);
		}
		let p = Polys { points, corners, sizes: vec![3; 6], crease: 0.5, ..Polys::default() };
		let n = p.crease_normals();
		let (sin, cos) = 5f32.to_radians().sin_cos();
		let between = Vec3::new(-sin, cos, 0.0);
		assert!(n[0].distance(between) < 1e-5 && n[15].distance(between) < 1e-5, "{n:?}");
		let (sin, cos) = 60f32.to_radians().sin_cos();
		assert!(n[3].distance(Vec3::new(-sin, cos, 0.0)) < 1e-5, "the others stay flat");
		// Exactly at the crease angle is not "less than" it (§4.6.3.5).
		let square = |crease| {
			let points =
				vec![Vec3::ZERO, Vec3::X, Vec3::new(1.0, 1.0, 0.0), Vec3::Y, Vec3::new(1.0, 0.0, 1.0)];
			let p = Polys {
				points,
				corners: vec![0, 1, 2, 3, 1, 0, 4],
				sizes: vec![4, 3],
				crease,
				..Polys::default()
			};
			p.crease_normals()[0]
		};
		assert_eq!(square(std::f32::consts::FRAC_PI_2), Vec3::Z);
		assert_ne!(square(1.6), Vec3::Z);
	}

	#[test]
	fn convex_quads_split_along_their_shorter_diagonal() {
		let convex = Polys { convex: true, ..Polys::default() };
		let (mut out, mut tri) = (Vec::new(), Triangulator::default());
		let kite = [
			Vec3::ZERO,
			Vec3::new(2.0, -0.5, 0.0),
			Vec3::new(4.0, 0.0, 0.0),
			Vec3::new(2.0, 0.5, 0.0),
		];
		assert_eq!(convex.triangulate(&kite, &mut tri, &mut out), 2);
		assert_eq!(out, [0, 1, 3, 1, 2, 3]);
		out.clear();
		let wide = [
			Vec3::ZERO,
			Vec3::new(1.0, -2.0, 0.0),
			Vec3::new(2.0, 0.0, 0.0),
			Vec3::new(1.0, 2.0, 0.0),
		];
		convex.triangulate(&wide, &mut tri, &mut out);
		assert_eq!(out, [0, 1, 2, 0, 2, 3]);
		// A dart whose shorter diagonal runs outside it: the other one.
		out.clear();
		let dart = [
			Vec3::ZERO,
			Vec3::new(10.0, 1.0, 0.0),
			Vec3::new(0.0, 2.0, 0.0),
			Vec3::new(1.0, 1.0, 0.0),
		];
		convex.triangulate(&dart, &mut tri, &mut out);
		assert_eq!(out, [0, 1, 3, 1, 2, 3]);
	}
}
