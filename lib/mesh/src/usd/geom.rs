//! The composed stage drawn: a traversal like `UsdImaging`'s (defined,
//! active, visible prims; `class` and `over`-only prims, Materials and
//! `PointInstancer` prototypes not drawn directly; `guide` purpose skipped,
//! `proxy` skipped beside a `render` sibling) baking transforms, materials
//! (direct and collection bindings, `GeomSubset`s) and primvars into the
//! [`Mesh`].

use std::{borrow::Cow, rc::Rc};

use stencil_color::Rgba8;
use stencil_hash::{HashMap, HashSet};
use stencil_math::{DMat3, DMat4, DQuat, DVec3, Vec2, Vec3};

use super::{
	compose::{Index, MAX_DEPTH, Stage, Target},
	layer::{Name, Value},
	shade::{Shaded, Shader, srgb, srgb3},
	shapes::{self, Basis, Patch, Soup},
};
use crate::{
	Material, Mesh, Primitive, Stats, Viewpoint,
	mesh::{Groups, Part},
	polygon::Triangulator,
};

mod standin;

/// Most vertices a stage expands to (instancing multiplies the input).
const MAX_VERTICES: usize = 1 << 25;

/// Nested prototype draws keep an entire instancer and its geometry on
/// the stack, even when all the targets are shallow prims.
const MAX_PROTOTYPE_DEPTH: usize = 16;

/// The geometry drawn so far.
pub(super) struct Geo {
	/// Positions relative to `origin`.
	positions: Vec<Vec3>,
	/// Normals (zero: flat).
	normals:   Vec<Vec3>,
	/// Vertex colors, once any primitive has them.
	colors:    Option<Vec<Rgba8>>,
	/// First texture coordinates, once any primitive has them.
	uvs:       Option<Vec<Vec2>>,
	/// Second texture coordinates.
	uvs1:      Option<Vec<Vec2>>,
	/// Index runs by primitive and material.
	groups:    Groups,
	/// Where positions are relative to (chosen at the first vertex).
	origin:    Option<DVec3>,
	/// Counts.
	stats:     Stats,
}

impl Geo {
	/// Empty geometry; `origin` fixed (prototypes) or chosen at the first
	/// vertex (the stage).
	fn new(origin: Option<DVec3>) -> Self {
		Self {
			positions: Vec::new(),
			normals: Vec::new(),
			colors: None,
			uvs: None,
			uvs1: None,
			groups: Groups::default(),
			origin,
			stats: Stats::default(),
		}
	}

	/// `p` relative to the origin, which the first far-off position sets
	/// (so georeferenced coordinates keep their precision).
	fn place(&mut self, p: DVec3) -> Vec3 {
		let o = *self.origin.get_or_insert_with(|| {
			if p.abs().max_element() > 65_536.0 && p.is_finite() {
				p.round()
			} else {
				DVec3::ZERO
			}
		});
		(p - o).as_vec3()
	}

	/// Adds a vertex; returns its index.
	fn vertex(
		&mut self,
		position: Vec3,
		normal: Vec3,
		color: Option<Rgba8>,
		uv: Option<Vec2>,
		uv1: Option<Vec2>,
	) -> u32 {
		let at = self.positions.len();
		self.positions.push(position);
		self.normals.push(normal);
		push_attribute(&mut self.colors, at, color, Rgba8([255; 4]));
		push_attribute(&mut self.uvs, at, uv, Vec2::ZERO);
		push_attribute(&mut self.uvs1, at, uv1, Vec2::ZERO);
		at as u32
	}

	/// The index list for a primitive and material.
	fn target(
		&mut self,
		primitive: Primitive,
		material: Option<usize>,
		mapped: bool,
	) -> &mut Vec<u32> {
		if mapped {
			self.groups.target(primitive, material)
		} else {
			self.groups.target_unmapped(primitive, material)
		}
	}

	/// The finished geometry as a replayable piece.
	fn finish(self) -> Piece {
		let (indices, parts) = self.groups.finish();
		Piece {
			positions: self.positions,
			normals: self.normals,
			colors: self.colors,
			uvs: self.uvs,
			uvs1: self.uvs1,
			indices,
			parts,
			stats: self.stats,
		}
	}

	/// Appends `piece` under `m` (normals by the inverse transpose,
	/// mirrored triangles rewound).
	fn append(&mut self, piece: &Piece, m: DMat4) {
		let first = self.positions.len() as u32;
		let linear = DMat3::from_mat4(m);
		let det = linear.determinant();
		let normal = if det == 0.0 {
			DMat3::ZERO
		} else {
			linear.inverse().transpose()
		};
		for (i, p) in piece.positions.iter().enumerate() {
			let position = self.place(m.transform_point3(p.as_dvec3()));
			let n = (normal * piece.normals[i].as_dvec3()).normalize_or_zero();
			let n = n.as_vec3();
			let color = piece.colors.as_ref().map(|c| c[i]);
			let uv = piece.uvs.as_ref().map(|c| c[i]);
			let uv1 = piece.uvs1.as_ref().map(|c| c[i]);
			self.vertex(position, n, color, uv, uv1);
		}
		for part in &piece.parts {
			let run = &piece.indices[part.range.start as usize..part.range.end as usize];
			let out = self.target(part.primitive, part.material, part.mapped);
			if det < 0.0 && part.primitive == Primitive::Triangles {
				for tri in run.as_chunks::<3>().0 {
					out.extend([tri[0], tri[2], tri[1]].map(|i| first + i));
				}
			} else {
				out.extend(run.iter().map(|&i| first + i));
			}
		}
		let (s, o) = (&mut self.stats, piece.stats);
		s.faces += o.faces;
		s.triangles += o.triangles;
		s.lines += o.lines;
		s.points += o.points;
	}
}

/// Appends one vertex's optional attribute: materializes the array (with
/// `fill` for earlier vertices) when the first value arrives.
fn push_attribute<T: Copy>(values: &mut Option<Vec<T>>, at: usize, value: Option<T>, fill: T) {
	match (values.as_mut(), value) {
		(Some(v), value) => v.push(value.unwrap_or(fill)),
		(None, Some(value)) => {
			let mut all = vec![fill; at];
			all.push(value);
			*values = Some(all);
		},
		(None, None) => {},
	}
}

/// Geometry drawn once (a `PointInstancer` prototype) to copy per instance.
pub(super) struct Piece {
	/// Positions in prototype space.
	positions: Vec<Vec3>,
	/// Normals.
	normals:   Vec<Vec3>,
	/// Vertex colors.
	colors:    Option<Vec<Rgba8>>,
	/// First texture coordinates.
	uvs:       Option<Vec<Vec2>>,
	/// Second texture coordinates.
	uvs1:      Option<Vec<Vec2>>,
	/// Indices of `parts`.
	indices:   Vec<u32>,
	/// Runs by primitive and material.
	parts:     Vec<Part>,
	/// Counts.
	stats:     Stats,
}

/// Primvar interpolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Interp {
	/// One value.
	Constant,
	/// One per face (curve).
	Uniform,
	/// One per point.
	Vertex,
	/// One per face corner.
	FaceVarying,
}

/// A primvar's values.
pub(super) struct Primvar {
	/// Values, `width` numbers each.
	data:              Vec<f32>,
	/// Numbers per value.
	width:             usize,
	/// How values spread.
	pub(super) interp: Interp,
	/// `:indices`, when indexed.
	indices:           Option<Vec<i32>>,
}

impl Primvar {
	/// Values it holds (after indexing).
	fn len(&self) -> usize {
		self
			.indices
			.as_ref()
			.map_or(self.data.len() / self.width, Vec::len)
	}

	/// Value `i` (after indexing).
	pub(super) fn get(&self, i: usize) -> Option<&[f32]> {
		let j = match &self.indices {
			Some(ix) => usize::try_from(*ix.get(i)?).ok()?,
			None => i,
		};
		self.data.get(j * self.width..(j + 1) * self.width)
	}

	/// The value for face `face`, corner `corner`, point `point`.
	pub(super) fn at(&self, face: usize, corner: usize, point: usize) -> Option<&[f32]> {
		self.get(match self.interp {
			Interp::Constant => 0,
			Interp::Uniform => face,
			Interp::Vertex => point,
			Interp::FaceVarying => corner,
		})
	}
}

/// A material binding.
#[derive(Clone, Debug)]
struct Bind {
	/// The material prim.
	material: Vec<Name>,
	/// `bindMaterialAs = "strongerThanDescendants"`.
	strong:   bool,
}

/// The bindings authored on one prim (purpose 0 preview, 1 all).
#[derive(Clone, Debug, Default)]
pub(super) struct Level {
	/// Direct bindings by purpose.
	direct:      [Option<Bind>; 2],
	/// Collection bindings: purpose, collection, binding.
	collections: Vec<(usize, Target, Bind)>,
}

/// A collection's membership rules.
struct Collection {
	/// Included paths (or collections).
	includes: Vec<Target>,
	/// Excluded paths.
	excludes: Vec<Vec<Name>>,
	/// `expansionRule = "explicitOnly"`.
	explicit: bool,
	/// `includeRoot`.
	root:     bool,
}

/// A collection: the prim holding it and its name.
type CollectionKey = (Vec<Name>, Box<str>);

/// The texture coordinate primvars of uv sets 0 and 1.
type UvNames = [Option<Box<str>>; 2];

/// What a material slot is keyed by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum MatKey {
	/// A bound material, one-sided or not.
	Bound(Vec<Name>, bool),
	/// A display color (RGBA bits), one-sided or not.
	Display([u32; 4], bool),
	/// No material but back faces culled.
	Plain,
	/// Unlit draw-mode lines and untextured cards (linear RGB bits),
	/// one-sided or not.
	Standin([u32; 3], bool),
	/// An unlit draw-mode card texture, mirrored along u or not.
	Card(Vec<String>, bool),
}

/// How a gprim looks: its material and the primvars it reads.
#[derive(Clone, Debug, Default)]
struct Look {
	/// The material.
	material: Option<usize>,
	/// A material is bound.
	bound:    bool,
	/// Texture coordinate primvars for uv sets 0 and 1.
	uv:       [Option<Box<str>>; 2],
	/// The color primvar drawn as vertex colors.
	color:    Option<Box<str>>,
	/// The opacity primvar drawn as vertex alpha.
	opacity:  Option<Box<str>>,
}

/// Purpose of a prim.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
	/// `default`.
	Default,
	/// `render`.
	Render,
	/// `proxy`.
	Proxy,
	/// `guide`.
	Guide,
	/// Any other token: drawn by no renderer.
	Other,
}

/// What a prim inherits from its parent.
#[derive(Clone)]
struct Ctx<'a> {
	/// The parent's world transform.
	world:     DMat4,
	/// The inherited purpose.
	purpose:   Purpose,
	/// Below an instance.
	instance:  bool,
	/// Traversal depth, including jumps to prototypes.
	depth:     usize,
	/// The instancer's path and context outside this prototype.
	instancer: Option<(&'a [Name], &'a Self)>,
	/// The inherited `skel:skeleton`.
	skeleton:  Option<Rc<[Name]>>,
	/// The inherited `skel:animationSource`.
	animation: Option<Rc<[Name]>>,
	/// The inherited `model:drawMode`.
	draw_mode: DrawMode,
}

/// How a model draws (`UsdGeomModelAPI` `model:drawMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DrawMode {
	/// Its geometry.
	Default,
	/// Its local axes.
	Origin,
	/// Its bounding box's edges.
	Bounds,
	/// Textured cards around its bounds.
	Cards,
}

/// The stage being drawn.
pub(super) struct Scene<'s, 'r, 'a> {
	/// The composed stage.
	pub(super) stage: &'s mut Stage<'r, 'a>,
	/// The geometry (a prototype's while one is drawn).
	geo:              Geo,
	/// Materials by number.
	materials:        Vec<Material>,
	/// Material numbers by key.
	keys:             HashMap<MatKey, usize>,
	/// Materials read, by path.
	shaded:           HashMap<Vec<Name>, Option<Rc<Shaded>>>,
	/// Collections read, by prim and name.
	collections:      HashMap<CollectionKey, Option<Rc<Collection>>>,
	/// Polygon triangulation scratch.
	tri:              Triangulator,
	/// The first camera's world transform and field of view.
	camera:           Option<(DMat4, f32)>,
	/// The up-axis conversion (identity while a prototype is drawn).
	root:             DMat4,
	/// Things not drawn.
	skipped:          usize,
}

/// Draws the stage into a mesh.
pub(super) fn build(stage: &mut Stage<'_, '_>) -> Mesh {
	let up_z = stage
		.root_meta()
		.iter()
		.find(|(k, _)| &**k == "upAxis")
		.and_then(|(_, v)| v.text())
		.is_some_and(|a| a.eq_ignore_ascii_case("z"));
	let root = if up_z {
		DMat4::from_rotation_x(-std::f64::consts::FRAC_PI_2)
	} else {
		DMat4::IDENTITY
	};
	let mut scene = Scene {
		stage,
		geo: Geo::new(None),
		materials: Vec::new(),
		keys: HashMap::default(),
		shaded: HashMap::default(),
		collections: HashMap::default(),
		tri: Triangulator::default(),
		camera: None,
		root,
		skipped: 0,
	};
	let index = scene.stage.root_index();
	let ctx = Ctx {
		world:     root,
		purpose:   Purpose::Default,
		instance:  false,
		depth:     0,
		instancer: None,
		skeleton:  None,
		animation: None,
		draw_mode: DrawMode::Default,
	};
	let mut path = Vec::new();
	let mut levels = Vec::new();
	scene.walk(&index, &mut path, &ctx, &mut levels);
	scene.finish()
}

/// Whether prims of type `ty` carry transforms.
fn xformable(ty: &str) -> bool {
	!matches!(ty, "Scope" | "Material" | "Shader" | "NodeGraph" | "GeomSubset")
}

/// A transform op's matrix (column vectors).
fn op_matrix(kind: &str, v: &[f64]) -> Option<DMat4> {
	let v3 = || match v {
		[x, y, z, ..] => Some(DVec3::new(*x, *y, *z)),
		[s] => Some(DVec3::splat(*s)),
		_ => None,
	};
	let angles = || v3().map(|a| a * std::f64::consts::PI / 180.0);
	let single = || v.first().map(|a| a.to_radians());
	let (rx, ry, rz) = (DMat4::from_rotation_x, DMat4::from_rotation_y, DMat4::from_rotation_z);
	Some(match kind {
		"translate" => DMat4::from_translation(v3()?),
		"scale" => DMat4::from_scale(v3()?),
		"rotateX" => rx(single()?),
		"rotateY" => ry(single()?),
		"rotateZ" => rz(single()?),
		"rotateXYZ" => {
			let a = angles()?;
			rz(a.z) * ry(a.y) * rx(a.x)
		},
		"rotateXZY" => {
			let a = angles()?;
			ry(a.y) * rz(a.z) * rx(a.x)
		},
		"rotateYXZ" => {
			let a = angles()?;
			rz(a.z) * rx(a.x) * ry(a.y)
		},
		"rotateYZX" => {
			let a = angles()?;
			rx(a.x) * rz(a.z) * ry(a.y)
		},
		"rotateZXY" => {
			let a = angles()?;
			ry(a.y) * rx(a.x) * rz(a.z)
		},
		"rotateZYX" => {
			let a = angles()?;
			rx(a.x) * ry(a.y) * rz(a.z)
		},
		"orient" => {
			let [x, y, z, w] = *v.get(..4)? else {
				return None;
			};
			let q = DQuat::from_xyzw(x, y, z, w);
			if q.length_squared() == 0.0 {
				return None;
			}
			DMat4::from_quat(q.normalize())
		},
		"transform" => DMat4::from_cols_array(v.first_chunk()?),
		_ => return None,
	})
}

/// The matrix of 16 numbers (USD row-major, row vectors) as column-vector
/// glam.
pub(super) fn matrix(v: &[f64]) -> Option<DMat4> {
	Some(DMat4::from_cols_array(v.first_chunk()?))
}

/// Linear color to sRGB bytes.
fn rgba(c: &[f32], opacity: f32) -> Rgba8 {
	let byte = |x: f32| (x.clamp(0.0, 1.0) * 255.0).round() as u8;
	let ch = |k: usize| byte(srgb(f64::from(c.get(k).copied().unwrap_or(1.0))));
	Rgba8([ch(0), ch(1), ch(2), byte(opacity)])
}

/// The numbers per element a type name implies (`texCoord2f[]` → 2).
fn type_width(name: &str) -> Option<usize> {
	let base = name.trim_end_matches("[]");
	if base.starts_with("matrix") {
		return None;
	}
	base
		.bytes()
		.rev()
		.find(u8::is_ascii_digit)
		.map(|d| usize::from(d - b'0'))
		.filter(|w| (1..=4).contains(w))
		.or(Some(1))
}

impl Scene<'_, '_, '_> {
	/// The mesh drawn.
	fn finish(self) -> Mesh {
		let geo = self.geo;
		let origin = geo.origin.unwrap_or(DVec3::ZERO);
		let viewpoint = self.camera.map(|(m, fov)| {
			let position = m.transform_point3(DVec3::ZERO) - origin;
			let direction = m.transform_vector3(DVec3::NEG_Z).normalize_or(DVec3::NEG_Z);
			let up = m.transform_vector3(DVec3::Y).normalize_or(DVec3::Y);
			Viewpoint {
				position: position.as_vec3(),
				direction: direction.as_vec3(),
				up: up.as_vec3(),
				fov,
				ortho: None,
				..Viewpoint::default()
			}
		});
		let (indices, parts) = geo.groups.finish();
		let mut stats = geo.stats;
		stats.vertices = geo.positions.len();
		stats.skipped += self.skipped + self.stage.skipped;
		Mesh {
			positions: geo.positions,
			normals: geo.normals,
			colors: geo.colors,
			uvs: geo.uvs,
			uvs1: geo.uvs1,
			tangents: None,
			indices,
			parts,
			materials: self.materials,
			viewpoint,
			origin,
			requires: std::mem::take(&mut self.stage.requires),
			stats,
			..Mesh::default()
		}
	}

	/// Draws the children of the prim `index` indexes.
	fn walk(&mut self, index: &Index, path: &mut Vec<Name>, ctx: &Ctx, levels: &mut Vec<Level>) {
		if path.len() >= MAX_DEPTH || ctx.depth >= MAX_DEPTH {
			self.skipped += 1;
			return;
		}
		let instance = ctx.instance || self.stage.bool_meta(index, "instanceable");
		let names = self.stage.child_names(index);
		let mut kids = Vec::with_capacity(names.len());
		for name in names {
			if let Some(kid) = self
				.stage
				.child(index, name, path.len() as u32 + 1, instance)
			{
				kids.push((name, kid));
			}
		}
		let render = kids
			.iter()
			.any(|(_, k)| self.purpose(k) == Some(Purpose::Render));
		let ctx = Ctx { instance, ..ctx.clone() };
		for (name, kid) in &kids {
			path.push(*name);
			self.visit(kid, path, &ctx, render, false, levels);
			path.pop();
		}
	}

	/// The purpose a prim authors.
	fn purpose(&self, index: &Index) -> Option<Purpose> {
		Some(match self.token(index, "purpose")?.as_str() {
			"render" => Purpose::Render,
			"proxy" => Purpose::Proxy,
			"guide" => Purpose::Guide,
			"default" => Purpose::Default,
			// Not a purpose any renderer draws (USD's render tags).
			_ => Purpose::Other,
		})
	}

	/// Draws one prim and its subtree: `render` says a sibling has the
	/// render purpose; a `prototype` root draws even when only `over`s
	/// define it.
	fn visit(
		&mut self,
		index: &Index,
		path: &mut Vec<Name>,
		parent: &Ctx,
		render: bool,
		prototype: bool,
		levels: &mut Vec<Level>,
	) {
		match self.stage.specifier(index) {
			"def" => {},
			"over" if prototype => {},
			_ => return,
		}
		if self.stage.meta(index, "active").and_then(Value::bool) == Some(false) {
			return;
		}
		let ty = self.stage.type_name(index).to_owned();
		if ty.starts_with("RealityKit")
			|| ty.starts_with("Preliminary_")
			|| matches!(ty.as_str(), "Material" | "Shader" | "NodeGraph" | "GeomSubset")
		{
			return;
		}
		if self.token(index, "visibility").as_deref() == Some("invisible") {
			return;
		}
		let purpose = self.purpose(index).unwrap_or(parent.purpose);
		if matches!(purpose, Purpose::Guide | Purpose::Other) || (purpose == Purpose::Proxy && render)
		{
			return;
		}
		let world = if xformable(&ty) {
			let (local, reset) = self.local(index);
			if reset {
				self.root * local
			} else {
				parent.world * local
			}
		} else {
			parent.world
		};
		let target = |scene: &mut Self, name: &str| -> Option<Rc<[Name]>> {
			scene
				.stage
				.targets(index, name, false)
				.into_iter()
				.next()
				.map(|t| t.prim.into())
		};
		let skeleton = target(self, "skel:skeleton").or_else(|| parent.skeleton.clone());
		let animation = target(self, "skel:animationSource").or_else(|| parent.animation.clone());
		let draw_mode = match self.token(index, "model:drawMode").as_deref() {
			Some("default") => DrawMode::Default,
			Some("origin") => DrawMode::Origin,
			Some("bounds") => DrawMode::Bounds,
			Some("cards") => DrawMode::Cards,
			_ => parent.draw_mode,
		};
		let ctx = Ctx {
			world,
			purpose,
			instance: parent.instance,
			depth: parent.depth + 1,
			instancer: parent.instancer,
			skeleton,
			animation,
			draw_mode,
		};
		levels.push(self.level(index));
		if draw_mode != DrawMode::Default
			&& (self.boolean(index, "model:applyDrawMode") == Some(true)
				|| self.stage.meta(index, "kind").and_then(Value::text) == Some("component"))
		{
			// The model draws as its stand-in (components apply their
			// draw mode as usdview does).
			self.standin(&ty, index, path, &ctx, levels);
			levels.pop();
			return;
		}
		if self.stage.is_complete(index) {
			self.draw(&ty, index, path, &ctx, levels);
		}
		if ty != "PointInstancer" {
			self.walk(index, path, &ctx, levels);
		}
		levels.pop();
	}

	/// Draws a prim's own geometry by its type.
	fn draw(&mut self, ty: &str, index: &Index, path: &[Name], ctx: &Ctx, levels: &mut Vec<Level>) {
		match ty {
			"Mesh" => self.mesh(index, path, ctx, levels),
			"Points" => self.points(index, path, ctx.world, levels),
			"BasisCurves" | "NurbsCurves" | "HermiteCurves" => {
				self.curves(ty, index, path, ctx.world, levels);
			},
			"NurbsPatch" => self.patch(index, path, ctx.world, levels),
			"TetMesh" => self.tet_mesh(index, path, ctx.world, levels),
			"Cube" | "Sphere" | "Cylinder" | "Cylinder_1" | "Cone" | "Capsule" | "Capsule_1"
			| "Plane" => {
				self.implicit(ty, index, path, ctx.world, levels);
			},
			"Camera" => {
				if self.camera.is_none() {
					let focal = self.real(index, "focalLength").unwrap_or(50.0);
					let h = self.real(index, "horizontalAperture").unwrap_or(20.955);
					let v = self.real(index, "verticalAperture").unwrap_or(15.2908);
					let aperture = h.min(v).max(1e-6);
					let fov = 2.0 * (aperture / (2.0 * focal.max(1e-6))).atan();
					self.camera = Some((ctx.world, fov as f32));
				}
			},
			"PointInstancer" => self.instancer(index, path, ctx),
			"Volume" | "OpenVDBAsset" | "Field3DAsset" => self.skipped += 1,
			_ => {},
		}
	}

	/// The prim's local transform from its `xformOpOrder`, and whether it
	/// resets the parent's (`!resetXformStack!`).
	fn local(&mut self, index: &Index) -> (DMat4, bool) {
		let Some(order) = self
			.stage
			.attr(index, "xformOpOrder")
			.and_then(|a| a.value.tokens().map(Cow::into_owned))
		else {
			return (DMat4::IDENTITY, false);
		};
		let mut m = DMat4::IDENTITY;
		let mut reset = false;
		for op in &order {
			if &**op == "!resetXformStack!" {
				m = DMat4::IDENTITY;
				reset = true;
				continue;
			}
			let (invert, name) = match op.strip_prefix("!invert!") {
				Some(name) => (true, name),
				None => (false, &**op),
			};
			let Some(value) = self.doubles(index, name) else {
				continue;
			};
			let kind = name.split(':').nth(1).unwrap_or("");
			let Some(mut op) = op_matrix(kind, &value) else {
				self.skipped += 1;
				continue;
			};
			if invert {
				op = if op.determinant() == 0.0 {
					DMat4::IDENTITY
				} else {
					op.inverse()
				};
			}
			m *= op;
		}
		if !m.is_finite() {
			return (DMat4::IDENTITY, reset);
		}
		(m, reset)
	}

	/// The world transform of the prim at `path` (its ancestors' and own
	/// transforms over the up-axis conversion).
	pub(super) fn world_of(&mut self, path: &[Name]) -> DMat4 {
		let mut world = self.root;
		for k in 1..=path.len() {
			let Some(index) = self.stage.prim_at(&path[..k]) else {
				break;
			};
			if !xformable(self.stage.type_name(&index)) {
				continue;
			}
			let (local, reset) = self.local(&index);
			world = if reset {
				self.root * local
			} else {
				world * local
			};
		}
		world
	}

	/// A token attribute.
	fn token(&self, index: &Index, name: &str) -> Option<String> {
		self
			.stage
			.attr(index, name)
			.and_then(|a| a.value.text().map(str::to_owned))
	}

	/// A token array attribute.
	pub(super) fn tokens(&self, index: &Index, name: &str) -> Option<Vec<Box<str>>> {
		self
			.stage
			.attr(index, name)
			.and_then(|a| a.value.tokens().map(Cow::into_owned))
	}

	/// A real attribute.
	fn real(&self, index: &Index, name: &str) -> Option<f64> {
		self.stage.attr(index, name).and_then(|a| a.value.real())
	}

	/// A boolean attribute.
	fn boolean(&self, index: &Index, name: &str) -> Option<bool> {
		self.stage.attr(index, name).and_then(|a| a.value.bool())
	}

	/// A numeric array attribute as `f32`s.
	pub(super) fn floats(&self, index: &Index, name: &str) -> Option<Vec<f32>> {
		self
			.stage
			.attr(index, name)
			.and_then(|a| a.value.floats().map(Cow::into_owned))
	}

	/// A numeric array attribute as `f64`s.
	pub(super) fn doubles(&self, index: &Index, name: &str) -> Option<Vec<f64>> {
		self
			.stage
			.attr(index, name)
			.and_then(|a| a.value.doubles().map(Cow::into_owned))
	}

	/// An integer array attribute.
	pub(super) fn ints(&self, index: &Index, name: &str) -> Option<Vec<i32>> {
		self
			.stage
			.attr(index, name)
			.and_then(|a| a.value.ints().map(Cow::into_owned))
	}

	/// A points-like attribute as positions.
	fn vectors(&self, index: &Index, name: &str) -> Option<Vec<DVec3>> {
		let v = self.doubles(index, name)?;
		Some(
			v.as_chunks::<3>()
				.0
				.iter()
				.map(|c| DVec3::from_array(*c))
				.collect(),
		)
	}

	/// Primvar `name` (`width` numbers per value unless its type says
	/// otherwise); `fallback` interpolation when unauthored. None when
	/// absent or with an element size this does not draw.
	pub(super) fn primvar(
		&self,
		index: &Index,
		name: &str,
		width: usize,
		fallback: Interp,
	) -> Option<Primvar> {
		let element = self
			.stage
			.prop_meta(index, name, "elementSize")
			.and_then(Value::real)
			.unwrap_or(1.0);
		if element > 1.0 {
			return None;
		}
		self.elements(index, name, width, fallback)
	}

	/// [`Scene::primvar`] whatever its element size (values are then
	/// `elementSize` consecutive elements, as joint influences are).
	pub(super) fn elements(
		&self,
		index: &Index,
		name: &str,
		width: usize,
		fallback: Interp,
	) -> Option<Primvar> {
		let data = self.floats(index, name)?;
		let width = self
			.stage
			.prop_meta(index, name, "typeName")
			.and_then(Value::text)
			.and_then(type_width)
			.unwrap_or(width);
		if data.len() < width {
			return None;
		}
		let interp = match self
			.stage
			.prop_meta(index, name, "interpolation")
			.and_then(Value::text)
		{
			Some("constant") => Interp::Constant,
			Some("uniform") => Interp::Uniform,
			Some("vertex" | "varying") => Interp::Vertex,
			Some("faceVarying") => Interp::FaceVarying,
			_ => fallback,
		};
		let indices = self.ints(index, &format!("{name}:indices"));
		Some(Primvar { data, width, interp, indices })
	}

	/// The texture coordinate primvar `var` names (with fallbacks for set 0:
	/// `st`, common exporter names, any texCoord2 primvar).
	fn uv_primvar(&self, index: &Index, var: Option<&str>, first: bool) -> Option<Primvar> {
		let name = |v: &str| {
			if v.starts_with("primvars:") {
				v.to_owned()
			} else {
				format!("primvars:{v}")
			}
		};
		if let Some(var) = var
			&& let Some(pv) = self.primvar(index, &name(var), 2, Interp::Vertex)
		{
			return Some(pv);
		}
		if !first {
			return None;
		}
		for fallback in ["st", "UVMap", "map1", "st0", "uv", "UVW"] {
			if let Some(pv) = self.primvar(index, &name(fallback), 2, Interp::Vertex) {
				return Some(pv);
			}
		}
		let any = self.stage.property_names(index).into_iter().find(|p| {
			p.starts_with("primvars:")
				&& !p.ends_with(":indices")
				&& self
					.stage
					.prop_meta(index, p, "typeName")
					.and_then(Value::text)
					.is_some_and(|t| t.starts_with("texCoord2"))
		})?;
		let any = any.to_owned();
		self.primvar(index, &any, 2, Interp::Vertex)
	}

	/// The bindings a prim authors.
	fn level(&mut self, index: &Index) -> Level {
		let names: Vec<String> = self
			.stage
			.property_names(index)
			.into_iter()
			.filter(|n| n.starts_with("material:binding"))
			.map(str::to_owned)
			.collect();
		let mut level = Level::default();
		for name in names {
			let strong = self
				.stage
				.prop_meta(index, &name, "bindMaterialAs")
				.and_then(Value::text)
				== Some("strongerThanDescendants");
			let rest = &name["material:binding".len()..];
			let targets = self.stage.targets(index, &name, false);
			match rest {
				"" | ":preview" => {
					let purpose = usize::from(rest.is_empty());
					if let Some(t) = targets.first() {
						level.direct[purpose] = Some(Bind { material: t.prim.clone(), strong });
					}
				},
				_ => {
					let Some(binding) = rest.strip_prefix(":collection:") else {
						continue;
					};
					let purpose = if binding.starts_with("preview:") {
						0
					} else if binding.starts_with("full:") {
						continue;
					} else {
						1
					};
					if let [collection, material, ..] = targets.as_slice() {
						level.collections.push((purpose, collection.clone(), Bind {
							material: material.prim.clone(),
							strong,
						}));
					}
				},
			}
		}
		level
	}

	/// The bindings of every prim on `path` (for prototypes drawn away
	/// from their place in the traversal).
	fn levels_of(&mut self, path: &[Name]) -> Vec<Level> {
		let mut levels = Vec::with_capacity(path.len());
		for k in 1..=path.len() {
			match self.stage.prim_at(&path[..k]) {
				Some(index) => levels.push(self.level(&index)),
				None => levels.push(Level::default()),
			}
		}
		levels
	}

	/// The material bound to the prim at `path` given the bindings on it
	/// and its ancestors (`levels`, root first): the preview purpose, else
	/// all-purpose; collection bindings before direct ones on each prim;
	/// the nearest wins unless an ancestor's is stronger than descendants.
	fn bound(&mut self, path: &[Name], levels: &[Level]) -> Option<Vec<Name>> {
		for purpose in 0..2 {
			let mut found: Option<&Bind> = None;
			for level in levels.iter().rev() {
				let mut candidate = None;
				for (p, collection, bind) in &level.collections {
					if *p == purpose && self.member(collection, path, 0) {
						candidate = Some(bind);
						break;
					}
				}
				if let Some(c) = candidate.or(level.direct[purpose].as_ref())
					&& (found.is_none() || c.strong)
				{
					found = Some(c);
				}
			}
			if let Some(bind) = found {
				return Some(bind.material.clone());
			}
		}
		None
	}

	/// The collection `name` on the prim at `prim`.
	fn collection(&mut self, prim: &[Name], name: &str) -> Option<Rc<Collection>> {
		let key = (prim.to_vec(), Box::<str>::from(name));
		if let Some(known) = self.collections.get(&key) {
			return known.clone();
		}
		let found = self.stage.prim_at(prim).map(|index| {
			let base = format!("collection:{name}");
			let includes = self
				.stage
				.targets(&index, &format!("{base}:includes"), false);
			let excludes = self
				.stage
				.targets(&index, &format!("{base}:excludes"), false)
				.into_iter()
				.map(|t| t.prim)
				.collect();
			let explicit = self
				.token(&index, &format!("{base}:expansionRule"))
				.as_deref()
				== Some("explicitOnly");
			let root = self
				.boolean(&index, &format!("{base}:includeRoot"))
				.unwrap_or(false);
			Rc::new(Collection { includes, excludes, explicit, root })
		});
		self.collections.insert(key, found.clone());
		found
	}

	/// Whether the prim at `path` is in the collection `target` names
	/// (`</Prim.collection:name>`): the nearest include or exclude decides.
	fn member(&mut self, target: &Target, path: &[Name], depth: usize) -> bool {
		let Some(name) = target
			.prop
			.as_deref()
			.and_then(|p| p.strip_prefix("collection:"))
		else {
			return false;
		};
		let Some(c) = self.collection(&target.prim, name) else {
			return false;
		};
		let mut best: Option<usize> = (c.root && !c.explicit).then_some(0);
		for inc in &c.includes {
			if inc
				.prop
				.as_deref()
				.is_some_and(|p| p.starts_with("collection:"))
			{
				if depth < 8 && self.member(inc, path, depth + 1) {
					best = Some(path.len());
				}
				continue;
			}
			if inc.prop.is_some() {
				continue;
			}
			let hit = if c.explicit {
				inc.prim == path
			} else {
				path.starts_with(&inc.prim)
			};
			if hit {
				best = Some(best.map_or(inc.prim.len(), |b| b.max(inc.prim.len())));
			}
		}
		let excluded = c
			.excludes
			.iter()
			.filter(|e| path.starts_with(e))
			.map(Vec::len)
			.max();
		match (best, excluded) {
			(Some(i), Some(e)) => i > e,
			(Some(_), None) => true,
			_ => false,
		}
	}

	/// The material read from the prim at `path` (cached).
	fn shaded(&mut self, path: &[Name]) -> Option<Rc<Shaded>> {
		if let Some(known) = self.shaded.get(path) {
			return known.clone();
		}
		let found = Shader::new(self.stage).material(path).map(Rc::new);
		self.shaded.insert(path.to_vec(), found.clone());
		found
	}

	/// The material slot for `key`, made by `make` on first use.
	fn slot(&mut self, key: MatKey, make: impl FnOnce() -> Material) -> usize {
		if let Some(&at) = self.keys.get(&key) {
			return at;
		}
		let at = self.materials.len();
		self.materials.push(make());
		self.keys.insert(key, at);
		at
	}

	/// How the gprim at `path` looks: its bound material (and the primvars
	/// that material reads), else its display color and opacity.
	fn look(&mut self, index: &Index, path: &[Name], levels: &[Level], one_sided: bool) -> Look {
		if let Some(material) = self.bound(path, levels)
			&& let Some(shaded) = self.shaded(&material)
		{
			let at = self.slot(MatKey::Bound(material, one_sided), || {
				let mut m = shaded.material.clone();
				m.one_sided = one_sided;
				m
			});
			let primvar = |v: &str| -> Box<str> {
				if v.starts_with("primvars:") {
					v.into()
				} else {
					format!("primvars:{v}").into()
				}
			};
			return Look {
				material: Some(at),
				bound:    true,
				uv:       [shaded.uv_sets.first().cloned(), shaded.uv_sets.get(1).cloned()],
				color:    shaded.color.as_deref().map(primvar),
				opacity:  None,
			};
		}
		let color = self.primvar(index, "primvars:displayColor", 3, Interp::Constant);
		let opacity = self.primvar(index, "primvars:displayOpacity", 1, Interp::Constant);
		if color.is_none() && opacity.is_none() {
			let material = one_sided.then(|| {
				self.slot(MatKey::Plain, || {
					let mut m = Material::defined("default".into());
					m.one_sided = true;
					m
				})
			});
			return Look { material, ..Look::default() };
		}
		let constant = |p: &Option<Primvar>| {
			p.as_ref()
				.is_none_or(|p| p.interp == Interp::Constant || p.len() == 1)
		};
		if constant(&color) && constant(&opacity) {
			let c = color
				.as_ref()
				.and_then(|c| c.get(0))
				.map_or([0.5; 3], |c| [0, 1, 2].map(|k| c.get(k).copied().unwrap_or(0.5)));
			let o = opacity
				.as_ref()
				.and_then(|o| o.get(0))
				.and_then(|o| o.first().copied())
				.unwrap_or(1.0);
			let bits = [c[0].to_bits(), c[1].to_bits(), c[2].to_bits(), o.to_bits()];
			let material = self.slot(MatKey::Display(bits, one_sided), || {
				let mut m = Material::defined("displayColor".into());
				m.diffuse = Some(srgb3(c.map(f64::from)));
				m.opacity = o;
				m.one_sided = one_sided;
				m
			});
			return Look { material: Some(material), ..Look::default() };
		}
		let material = self.slot(MatKey::Display([1f32.to_bits(); 4], one_sided), || {
			let mut m = Material::defined("displayColor".into());
			m.diffuse = Some([1.0; 3]);
			m.one_sided = one_sided;
			m
		});
		Look {
			material: Some(material),
			color: color.is_some().then(|| "primvars:displayColor".into()),
			opacity: opacity.is_some().then(|| "primvars:displayOpacity".into()),
			..Look::default()
		}
	}

	/// Room for `n` more vertices? Counts the gprim skipped when not.
	const fn room(&mut self, n: usize) -> bool {
		if self.geo.positions.len().saturating_add(n) > MAX_VERTICES {
			self.skipped += 1;
			return false;
		}
		true
	}

	/// The per-face materials of a mesh's `materialBind` `GeomSubset`s (None
	/// when it has none), and the uv primvars of the first subset material.
	fn subsets(
		&mut self,
		mesh: &Index,
		path: &[Name],
		ctx: &Ctx,
		levels: &mut Vec<Level>,
		faces: usize,
		look: &Look,
	) -> (Option<Vec<Option<usize>>>, UvNames) {
		let one_sided = !self.boolean(mesh, "doubleSided").unwrap_or(false);
		let mut out: Option<Vec<Option<usize>>> = None;
		let mut uv = [None, None];
		let instance = ctx.instance || self.stage.bool_meta(mesh, "instanceable");
		for name in self.stage.child_names(mesh) {
			let Some(subset) = self
				.stage
				.child(mesh, name, path.len() as u32 + 1, instance)
			else {
				continue;
			};
			if self.stage.type_name(&subset) != "GeomSubset"
				|| self.stage.specifier(&subset) != "def"
				|| self
					.token(&subset, "elementType")
					.is_some_and(|t| t != "face")
				|| self
					.token(&subset, "familyName")
					.is_some_and(|f| f != "materialBind")
			{
				continue;
			}
			let Some(indices) = self.ints(&subset, "indices") else {
				continue;
			};
			let mut sub_path = path.to_vec();
			sub_path.push(name);
			levels.push(self.level(&subset));
			let sub = self.look(&subset, &sub_path, levels, one_sided);
			levels.pop();
			if !sub.bound {
				continue;
			}
			if uv[0].is_none() {
				uv.clone_from(&sub.uv);
			}
			let faces_mat = out.get_or_insert_with(|| vec![look.material; faces]);
			for &f in &indices {
				if let Some(slot) = usize::try_from(f).ok().and_then(|f| faces_mat.get_mut(f)) {
					*slot = sub.material;
				}
			}
		}
		(out, uv)
	}

	/// A `UsdGeomMesh`: polygons (holes skipped, concave ones ear-clipped),
	/// normals as authored (any interpolation), else smooth for subdivision
	/// schemes and flat for `none`/`bilinear`; primvars by interpolation;
	/// `GeomSubset` materials; skinned at its pose when bound to a skeleton.
	fn mesh(&mut self, index: &Index, path: &[Name], ctx: &Ctx, levels: &mut Vec<Level>) {
		let Some(mut points) = self.floats(index, "points") else {
			return;
		};
		let (Some(counts), Some(fvi)) =
			(self.ints(index, "faceVertexCounts"), self.ints(index, "faceVertexIndices"))
		else {
			self.skipped += 1;
			return;
		};
		let n_points = points.len() / 3;
		let skinned = ctx
			.skeleton
			.clone()
			.filter(|_| {
				self
					.stage
					.attr(index, "primvars:skel:jointIndices")
					.is_some()
			})
			.and_then(|skeleton| self.skin(index, &mut points, &skeleton, ctx.animation.as_deref()));
		let (world, rotations) = match skinned {
			Some((world, rotations)) => (world, Some(rotations)),
			None => (ctx.world, None),
		};
		let holes: HashSet<usize> = self
			.ints(index, "holeIndices")
			.unwrap_or_default()
			.into_iter()
			.filter_map(|h| usize::try_from(h).ok())
			.collect();
		let left = self.token(index, "orientation").as_deref() == Some("leftHanded");
		let scheme = self
			.token(index, "subdivisionScheme")
			.unwrap_or_else(|| "catmullClark".into());
		let one_sided = !self.boolean(index, "doubleSided").unwrap_or(false);
		let look = self.look(index, path, levels, one_sided);
		let (face_materials, subset_uv) = self.subsets(index, path, ctx, levels, counts.len(), &look);
		let uv_names = if look.bound {
			look.uv.clone()
		} else {
			subset_uv
		};
		let mut normals = self
			.primvar(index, "primvars:normals", 3, Interp::Vertex)
			.or_else(|| self.primvar(index, "normals", 3, Interp::Vertex));
		let mut colors = look
			.color
			.as_deref()
			.and_then(|n| self.primvar(index, n, 3, Interp::Constant));
		let mut opacity = look
			.opacity
			.as_deref()
			.and_then(|n| self.primvar(index, n, 1, Interp::Constant));
		let mut uv0 = self.uv_primvar(index, uv_names[0].as_deref(), true);
		let mut uv1 = uv_names[1]
			.as_deref()
			.and_then(|v| self.uv_primvar(index, Some(v), false));
		let (n_faces, n_corners) = (counts.len(), fvi.len());
		let expected = |interp: Interp| match interp {
			Interp::Constant => 1,
			Interp::Uniform => n_faces,
			Interp::Vertex => n_points,
			Interp::FaceVarying => n_corners,
		};
		let mut invalid = 0;
		for pv in [&mut normals, &mut colors, &mut opacity, &mut uv0, &mut uv1] {
			if pv.as_ref().is_some_and(|p| p.len() < expected(p.interp)) {
				*pv = None;
				invalid += 1;
			}
		}
		self.skipped += invalid;
		let per_corner = [&normals, &colors, &opacity, &uv0, &uv1].iter().any(
			|p| matches!(p, Some(pv) if matches!(pv.interp, Interp::Uniform | Interp::FaceVarying)),
		);
		let smooth = normals.is_none() && !matches!(scheme.as_str(), "none" | "bilinear");
		let linear = DMat3::from_mat4(world);
		let det = linear.determinant();
		let normal_m = if det == 0.0 {
			DMat3::ZERO
		} else {
			linear.inverse().transpose()
		};
		let flip = left != (det < 0.0);
		// Triangulate in the mesh's own space.
		let mut tris: Vec<[u32; 3]> = Vec::new();
		let mut tri_face: Vec<u32> = Vec::new();
		let mut corners: Vec<Vec3> = Vec::new();
		let mut local: Vec<u32> = Vec::new();
		let mut start = 0usize;
		let mut faces = 0;
		for (f, &count) in counts.iter().enumerate() {
			let Ok(count) = usize::try_from(count) else {
				self.skipped += 1;
				break;
			};
			let Some(face) = fvi.get(start..start + count) else {
				self.skipped += 1;
				break;
			};
			let first = start;
			start += count;
			if holes.contains(&f) {
				continue;
			}
			corners.clear();
			let mut ok = count >= 3;
			for &i in face {
				match usize::try_from(i).ok().filter(|&i| i < n_points) {
					Some(i) => {
						corners.push(Vec3::new(points[3 * i], points[3 * i + 1], points[3 * i + 2]));
					},
					None => ok = false,
				}
			}
			if !ok {
				self.skipped += 1;
				continue;
			}
			local.clear();
			if self.tri.run(&corners, &mut local) == 0 {
				continue;
			}
			faces += 1;
			for t in local.as_chunks::<3>().0 {
				tris.push(t.map(|k| (first + k as usize) as u32));
				tri_face.push(f as u32);
			}
		}
		let vertex_count = if per_corner { n_corners } else { n_points };
		if !self.room(vertex_count) {
			return;
		}
		let world_points: Vec<DVec3> = points
			.as_chunks::<3>()
			.0
			.iter()
			.map(|p| world.transform_point3(DVec3::from(p.map(f64::from))))
			.collect();
		let point_of = |c: u32| fvi[c as usize] as usize;
		let smooth_normals = smooth.then(|| {
			let mut acc = vec![DVec3::ZERO; n_points];
			for t in &tris {
				let [a, b, c] = t.map(|c| world_points[point_of(c)]);
				let n = (b - a).cross(c - a);
				for &corner in t {
					acc[point_of(corner)] += n;
				}
			}
			acc.into_iter()
				.map(|n| n.normalize_or_zero().as_vec3())
				.collect::<Vec<_>>()
		});
		let mut slots = vec![u32::MAX; vertex_count];
		let mapped = uv0.is_some();
		for (t, &f) in tris.iter().zip(&tri_face) {
			let mut ids = [0u32; 3];
			for (k, &corner) in t.iter().enumerate() {
				let point = point_of(corner);
				let slot = if per_corner { corner as usize } else { point };
				if slots[slot] == u32::MAX {
					let face = f as usize;
					let corner = corner as usize;
					let normal = match (&normals, &smooth_normals) {
						(Some(pv), _) => pv.at(face, corner, point).map_or_default(|n| {
							let mut n = DVec3::new(f64::from(n[0]), f64::from(n[1]), f64::from(n[2]));
							if let Some(rot) = &rotations {
								n = rot.get(point).map_or(n, |r: &DMat3| *r * n);
							}
							(normal_m * n).normalize_or_zero().as_vec3()
						}),
						(None, Some(smooth)) => {
							// Accumulated from the authored winding: inward
							// when that winding is mirrored.
							let n = smooth[point];
							if flip { -n } else { n }
						},
						(None, None) => Vec3::ZERO,
					};
					let color = (colors.is_some() || opacity.is_some()).then(|| {
						let c = colors
							.as_ref()
							.and_then(|c| c.at(face, corner, point))
							.unwrap_or(&[1.0; 3]);
						let o = opacity
							.as_ref()
							.and_then(|o| o.at(face, corner, point))
							.and_then(|o| o.first().copied())
							.unwrap_or(1.0);
						rgba(c, o)
					});
					let uv = |pv: &Option<Primvar>| {
						pv.as_ref()
							.and_then(|p| p.at(face, corner, point))
							.map(|v| Vec2::new(v[0], v[1]))
					};
					let position = self.geo.place(world_points[point]);
					slots[slot] = self.geo.vertex(position, normal, color, uv(&uv0), uv(&uv1));
				}
				ids[k] = slots[slot];
			}
			let material = face_materials
				.as_ref()
				.map_or(look.material, |m| m[f as usize]);
			let out = self.geo.target(Primitive::Triangles, material, mapped);
			if flip {
				out.extend([ids[0], ids[2], ids[1]]);
			} else {
				out.extend(ids);
			}
		}
		self.geo.stats.faces += faces;
		self.geo.stats.triangles += tris.len();
	}

	/// Emits triangles in local space: positions, normals (None: flat),
	/// indices counterclockwise outward.
	fn soup(
		&mut self,
		soup: &Soup,
		smooth: bool,
		world: DMat4,
		material: Option<usize>,
		flip: bool,
	) {
		if !self.room(soup.positions.len()) {
			return;
		}
		let linear = DMat3::from_mat4(world);
		let det = linear.determinant();
		let normal_m = if det == 0.0 {
			DMat3::ZERO
		} else {
			linear.inverse().transpose()
		};
		let flip = flip != (det < 0.0);
		let first = self.geo.positions.len() as u32;
		for (i, &p) in soup.positions.iter().enumerate() {
			let position = self.geo.place(world.transform_point3(p));
			let normal = if smooth {
				let n = normal_m * soup.normals.get(i).copied().unwrap_or(DVec3::ZERO);
				n.normalize_or_zero().as_vec3()
			} else {
				Vec3::ZERO
			};
			self.geo.vertex(position, normal, None, None, None);
		}
		let out = self.geo.target(Primitive::Triangles, material, false);
		for t in soup.indices.as_chunks::<3>().0 {
			let t = t.map(|i| first + i);
			out.extend(if flip { [t[0], t[2], t[1]] } else { t });
		}
		self.geo.stats.faces += soup.indices.len() / 3;
		self.geo.stats.triangles += soup.indices.len() / 3;
	}

	/// Cube, Sphere, Cylinder, Cone, Capsule (and `_1` variants), Plane.
	fn implicit(&mut self, ty: &str, index: &Index, path: &[Name], world: DMat4, levels: &[Level]) {
		let real = |s: &Self, name: &str, fallback: f64| s.real(index, name).unwrap_or(fallback);
		let axis = self.token(index, "axis").unwrap_or_else(|| "Z".into());
		let soup = match ty {
			"Cube" => shapes::cube(real(self, "size", 2.0)),
			"Sphere" => shapes::sphere(real(self, "radius", 1.0)),
			"Cylinder" => {
				let r = real(self, "radius", 1.0);
				shapes::cylinder(r, r, real(self, "height", 2.0), &axis)
			},
			"Cylinder_1" => shapes::cylinder(
				real(self, "radiusBottom", 1.0),
				real(self, "radiusTop", 1.0),
				real(self, "height", 2.0),
				&axis,
			),
			"Cone" => {
				shapes::cylinder(real(self, "radius", 1.0), 0.0, real(self, "height", 2.0), &axis)
			},
			"Capsule" => {
				let r = real(self, "radius", 0.5);
				shapes::capsule(r, r, real(self, "height", 1.0), &axis)
			},
			"Capsule_1" => shapes::capsule(
				real(self, "radiusBottom", 0.5),
				real(self, "radiusTop", 0.5),
				real(self, "height", 1.0),
				&axis,
			),
			_ => shapes::plane(real(self, "width", 2.0), real(self, "length", 2.0), &axis),
		};
		let one_sided = !self.boolean(index, "doubleSided").unwrap_or(false);
		let look = self.look(index, path, levels, one_sided);
		let left = self.token(index, "orientation").as_deref() == Some("leftHanded");
		self.soup(&soup, true, world, look.material, left);
	}

	/// A `TetMesh`: its surface faces (authored, else the faces no two
	/// tetrahedra share), flat shaded.
	fn tet_mesh(&mut self, index: &Index, path: &[Name], world: DMat4, levels: &[Level]) {
		let Some(points) = self.vectors(index, "points") else {
			return;
		};
		let n = points.len();
		let valid = |i: i32| usize::try_from(i).ok().filter(|&i| i < n).map(|i| i as u32);
		let mut indices = Vec::new();
		if let Some(surface) = self.ints(index, "surfaceFaceVertexIndices") {
			for t in surface.as_chunks::<3>().0 {
				if let [Some(a), Some(b), Some(c)] = t.map(valid) {
					indices.extend([a, b, c]);
				}
			}
		} else if let Some(tets) = self.ints(index, "tetVertexIndices") {
			let mut count: HashMap<[u32; 3], (u32, [u32; 3])> = HashMap::default();
			for t in tets.as_chunks::<4>().0 {
				let [Some(a), Some(b), Some(c), Some(d)] = t.map(valid) else {
					continue;
				};
				for (face, opposite) in [([b, c, d], a), ([a, d, c], b), ([a, b, d], c), ([a, c, b], d)]
				{
					// Wind each face away from the vertex opposite it.
					let [p, q, r] = face.map(|i| points[i as usize]);
					let outward = (q - p).cross(r - p).dot(p - points[opposite as usize]) >= 0.0;
					let face = if outward {
						face
					} else {
						[face[0], face[2], face[1]]
					};
					let mut key = face;
					key.sort_unstable();
					count
						.entry(key)
						.and_modify(|e| e.0 += 1)
						.or_insert((1, face));
				}
			}
			let mut faces: Vec<[u32; 3]> = count
				.into_values()
				.filter(|e| e.0 == 1)
				.map(|e| e.1)
				.collect();
			faces.sort_unstable();
			indices.extend_from_slice(faces.as_flattened());
		}
		let soup = Soup { positions: points, normals: Vec::new(), indices };
		let one_sided = !self.boolean(index, "doubleSided").unwrap_or(false);
		let look = self.look(index, path, levels, one_sided);
		let left = self.token(index, "orientation").as_deref() == Some("leftHanded");
		self.soup(&soup, false, world, look.material, left);
	}

	/// A `NurbsPatch` sampled into a smooth-shaded grid (trim curves are not
	/// applied).
	fn patch(&mut self, index: &Index, path: &[Name], world: DMat4, levels: &[Level]) {
		let Some(points) = self.vectors(index, "points") else {
			return;
		};
		let count = |s: &Self, name: &str| {
			s.ints(index, name)
				.and_then(|v| v.first().copied())
				.unwrap_or(0)
				.max(0) as usize
		};
		let (nu, nv) = (count(self, "uVertexCount"), count(self, "vVertexCount"));
		let (ou, ov) = (count(self, "uOrder"), count(self, "vOrder"));
		let (Some(uk), Some(vk)) = (self.doubles(index, "uKnots"), self.doubles(index, "vKnots"))
		else {
			self.skipped += 1;
			return;
		};
		let weights = self.doubles(index, "pointWeights");
		let patch = Patch {
			points:  &points,
			weights: weights.as_deref(),
			count:   [nu, nv],
			order:   [ou, ov],
			knots:   [&uk, &vk],
		};
		let Some((grid, [su, sv])) = shapes::nurbs_patch(&patch) else {
			self.skipped += 1;
			return;
		};
		let mut soup = Soup { positions: grid, normals: Vec::new(), indices: Vec::new() };
		for j in 0..sv - 1 {
			for i in 0..su - 1 {
				let a = (j * su + i) as u32;
				let b = a + su as u32;
				soup.indices.extend([a, a + 1, b + 1, a, b + 1, b]);
			}
		}
		let mut acc = vec![DVec3::ZERO; soup.positions.len()];
		for t in soup.indices.as_chunks::<3>().0 {
			let [a, b, c] = t.map(|i| soup.positions[i as usize]);
			let n = (b - a).cross(c - a);
			for &i in t {
				acc[i as usize] += n;
			}
		}
		soup.normals = acc;
		let one_sided = !self.boolean(index, "doubleSided").unwrap_or(false);
		let look = self.look(index, path, levels, one_sided);
		let left = self.token(index, "orientation").as_deref() == Some("leftHanded");
		self.soup(&soup, true, world, look.material, left);
	}

	/// `UsdGeomPoints`: one point each (widths are not drawn).
	fn points(&mut self, index: &Index, path: &[Name], world: DMat4, levels: &[Level]) {
		let Some(points) = self.vectors(index, "points") else {
			return;
		};
		if !self.room(points.len()) {
			return;
		}
		let look = self.look(index, path, levels, false);
		let colors = look
			.color
			.as_deref()
			.and_then(|n| self.primvar(index, n, 3, Interp::Constant));
		let opacity = look
			.opacity
			.as_deref()
			.and_then(|n| self.primvar(index, n, 1, Interp::Constant));
		for (i, &p) in points.iter().enumerate() {
			let color = (colors.is_some() || opacity.is_some()).then(|| {
				let c = colors
					.as_ref()
					.and_then(|c| c.at(0, i, i))
					.unwrap_or(&[1.0; 3]);
				let o = opacity
					.as_ref()
					.and_then(|o| o.at(0, i, i))
					.and_then(|o| o.first().copied());
				rgba(c, o.unwrap_or(1.0))
			});
			let position = self.geo.place(world.transform_point3(p));
			let v = self.geo.vertex(position, Vec3::ZERO, color, None, None);
			self
				.geo
				.target(Primitive::Points, look.material, false)
				.push(v);
		}
		self.geo.stats.points += points.len();
	}

	/// `BasisCurves` (linear, or cubic bezier/b-spline/Catmull-Rom sampled),
	/// `NurbsCurves` and `HermiteCurves` as line segments (widths are not
	/// drawn).
	fn curves(&mut self, ty: &str, index: &Index, path: &[Name], world: DMat4, levels: &[Level]) {
		let Some(points) = self.vectors(index, "points") else {
			return;
		};
		let counts = self
			.ints(index, "curveVertexCounts")
			.unwrap_or_else(|| vec![points.len() as i32]);
		let look = self.look(index, path, levels, false);
		let colors = look
			.color
			.as_deref()
			.and_then(|n| self.primvar(index, n, 3, Interp::Constant));
		let opacity = look
			.opacity
			.as_deref()
			.and_then(|n| self.primvar(index, n, 1, Interp::Constant));
		let cubic = self.token(index, "type").is_none_or(|t| t == "cubic");
		let wrap = self.token(index, "wrap").unwrap_or_default();
		let periodic = wrap == "periodic";
		let pinned = wrap == "pinned";
		let basis = match self.token(index, "basis").as_deref() {
			Some("bspline") => Basis::Bspline,
			Some("catmullRom") => Basis::CatmullRom,
			_ => Basis::Bezier,
		};
		let orders = self.ints(index, "order").unwrap_or_default();
		let knots = self.doubles(index, "knots").unwrap_or_default();
		let weights = self.doubles(index, "pointWeights");
		let tangents = self.vectors(index, "tangents").unwrap_or_default();
		let mut start = 0usize;
		let mut knot = 0usize;
		for (c, &count) in counts.iter().enumerate() {
			let Some(n) = usize::try_from(count)
				.ok()
				.filter(|&n| start + n <= points.len())
			else {
				self.skipped += 1;
				break;
			};
			let cv = &points[start..start + n];
			let line = match ty {
				"NurbsCurves" => {
					let order = orders.get(c).copied().unwrap_or(4).max(0) as usize;
					let ks = knots.get(knot..knot + n + order).unwrap_or(&[]);
					knot += n + order;
					let ws = weights.as_ref().and_then(|w| w.get(start..start + n));
					shapes::nurbs_curve(cv, ws, order, ks)
				},
				"HermiteCurves" => shapes::hermite(cv, tangents.get(start..start + n).unwrap_or(&[])),
				_ if cubic && n >= 4 => shapes::cubic(cv, basis, periodic, pinned),
				_ => {
					let mut line = cv.to_vec();
					if periodic && n > 2 {
						line.push(cv[0]);
					}
					line
				},
			};
			let first_cv = start;
			start += n;
			if line.len() < 2 || !self.room(line.len()) {
				continue;
			}
			let last = line.len() - 1;
			let mut prev = None;
			for (k, &p) in line.iter().enumerate() {
				let cv_index = first_cv + (k * n.saturating_sub(1) + last / 2) / last.max(1);
				let color = (colors.is_some() || opacity.is_some()).then(|| {
					let col = colors
						.as_ref()
						.and_then(|x| x.at(c, cv_index, cv_index))
						.unwrap_or(&[1.0; 3]);
					let o = opacity
						.as_ref()
						.and_then(|x| x.at(c, cv_index, cv_index))
						.and_then(|o| o.first().copied());
					rgba(col, o.unwrap_or(1.0))
				});
				let position = self.geo.place(world.transform_point3(p));
				let v = self.geo.vertex(position, Vec3::ZERO, color, None, None);
				if let Some(prev) = prev {
					self
						.geo
						.target(Primitive::Lines, look.material, false)
						.extend([prev, v]);
					self.geo.stats.lines += 1;
				}
				prev = Some(v);
			}
		}
	}

	/// A `PointInstancer`: each prototype drawn once in its own space, then
	/// copied per instance (position, orientation, scale; `invisibleIds`
	/// and `inactiveIds` left out).
	fn instancer(&mut self, index: &Index, path: &[Name], ctx: &Ctx) {
		// Visiting an ancestor can draw a stand-in before reaching this
		// instancer. Only an actual second expansion is a cycle.
		if std::iter::successors(ctx.instancer, |(_, c)| c.instancer)
			.any(|(active, _)| active == path)
		{
			self.skipped += 1;
			return;
		}
		let prototypes: Vec<Vec<Name>> = self
			.stage
			.targets(index, "prototypes", false)
			.into_iter()
			.map(|t| t.prim)
			.collect();
		let Some(proto_indices) = self.ints(index, "protoIndices") else {
			return;
		};
		let positions = self.doubles(index, "positions").unwrap_or_default();
		let orientations = self
			.doubles(index, "orientations")
			.or_else(|| self.doubles(index, "orientationsf"))
			.unwrap_or_default();
		let scales = self.doubles(index, "scales").unwrap_or_default();
		let ids = self.stage.attr(index, "ids").and_then(|a| match &*a.value {
			Value::Int64s(v) => Some(v.clone()),
			v => v.ints().map(|i| i.iter().map(|&x| i64::from(x)).collect()),
		});
		let mut hidden: HashSet<i64> = self
			.stage
			.attr(index, "invisibleIds")
			.and_then(|a| match &*a.value {
				Value::Int64s(v) => Some(v.clone()),
				v => v.ints().map(|i| i.iter().map(|&x| i64::from(x)).collect()),
			})
			.unwrap_or_default()
			.into_iter()
			.collect();
		let mut inactive = Vec::new();
		for o in index.opinions.iter().rev() {
			if let Some(Value::IntOp(op)) =
				super::layer::field(&self.stage.spec(o.layer, o.spec).fields, "inactiveIds")
			{
				op.apply(&mut inactive, |a, b| a == b);
			}
		}
		hidden.extend(inactive);
		let mut pieces: Vec<Option<Option<Piece>>> = (0..prototypes.len()).map(|_| None).collect();
		for (i, &proto) in proto_indices.iter().enumerate() {
			let id = ids
				.as_ref()
				.and_then(|ids| ids.get(i).copied())
				.unwrap_or(i as i64);
			if hidden.contains(&id) {
				continue;
			}
			let Some(p) = usize::try_from(proto)
				.ok()
				.filter(|&p| p < prototypes.len())
			else {
				self.skipped += 1;
				continue;
			};
			if pieces[p].is_none() {
				let piece = self.prototype(&prototypes[p], path, ctx);
				pieces[p] = Some(piece);
			}
			let Some(Some(piece)) = &pieces[p] else {
				continue;
			};
			if !self.room(piece.positions.len()) {
				break;
			}
			let t = positions
				.get(3 * i..3 * i + 3)
				.map_or(DVec3::ZERO, |v| DVec3::new(v[0], v[1], v[2]));
			let q = orientations
				.get(4 * i..4 * i + 4)
				.map(|v| DQuat::from_xyzw(v[0], v[1], v[2], v[3]))
				.filter(|q| q.length_squared() > 0.0)
				.map_or(DQuat::IDENTITY, DQuat::normalize);
			let s = scales
				.get(3 * i..3 * i + 3)
				.map_or(DVec3::ONE, |v| DVec3::new(v[0], v[1], v[2]));
			let m = ctx.world * DMat4::from_scale_rotation_translation(s, q, t);
			self.geo.append(piece, m);
		}
	}

	/// Draws the prototype at `path` (its own transform included, its
	/// ancestors' not) into a separate piece.
	fn prototype(&mut self, path: &[Name], instancer: &[Name], ctx: &Ctx) -> Option<Piece> {
		if ctx.depth >= MAX_DEPTH
			|| std::iter::successors(ctx.instancer, |(_, c)| c.instancer).count()
				>= MAX_PROTOTYPE_DEPTH
		{
			self.skipped += 1;
			return None;
		}
		let index = self.stage.prim_at(path)?;
		let saved_geo = std::mem::replace(&mut self.geo, Geo::new(Some(DVec3::ZERO)));
		let saved_root = std::mem::replace(&mut self.root, DMat4::IDENTITY);
		let mut levels = self.levels_of(path.split_last().map_or_default(|(_, p)| p));
		let proto = Ctx { world: DMat4::IDENTITY, instancer: Some((instancer, ctx)), ..ctx.clone() };
		let mut walk_path = path.to_vec();
		self.visit(&index, &mut walk_path, &proto, false, true, &mut levels);
		self.root = saved_root;
		let geo = std::mem::replace(&mut self.geo, saved_geo);
		Some(geo.finish())
	}
}
