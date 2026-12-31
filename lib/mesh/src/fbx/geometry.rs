//! `Geometry: "Mesh"` (and the FBX 6 `Model` nodes holding the same data
//! inline): control points (`Vertices`), polygons (`PolygonVertexIndex`,
//! the last corner of each stored bitwise-not), `Edges`, and the layer
//! elements mapping normals, tangents, texture coordinates, colors,
//! materials, smoothing, holes and (FBX 6) textures onto them with every
//! `MappingInformationType` and `ReferenceInformationType`.
//!
//! Corners are de-indexed per distinct (control point, normal, uv, uv1,
//! color, tangent); n-gons are triangulated (concave ones ear-clipped),
//! two-corner polygons become lines and one-corner polygons points. Without
//! normals they are computed from the smoothing groups (`ByPolygon` masks
//! smooth polygons sharing a bit, `ByEdge` flags split at hard edges), else
//! smooth at every control point. Blend shapes move the control points
//! first; normals the file stores for the undeformed mesh are then
//! recomputed, keeping their hard edges.

use stencil_color::Rgba8;
use stencil_hash::HashMap;
use stencil_math::{DVec3, Vec2, Vec3, Vec4};

use super::tree::Node;
use crate::{
	Mesh, Primitive,
	mesh::{Groups, unit},
	polygon::Triangulator,
};

/// A blend shape target at its weight: `vertices` (offsets, xyz per index)
/// added to the control points `indexes` names, times `weight` (1 = full).
pub struct Shape {
	/// Control points it moves.
	pub indexes:  Vec<i32>,
	/// Their offsets.
	pub vertices: Vec<f64>,
	/// How much of it applies.
	pub weight:   f64,
}

/// A decoded geometry in its own space, for the scene to place: its parts'
/// `material` index `slots`.
#[derive(Default)]
pub struct Piece {
	/// Vertices, primitives and counts; materials empty.
	pub mesh:   Mesh,
	/// The control point each vertex comes from (meshes only; skinning
	/// weighs control points).
	pub points: Vec<u32>,
	/// Per part material slot: (index into the model's materials, FBX 6
	/// texture index into the model's textures).
	pub slots:  Vec<(Option<u32>, Option<u32>)>,
}

impl Piece {
	/// Concatenates `groups` into the mesh's indices and parts.
	pub fn finish(&mut self, groups: Groups) {
		let (indices, parts) = groups.finish();
		self.mesh.indices = indices;
		self.mesh.parts = parts;
		self.mesh.stats.vertices = self.mesh.positions.len();
	}
}

/// How a layer element's values map onto the mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mapping {
	/// `ByPolygonVertex`: one per corner.
	Corner,
	/// `ByVertice`/`ByVertex`/`ByControlPoint`: one per control point.
	Vertex,
	/// `ByPolygon`: one per polygon.
	Polygon,
	/// `ByEdge`: one per edge.
	Edge,
	/// `AllSame`: one for everything.
	Same,
}

/// Where a value is looked up: a corner of a polygon.
#[derive(Clone, Copy)]
struct At {
	/// Index in `PolygonVertexIndex`.
	corner:  usize,
	/// Polygon index.
	polygon: usize,
	/// Control point.
	cp:      usize,
	/// Edge index (`usize::MAX` when not computed).
	edge:    usize,
}

/// A layer element: values, their mapping, and the index array when
/// referenced `IndexToDirect`.
struct Element<'a> {
	/// The mapping.
	mapping: Mapping,
	/// The direct values, `stride` per element.
	values:  Vec<f64>,
	/// Indices into them per mapped item, when indexed.
	index:   Option<Vec<i32>>,
	/// Numbers per element.
	stride:  usize,
	/// The element's `Name` (UV set name).
	name:    &'a [u8],
	/// Its layer index.
	layer:   i64,
}

impl<'a> Element<'a> {
	/// Reads element `node`'s `values` array (indexed by the first of
	/// `index` present when referenced by index; `direct` elements, whose
	/// values are indices themselves, ignore it).
	fn read(node: Node<'_, 'a>, values: &[u8], index: &[&[u8]], stride: usize) -> Option<Self> {
		let mapping = match node
			.child(b"MappingInformationType")
			.and_then(|n| n.string(0))?
		{
			b"ByPolygonVertex" => Mapping::Corner,
			b"ByVertice" | b"ByVertex" | b"ByControlPoint" => Mapping::Vertex,
			b"ByPolygon" => Mapping::Polygon,
			b"ByEdge" => Mapping::Edge,
			b"AllSame" => Mapping::Same,
			_ => return None,
		};
		let reference = node
			.child(b"ReferenceInformationType")
			.and_then(|n| n.string(0));
		let indexed = matches!(reference, Some(b"IndexToDirect" | b"Index"));
		let index = if indexed && !index.is_empty() {
			node.child_any(index).and_then(Node::ints)
		} else {
			None
		};
		Some(Self {
			mapping,
			values: node.child_floats(values)?,
			index,
			stride,
			name: node
				.child(b"Name")
				.and_then(|n| n.string(0))
				.unwrap_or_default(),
			layer: node.int(0).unwrap_or(0),
		})
	}

	/// The element at `at`.
	fn get(&self, at: At) -> Option<&[f64]> {
		let i = match self.mapping {
			Mapping::Corner => at.corner,
			Mapping::Vertex => at.cp,
			Mapping::Polygon => at.polygon,
			Mapping::Edge => at.edge,
			Mapping::Same => 0,
		};
		let i = match &self.index {
			Some(index) => usize::try_from(*index.get(i)?).ok()?,
			None => i,
		};
		let start = i.checked_mul(self.stride)?;
		self.values.get(start..start + self.stride)
	}

	/// The first value at `at` as an integer.
	fn int(&self, at: At) -> Option<i64> {
		self.get(at).map(|v| v[0] as i64)
	}
}

/// The first layer element `kind` of `node` (lowest layer index).
fn first_element<'a>(
	node: Node<'_, 'a>,
	kind: &[u8],
	values: &[u8],
	index: &[&[u8]],
	stride: usize,
) -> Option<Element<'a>> {
	node
		.children()
		.filter(|c| c.name() == kind)
		.filter_map(|c| Element::read(c, values, index, stride))
		.min_by_key(|e| e.layer)
}

/// The mapping of a legacy (FBX 5) element by how many items it has, given
/// the mesh's corner, control point and polygon `counts`: these files name
/// mappings loosely (`ByPolygon` UVs indexed per corner).
fn legacy_mapping(items: usize, counts: [usize; 3]) -> Mapping {
	match counts.iter().position(|&c| c == items) {
		Some(0) => Mapping::Corner,
		Some(1) => Mapping::Vertex,
		Some(_) => Mapping::Polygon,
		None => Mapping::Same,
	}
}

/// A legacy mesh's `Normals` (per corner or per control point).
fn legacy_normals<'a>(node: Node<'_, 'a>, counts: [usize; 3]) -> Option<Element<'a>> {
	let values = node.child_floats(b"Normals")?;
	let mapping = legacy_mapping(values.len() / 3, counts);
	Some(Element { mapping, values, index: None, stride: 3, name: b"", layer: 0 })
}

/// A legacy mesh's `GeometryUVInfo`: `TextureUV` indexed by
/// `TextureUVVerticeIndex`.
fn legacy_uvs<'a>(node: Node<'_, 'a>, counts: [usize; 3]) -> Option<Element<'a>> {
	let info = node.child(b"GeometryUVInfo")?;
	let values = info.child_floats(b"TextureUV")?;
	let index = info.child(b"TextureUVVerticeIndex").and_then(Node::ints);
	let items = index.as_ref().map_or(values.len() / 2, Vec::len);
	let mapping = legacy_mapping(items, counts);
	Some(Element { mapping, values, index, stride: 2, name: b"", layer: 0 })
}

/// A legacy mesh's `Materials` per `MaterialAssignation`.
fn legacy_materials<'a>(node: Node<'_, 'a>) -> Option<Element<'a>> {
	let values = node.child_floats(b"Materials")?;
	let assignation = node.child(b"MaterialAssignation").and_then(|n| n.string(0));
	let mapping = if assignation == Some(b"ByPolygon".as_slice()) {
		Mapping::Polygon
	} else {
		Mapping::Same
	};
	Some(Element { mapping, values, index: None, stride: 1, name: b"", layer: 0 })
}

/// The UV set names of a mesh in layer order (the names texture `UVSet`s
/// choose by).
pub fn uv_names<'a>(node: Node<'_, 'a>) -> Vec<&'a [u8]> {
	let mut sets: Vec<(i64, &[u8])> = node
		.children()
		.filter(|c| c.name() == b"LayerElementUV")
		.map(|c| {
			(
				c.int(0).unwrap_or(0),
				c.child(b"Name")
					.and_then(|n| n.string(0))
					.unwrap_or_default(),
			)
		})
		.collect();
	sets.sort_by_key(|s| s.0);
	sets.into_iter().map(|s| s.1).collect()
}

/// The polygons of a mesh.
struct Polygons {
	/// Control point of each corner.
	cp:    Vec<u32>,
	/// Polygon of each corner.
	poly:  Vec<u32>,
	/// Where each polygon's corners start (one more entry than polygons).
	start: Vec<usize>,
}

impl Polygons {
	/// The corner after `c` around its polygon.
	fn next(&self, c: usize) -> usize {
		let p = self.poly[c] as usize;
		if c + 1 < self.start[p + 1] {
			c + 1
		} else {
			self.start[p]
		}
	}

	/// Number of polygons.
	const fn len(&self) -> usize {
		self.start.len() - 1
	}
}

/// Decodes mesh geometry `node`: `shapes` deform it, `uv1` names the set
/// the second texture coordinates come from (else the second set).
pub fn mesh(node: Node, shapes: &[Shape], uv1: Option<&[u8]>, tri: &mut Triangulator) -> Piece {
	let mut piece = Piece::default();
	let Some(flat) = node.child_floats(b"Vertices") else {
		return piece;
	};
	let mut cps: Vec<DVec3> = flat
		.as_chunks::<3>()
		.0
		.iter()
		.map(|&[x, y, z]| DVec3::new(x, y, z))
		.collect();
	drop(flat);
	let mut deformed = false;
	for shape in shapes.iter().filter(|s| s.weight != 0.0) {
		for (k, &i) in shape.indexes.iter().enumerate() {
			let (Ok(i), Some(d)) = (usize::try_from(i), shape.vertices.get(k * 3..k * 3 + 3)) else {
				continue;
			};
			if let Some(p) = cps.get_mut(i) {
				*p += DVec3::new(d[0], d[1], d[2]) * shape.weight;
				deformed = true;
			}
		}
	}
	let Some(pvi) = node
		.child(b"PolygonVertexIndex")
		.and_then(Node::ints)
		.filter(|p| !p.is_empty())
	else {
		points(&mut piece, node, &cps);
		return piece;
	};
	let polygons = split(&pvi);
	drop(pvi);

	let counts = [polygons.cp.len(), cps.len(), polygons.len()];
	let normals =
		first_element(node, b"LayerElementNormal", b"Normals", &[b"NormalsIndex", b"NormalIndex"], 3)
			.or_else(|| legacy_normals(node, counts));
	let tangents = first_element(
		node,
		b"LayerElementTangent",
		b"Tangents",
		&[b"TangentsIndex", b"TangentIndex"],
		3,
	);
	let binormals = first_element(
		node,
		b"LayerElementBinormal",
		b"Binormals",
		&[b"BinormalsIndex", b"BinormalIndex"],
		3,
	);
	let colors = first_element(node, b"LayerElementColor", b"Colors", &[b"ColorIndex"], 4);
	let materials = first_element(node, b"LayerElementMaterial", b"Materials", &[], 1)
		.or_else(|| legacy_materials(node));
	let textures = first_element(node, b"LayerElementTexture", b"TextureId", &[], 1);
	let smoothing = first_element(node, b"LayerElementSmoothing", b"Smoothing", &[], 1);
	let holes = first_element(node, b"LayerElementHole", b"Hole", &[], 1);
	let mut uvs: Vec<Element> = node
		.children()
		.filter(|c| c.name() == b"LayerElementUV")
		.filter_map(|c| Element::read(c, b"UV", &[b"UVIndex"], 2))
		.collect();
	uvs.sort_by_key(|e| e.layer);
	if uvs.is_empty() {
		uvs.extend(legacy_uvs(node, counts));
	}
	let uv0 = uvs.first();
	let second = uv1
		.filter(|name| !name.is_empty())
		.and_then(|name| uvs.iter().skip(1).find(|e| e.name == name));
	let uv1 = second.or_else(|| uvs.get(1));

	let all = [&normals, &tangents, &binormals, &colors, &materials, &textures, &smoothing, &holes];
	let by_edge = all
		.iter()
		.any(|e| e.as_ref().is_some_and(|e| e.mapping == Mapping::Edge))
		|| uvs.iter().any(|e| e.mapping == Mapping::Edge);
	let edges = if by_edge {
		corner_edges(&polygons, node.child(b"Edges").and_then(Node::ints).as_deref())
	} else {
		Vec::new()
	};
	let at = |c: usize| At {
		corner:  c,
		polygon: polygons.poly[c] as usize,
		cp:      polygons.cp[c] as usize,
		edge:    edges.get(c).map_or(usize::MAX, |&e| e as usize),
	};

	// Polygons naming a missing or non-finite control point are dropped.
	let valid: Vec<bool> = (0..polygons.len())
		.map(|p| {
			polygons.cp[polygons.start[p]..polygons.start[p + 1]]
				.iter()
				.all(|&i| cps.get(i as usize).is_some_and(|p| p.is_finite()))
		})
		.collect();
	piece.mesh.stats.skipped += valid.iter().filter(|v| !**v).count();

	let authored = normals.as_ref().filter(|_| !deformed);
	let corner_normals: Vec<Vec3> = match authored {
		Some(el) => {
			let faces = face_normals(&cps, &polygons, &valid);
			(0..polygons.cp.len())
				.map(|c| {
					let a = at(c);
					let n = el
						.get(a)
						.map(|v| unit(Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32)));
					n.filter(|n| *n != Vec3::ZERO)
						.unwrap_or_else(|| faces[a.polygon].as_vec3().normalize_or_zero())
				})
				.collect()
		},
		None => computed_normals(&cps, &polygons, &valid, smoothing.as_ref(), normals.as_ref(), &at),
	};
	let with_tangents = authored.is_some() && tangents.is_some();

	let mut groups = Groups::default();
	let mut lookup: HashMap<Key, u32> = HashMap::default();
	let m = &mut piece.mesh;
	let points = &mut piece.points;
	let mut out_uvs = uv0.map(|_| Vec::new());
	let mut out_uvs1 = uv1.map(|_| Vec::new());
	let mut out_colors = colors.as_ref().map(|_| Vec::new());
	let mut out_tangents = with_tangents.then(Vec::new);
	let mut ids: Vec<u32> = Vec::new();
	let mut corners: Vec<Vec3> = Vec::new();
	let mut local: Vec<u32> = Vec::new();
	let mut slots: Vec<(Option<u32>, Option<u32>)> = Vec::new();
	for p in 0..polygons.len() {
		let range = polygons.start[p]..polygons.start[p + 1];
		if !valid[p] || range.is_empty() {
			continue;
		}
		let first = at(range.start);
		if holes
			.as_ref()
			.and_then(|h| h.int(first))
			.is_some_and(|h| h != 0)
		{
			continue;
		}
		let n = range.len();
		ids.clear();
		for c in range.clone() {
			let a = at(c);
			let normal = if n >= 3 {
				corner_normals[c]
			} else {
				Vec3::ZERO
			};
			let uv = uv0.map(|e| {
				e.get(a)
					.map_or_default(|v| Vec2::new(v[0] as f32, v[1] as f32))
			});
			let uv1v = uv1.map(|e| {
				e.get(a)
					.map_or_default(|v| Vec2::new(v[0] as f32, v[1] as f32))
			});
			let color = colors
				.as_ref()
				.map(|e| e.get(a).map_or(Rgba8([255; 4]), color8));
			let tangent = if with_tangents && n >= 3 {
				tangents.as_ref().and_then(|t| t.get(a)).map(|t| {
					let t = unit(Vec3::new(t[0] as f32, t[1] as f32, t[2] as f32));
					let b = binormals.as_ref().and_then(|b| b.get(a));
					let w = b.map_or(1.0, |b| {
						let nb = normal.cross(t);
						let d = nb.dot(Vec3::new(b[0] as f32, b[1] as f32, b[2] as f32));
						if d < 0.0 { -1.0 } else { 1.0 }
					});
					t.extend(w)
				})
			} else {
				None
			};
			let key = Key {
				cp:      polygons.cp[c],
				normal:  normal.to_array().map(f32::to_bits),
				uv:      uv.unwrap_or_default().to_array().map(f32::to_bits),
				uv1:     uv1v.unwrap_or_default().to_array().map(f32::to_bits),
				color:   color.map_or_default(|c| c.0),
				tangent: tangent.unwrap_or_default().to_array().map(f32::to_bits),
			};
			let next = m.positions.len() as u32;
			let id = *lookup.entry(key).or_insert_with(|| {
				points.push(polygons.cp[c]);
				m.positions.push(cps[a.cp].as_vec3());
				m.normals.push(normal);
				if let (Some(out), Some(uv)) = (out_uvs.as_mut(), uv) {
					out.push(uv);
				}
				if let (Some(out), Some(uv)) = (out_uvs1.as_mut(), uv1v) {
					out.push(uv);
				}
				if let (Some(out), Some(c)) = (out_colors.as_mut(), color) {
					out.push(c);
				}
				if let Some(out) = out_tangents.as_mut() {
					out.push(tangent.unwrap_or(Vec4::new(0.0, 0.0, 0.0, 1.0)));
				}
				next
			});
			ids.push(id);
		}
		let material = match &materials {
			Some(e) => e.int(first).and_then(|i| u32::try_from(i).ok()),
			None => Some(0),
		};
		let texture = textures
			.as_ref()
			.and_then(|e| e.int(first))
			.and_then(|i| u32::try_from(i).ok());
		let key = (material, texture);
		let slot = slot_of(&mut slots, key);
		let primitive = match n {
			1 => Primitive::Points,
			2 => Primitive::Lines,
			_ => Primitive::Triangles,
		};
		let target = if uv0.is_some() {
			groups.target(primitive, Some(slot))
		} else {
			groups.target_unmapped(primitive, Some(slot))
		};
		m.stats.faces += 1;
		match n {
			1 => {
				target.push(ids[0]);
				m.stats.points += 1;
			},
			2 => {
				target.extend_from_slice(&ids);
				m.stats.lines += 1;
			},
			3 => {
				target.extend_from_slice(&ids);
				m.stats.triangles += 1;
			},
			_ => {
				corners.clear();
				corners.extend(range.map(|c| cps[polygons.cp[c] as usize].as_vec3()));
				local.clear();
				m.stats.triangles += tri.run(&corners, &mut local);
				target.extend(local.iter().map(|&k| ids[k as usize]));
			},
		}
	}
	m.uvs = out_uvs;
	m.uvs1 = out_uvs1;
	m.colors = out_colors;
	m.tangents = out_tangents;
	piece.slots = slots;
	piece.finish(groups);
	piece
}

/// What makes a de-indexed vertex distinct.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
	/// Control point.
	cp:      u32,
	/// Normal bits.
	normal:  [u32; 3],
	/// First texture coordinates.
	uv:      [u32; 2],
	/// Second texture coordinates.
	uv1:     [u32; 2],
	/// Color.
	color:   [u8; 4],
	/// Tangent bits.
	tangent: [u32; 4],
}

/// A mesh without polygons: a point per control point, colored by a
/// per-vertex color element.
fn points(piece: &mut Piece, node: Node, cps: &[DVec3]) {
	let colors = first_element(node, b"LayerElementColor", b"Colors", &[b"ColorIndex"], 4)
		.filter(|e| matches!(e.mapping, Mapping::Vertex | Mapping::Same));
	piece.points = (0..cps.len() as u32).collect();
	let m = &mut piece.mesh;
	m.positions = cps.iter().map(|p| p.as_vec3()).collect();
	m.normals = vec![Vec3::splat(0.0); cps.len()];
	m.colors = colors.map(|e| {
		(0..cps.len())
			.map(|i| {
				e.get(At { corner: 0, polygon: 0, cp: i, edge: 0 })
					.map_or(Rgba8([255; 4]), color8)
			})
			.collect()
	});
	m.stats.points = cps.len();
	let mut groups = Groups::default();
	let slot = slot_of(&mut piece.slots, (Some(0), None));
	groups
		.target_unmapped(Primitive::Points, Some(slot))
		.extend(0..cps.len() as u32);
	piece.finish(groups);
}

/// The local slot for (material, texture) in `slots`, added on first use.
pub fn slot_of(
	slots: &mut Vec<(Option<u32>, Option<u32>)>,
	key: (Option<u32>, Option<u32>),
) -> usize {
	if let Some(i) = slots.iter().rposition(|&s| s == key) {
		return i;
	}
	slots.push(key);
	slots.len() - 1
}

/// Splits `PolygonVertexIndex` into polygons.
fn split(pvi: &[i32]) -> Polygons {
	let mut cp = Vec::with_capacity(pvi.len());
	let mut poly = Vec::with_capacity(pvi.len());
	let mut start = vec![0];
	for (k, &v) in pvi.iter().enumerate() {
		cp.push(if v < 0 { !v as u32 } else { v as u32 });
		poly.push((start.len() - 1) as u32);
		if v < 0 {
			start.push(k + 1);
		}
	}
	// A last polygon without its end marker ends with the array, as the SDK
	// reads it.
	if start.last().is_some_and(|&end| end < cp.len()) {
		start.push(cp.len());
	}
	Polygons { cp, poly, start }
}

/// The edge index of every corner (the edge to the next corner): edge `e`
/// of the `Edges` array starts at corner `edges[e]`; without the array (or
/// for edges it misses) edges number in order of first appearance, as the
/// SDK builds them.
fn corner_edges(polygons: &Polygons, edges: Option<&[i32]>) -> Vec<u32> {
	let key = |c: usize| {
		let (a, b) = (polygons.cp[c], polygons.cp[polygons.next(c)]);
		(a.min(b), a.max(b))
	};
	let mut map: HashMap<(u32, u32), u32> = HashMap::default();
	for (e, &c) in edges.unwrap_or_default().iter().enumerate() {
		if let Ok(c) = usize::try_from(c)
			&& c < polygons.cp.len()
		{
			map.entry(key(c)).or_insert(e as u32);
		}
	}
	let mut count = edges.map_or_default(|e| e.len() as u32);
	(0..polygons.cp.len())
		.map(|c| {
			*map.entry(key(c)).or_insert_with(|| {
				count += 1;
				count - 1
			})
		})
		.collect()
}

/// Area-weighted (Newell) normal of every polygon, zero for invalid ones.
fn face_normals(cps: &[DVec3], polygons: &Polygons, valid: &[bool]) -> Vec<DVec3> {
	(0..polygons.len())
		.map(|p| {
			if !valid[p] {
				return DVec3::ZERO;
			}
			let corners = &polygons.cp[polygons.start[p]..polygons.start[p + 1]];
			let Some(&origin) = corners.first() else {
				return DVec3::ZERO;
			};
			let o = cps[origin as usize];
			let mut n = DVec3::ZERO;
			for (k, &a) in corners.iter().enumerate() {
				let b = corners[(k + 1) % corners.len()];
				n += (cps[a as usize] - o).cross(cps[b as usize] - o);
			}
			n * 0.5
		})
		.collect()
}

/// A color element as straight sRGB (FBX stores what the DCC shows).
fn color8(v: &[f64]) -> Rgba8 {
	Rgba8([v[0], v[1], v[2], v[3]].map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8))
}

/// Per-corner normals computed from the polygons: by smoothing group
/// masks, hard-edge flags, the hard edges of `stale` normals (stored for
/// the mesh before its blend shapes), or smooth at every control point.
fn computed_normals(
	cps: &[DVec3],
	polygons: &Polygons,
	valid: &[bool],
	smoothing: Option<&Element>,
	stale: Option<&Element>,
	at: &dyn Fn(usize) -> At,
) -> Vec<Vec3> {
	let faces = face_normals(cps, polygons, valid);
	let corners = polygons.cp.len();
	if let Some(smoothing) = smoothing {
		match smoothing.mapping {
			Mapping::Polygon | Mapping::Same => {
				let masks: Vec<i64> = (0..polygons.len())
					.map(|p| {
						let a =
							At { corner: polygons.start[p], polygon: p, cp: 0, edge: usize::MAX };
						smoothing.int(a).unwrap_or(0)
					})
					.collect();
				return group_normals(cps.len(), polygons, &faces, &masks);
			},
			Mapping::Edge => {
				let classes = edge_classes(polygons, |c| smoothing.int(at(c)).is_none_or(|s| s != 0));
				return class_normals(&classes, corners, polygons, &faces);
			},
			Mapping::Corner | Mapping::Vertex => {},
		}
	}
	let Some(stale) = stale else {
		// Rejected faces still have corners, but cannot introduce control points.
		let count = polygons
			.cp
			.iter()
			.zip(&polygons.poly)
			.filter_map(|(&cp, &poly)| valid[poly as usize].then_some(cp))
			.max()
			.map_or(0, |cp| cp as usize + 1);
		return class_normals(&polygons.cp, count, polygons, &faces);
	};
	let mut ids: HashMap<(u32, [u32; 3]), u32> = HashMap::default();
	let classes: Vec<_> = (0..corners)
		.map(|c| {
			let n = stale
				.get(at(c))
				.map_or_default(|v| [v[0], v[1], v[2]].map(|f| (f as f32).to_bits()));
			let next = ids.len() as u32;
			*ids.entry((polygons.cp[c], n)).or_insert(next)
		})
		.collect();
	class_normals(&classes, ids.len(), polygons, &faces)
}

/// Normals summing the face normals of the corners sharing a class.
fn class_normals(classes: &[u32], count: usize, polygons: &Polygons, faces: &[DVec3]) -> Vec<Vec3> {
	let mut acc = vec![DVec3::ZERO; count];
	for (c, &k) in classes.iter().enumerate() {
		if let Some(sum) = acc.get_mut(k as usize) {
			*sum += faces[polygons.poly[c] as usize];
		}
	}
	classes
		.iter()
		.enumerate()
		.map(|(c, &k)| {
			let face = faces[polygons.poly[c] as usize];
			let sum = acc.get(k as usize).copied().unwrap_or(face);
			let n = sum.as_vec3().normalize_or_zero();
			if n == Vec3::ZERO {
				face.as_vec3().normalize_or_zero()
			} else {
				n
			}
		})
		.collect()
}

/// Classes joining the corners at each end of every smooth edge two
/// polygons share (union–find): hard edges split the normals.
fn edge_classes(polygons: &Polygons, smooth: impl Fn(usize) -> bool) -> Vec<u32> {
	let n = polygons.cp.len();
	let mut parent: Vec<u32> = (0..n as u32).collect();
	const fn find(parent: &mut [u32], mut x: u32) -> u32 {
		while parent[x as usize] != x {
			let up = parent[parent[x as usize] as usize];
			parent[x as usize] = up;
			x = up;
		}
		x
	}
	let mut first: HashMap<(u32, u32), usize> = HashMap::default();
	for c in 0..n {
		let d = polygons.next(c);
		let (a, b) = (polygons.cp[c], polygons.cp[d]);
		if a == b || !smooth(c) {
			continue;
		}
		match first.entry((a.min(b), a.max(b))) {
			std::collections::hash_map::Entry::Vacant(v) => {
				v.insert(c);
			},
			std::collections::hash_map::Entry::Occupied(o) => {
				let c0 = *o.get();
				let d0 = polygons.next(c0);
				let pairs = if polygons.cp[c0] == a {
					[(c0, c), (d0, d)]
				} else {
					[(c0, d), (d0, c)]
				};
				for (x, y) in pairs {
					let (rx, ry) = (find(&mut parent, x as u32), find(&mut parent, y as u32));
					parent[rx as usize] = ry;
				}
			},
		}
	}
	(0..n as u32).map(|c| find(&mut parent, c)).collect()
}

/// Normals by smoothing group masks (3ds Max): a corner sums the faces
/// around its control point whose mask shares a bit with its polygon's;
/// mask 0 shades flat.
fn group_normals(points: usize, polygons: &Polygons, faces: &[DVec3], masks: &[i64]) -> Vec<Vec3> {
	let mut start = vec![0usize; points + 1];
	for &cp in &polygons.cp {
		if let Some(s) = start.get_mut(cp as usize + 1) {
			*s += 1;
		}
	}
	for i in 0..points {
		start[i + 1] += start[i];
	}
	let mut fill = start.clone();
	let mut around = vec![0u32; start[points]];
	for (c, &cp) in polygons.cp.iter().enumerate() {
		if let Some(f) = fill.get_mut(cp as usize).filter(|_| (cp as usize) < points) {
			around[*f] = polygons.poly[c];
			*f += 1;
		}
	}
	(0..polygons.cp.len())
		.map(|c| {
			let p = polygons.poly[c] as usize;
			let mask = masks[p];
			let cp = polygons.cp[c] as usize;
			if mask == 0 || cp >= points {
				return faces[p].as_vec3().normalize_or_zero();
			}
			let sum: DVec3 = around[start[cp]..start[cp + 1]]
				.iter()
				.filter(|&&q| masks[q as usize] & mask != 0)
				.map(|&q| faces[q as usize])
				.sum();
			let n = sum.as_vec3().normalize_or_zero();
			if n == Vec3::ZERO {
				faces[p].as_vec3().normalize_or_zero()
			} else {
				n
			}
		})
		.collect()
}
