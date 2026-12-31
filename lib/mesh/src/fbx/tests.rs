use std::fmt::Write;

use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_math::{DMat3, DVec3, Vec2, Vec3};

use super::*;
use crate::{AlphaMode, Format, MapSource, Slot, Wrap, parse as parse_any};

/// A property value of a fixture node.
#[derive(Clone)]
enum P {
	/// `L`.
	I(i64),
	/// `I`.
	I32(i32),
	/// `Y`.
	Y(i16),
	/// `C`.
	C(bool),
	/// `Z` (an unsigned byte).
	Z(u8),
	/// `D`.
	F(f64),
	/// `F`.
	F32(f32),
	/// `S`.
	S(String),
	/// An object name: `name\0\x01Class` (binary), `Class::name` (ASCII).
	Name(&'static str, String),
	/// `R` (ASCII: base64).
	R(Vec<u8>),
	/// `d` array.
	Ad(Vec<f64>),
	/// `f` array.
	Af(Vec<f32>),
	/// `i` array.
	Ai(Vec<i32>),
	/// `l` array.
	Al(Vec<i64>),
	/// `b` array.
	Ab(Vec<bool>),
	/// `c` array (bytes).
	Ac(Vec<u8>),
}

/// A fixture node.
#[derive(Clone)]
struct N {
	name:  &'static str,
	props: Vec<P>,
	kids:  Vec<Self>,
}

fn n(name: &'static str, props: Vec<P>, kids: Vec<N>) -> N {
	N { name, props, kids }
}

fn s(v: &str) -> P {
	P::S(v.to_owned())
}

/// A `P` property.
fn prop(name: &str, ty: &str, values: Vec<P>) -> N {
	let mut props = vec![s(name), s(ty), s(""), s("A")];
	props.extend(values);
	n("P", props, vec![])
}

fn vec3(name: &str, v: impl Into<DVec3>) -> N {
	prop(name, "Vector3D", v.into().to_array().iter().map(|&x| P::F(x)).collect())
}

fn num(name: &str, v: f64) -> N {
	prop(name, "double", vec![P::F(v)])
}

fn int(name: &str, v: i32) -> N {
	prop(name, "int", vec![P::I32(v)])
}

fn props(list: Vec<N>) -> N {
	n("Properties70", vec![], list)
}

/// An FBX 7 object.
fn obj(kind: &'static str, id: i64, name: &str, class: &str, kids: Vec<N>) -> N {
	n(kind, vec![P::I(id), P::Name(kind, name.to_owned()), s(class)], kids)
}

fn model(id: i64, name: &str, list: Vec<N>) -> N {
	obj("Model", id, name, "Mesh", vec![props(list)])
}

fn geometry(id: i64, vertices: Vec<f64>, pvi: Vec<i32>, extra: Vec<N>) -> N {
	let mut kids = vec![
		n("Vertices", vec![P::Ad(vertices)], vec![]),
		n("PolygonVertexIndex", vec![P::Ai(pvi)], vec![]),
	];
	kids.extend(extra);
	obj("Geometry", id, "geo", "Mesh", kids)
}

/// A layer element of `kind` with its mapping, reference and arrays.
fn layer(kind: &'static str, mapping: &str, reference: &str, arrays: Vec<N>) -> N {
	let mut kids = vec![
		n("Version", vec![P::I32(101)], vec![]),
		n("MappingInformationType", vec![s(mapping)], vec![]),
		n("ReferenceInformationType", vec![s(reference)], vec![]),
	];
	kids.extend(arrays);
	n(kind, vec![P::I32(0)], kids)
}

fn floats(name: &'static str, v: &[f64]) -> N {
	n(name, vec![P::Ad(v.to_vec())], vec![])
}

fn ints(name: &'static str, v: &[i32]) -> N {
	n(name, vec![P::Ai(v.to_vec())], vec![])
}

fn oo(src: i64, dst: i64) -> N {
	n("C", vec![s("OO"), P::I(src), P::I(dst)], vec![])
}

fn op(src: i64, dst: i64, property: &str) -> N {
	n("C", vec![s("OP"), P::I(src), P::I(dst), s(property)], vec![])
}

/// A whole file: header, optional settings, objects and connections.
fn file(settings: Vec<N>, objects: Vec<N>, connections: Vec<N>) -> Vec<N> {
	let mut nodes =
		vec![n("FBXHeaderExtension", vec![], vec![n("FBXVersion", vec![P::I32(7400)], vec![])])];
	if !settings.is_empty() {
		nodes.push(n("GlobalSettings", vec![], vec![props(settings)]));
	}
	nodes.push(n("Objects", vec![], objects));
	nodes.push(n("Connections", vec![], connections));
	nodes
}

/// The FBX bytes of `nodes`, binary of `version` (arrays zlib-compressed
/// when `compress`), little endian.
fn binary(nodes: &[N], version: u32, compress: bool) -> Vec<u8> {
	Writer { wide: version >= 7500, compress, big: false }.file(nodes, version)
}

/// How [`binary`] encodes.
#[derive(Clone, Copy)]
struct Writer {
	/// 64-bit record headers.
	wide:     bool,
	/// zlib arrays.
	compress: bool,
	/// Big endian numbers.
	big:      bool,
}

/// A number's bytes in either order.
trait Num: Copy {
	fn le(self) -> Vec<u8>;
	fn be(self) -> Vec<u8>;
}

macro_rules! num {
	($($t:ty),*) => {$(
		impl Num for $t {
			fn le(self) -> Vec<u8> {
				self.to_le_bytes().to_vec()
			}

			fn be(self) -> Vec<u8> {
				self.to_be_bytes().to_vec()
			}
		}
	)*};
}

num!(i16, i32, i64, u32, u64, f32, f64);

impl Writer {
	fn num(self, v: impl Num) -> Vec<u8> {
		if self.big { v.be() } else { v.le() }
	}

	fn file(self, nodes: &[N], version: u32) -> Vec<u8> {
		let mut out = b"Kaydara FBX Binary  \0\x1a".to_vec();
		out.push(u8::from(self.big));
		out.extend(self.num(version));
		for node in nodes {
			self.node(&mut out, node);
		}
		out.extend(vec![0; if self.wide { 25 } else { 13 }]);
		// A footer, ignored.
		out.extend([0xfa, 0xbc, 0xab, 0x09, 0xd0, 0xc8, 0xd4, 0x66]);
		out.extend(self.num(version));
		out.extend([0; 16]);
		out
	}

	fn node(self, out: &mut Vec<u8>, node: &N) {
		let head = if self.wide { 25 } else { 13 };
		let start = out.len();
		out.extend(vec![0; head]);
		out.extend(node.name.as_bytes());
		let props = out.len();
		for p in &node.props {
			self.encode(out, p);
		}
		let props_len = out.len() - props;
		for kid in &node.kids {
			self.node(out, kid);
		}
		if !node.kids.is_empty() {
			out.extend(vec![0; head]);
		}
		let fields = [out.len() as u64, node.props.len() as u64, props_len as u64];
		for (k, &f) in fields.iter().enumerate() {
			let bytes = if self.wide {
				self.num(f)
			} else {
				self.num(f as u32)
			};
			out[start + k * bytes.len()..start + (k + 1) * bytes.len()].copy_from_slice(&bytes);
		}
		out[start + head - 1] = node.name.len() as u8;
	}

	fn encode(self, out: &mut Vec<u8>, p: &P) {
		let string = |out: &mut Vec<u8>, code: u8, bytes: &[u8]| {
			out.push(code);
			out.extend(self.num(bytes.len() as u32));
			out.extend(bytes);
		};
		let array = |out: &mut Vec<u8>, code: u8, count: usize, data: Vec<u8>| {
			out.push(code);
			out.extend(self.num(count as u32));
			let data = if self.compress {
				miniz_oxide::deflate::compress_to_vec_zlib(&data, 6)
			} else {
				data
			};
			out.extend(self.num(u32::from(self.compress)));
			out.extend(self.num(data.len() as u32));
			out.extend(data);
		};
		let scalar = |out: &mut Vec<u8>, code: u8, bytes: Vec<u8>| {
			out.push(code);
			out.extend(bytes);
		};
		match p {
			P::I(v) => scalar(out, b'L', self.num(*v)),
			P::I32(v) => scalar(out, b'I', self.num(*v)),
			P::Y(v) => scalar(out, b'Y', self.num(*v)),
			P::C(v) => out.extend([b'C', u8::from(*v)]),
			P::Z(v) => out.extend([b'Z', *v]),
			P::F(v) => scalar(out, b'D', self.num(*v)),
			P::F32(v) => scalar(out, b'F', self.num(*v)),
			P::S(v) => string(out, b'S', v.as_bytes()),
			P::Name(class, name) => string(out, b'S', format!("{name}\0\x01{class}").as_bytes()),
			P::R(v) => string(out, b'R', v),
			P::Ad(v) => array(out, b'd', v.len(), v.iter().flat_map(|&x| self.num(x)).collect()),
			P::Af(v) => array(out, b'f', v.len(), v.iter().flat_map(|&x| self.num(x)).collect()),
			P::Ai(v) => array(out, b'i', v.len(), v.iter().flat_map(|&x| self.num(x)).collect()),
			P::Al(v) => array(out, b'l', v.len(), v.iter().flat_map(|&x| self.num(x)).collect()),
			P::Ab(v) => array(out, b'b', v.len(), v.iter().map(|&b| u8::from(b)).collect()),
			P::Ac(v) => array(out, b'c', v.len(), v.clone()),
		}
	}
}

/// The ASCII FBX 7 text of `nodes`.
fn ascii(nodes: &[N]) -> String {
	let mut out = String::from("; FBX 7.4.0 project file\n; a comment\n\n");
	for node in nodes {
		render(&mut out, node, 0);
	}
	out
}

fn render(out: &mut String, node: &N, depth: usize) {
	let tabs = "\t".repeat(depth);
	let values: Vec<String> = node.props.iter().map(|p| value_text(p, &tabs)).collect();
	write!(out, "{tabs}{}: {}", node.name, values.join(", ")).unwrap();
	if node.kids.is_empty() {
		out.push('\n');
		return;
	}
	out.push_str(" {\n");
	for kid in &node.kids {
		render(out, kid, depth + 1);
	}
	writeln!(out, "{tabs}}}").unwrap();
}

fn value_text(p: &P, tabs: &str) -> String {
	let list = |v: Vec<String>| format!("*{} {{\n{tabs}\ta: {}\n{tabs}}}", v.len(), v.join(","));
	match p {
		P::I(v) => v.to_string(),
		P::I32(v) => v.to_string(),
		P::Y(v) => v.to_string(),
		P::C(v) => u8::from(*v).to_string(),
		P::Z(v) => v.to_string(),
		P::F(v) => format!("{v:?}"),
		P::F32(v) => format!("{v:?}"),
		P::S(v) => format!("\"{v}\""),
		P::Name(class, name) => format!("\"{class}::{name}\""),
		P::R(v) => format!("\"{}\"", STANDARD.encode(v)),
		P::Ad(v) => list(v.iter().map(|x| format!("{x:?}")).collect()),
		P::Af(v) => list(v.iter().map(|x| format!("{x:?}")).collect()),
		P::Ai(v) => list(v.iter().map(ToString::to_string).collect()),
		P::Al(v) => list(v.iter().map(ToString::to_string).collect()),
		P::Ab(v) => list(v.iter().map(|&b| u8::from(b).to_string()).collect()),
		P::Ac(v) => list(v.iter().map(ToString::to_string).collect()),
	}
}

fn parse_bytes(bytes: &[u8]) -> Result<Mesh, Error> {
	parse_any(Format::Fbx, bytes, Input::Complete, &Files::default())
}

/// `nodes` parsed as 32-bit binary, 64-bit compressed binary, big endian
/// binary and ASCII; all must agree.
#[track_caller]
fn load(nodes: &[N]) -> Mesh {
	let big = Writer { wide: true, compress: true, big: true }.file(nodes, 7500);
	let encodings =
		[binary(nodes, 7400, false), binary(nodes, 7700, true), big, ascii(nodes).into_bytes()];
	let meshes: Vec<Mesh> = encodings.iter().map(|b| parse_bytes(b).unwrap()).collect();
	for other in &meshes[1..] {
		let m = &meshes[0];
		assert_eq!(m.indices, other.indices);
		assert_eq!(m.parts, other.parts);
		assert_eq!(m.positions.len(), other.positions.len());
		for (a, b) in m.positions.iter().zip(&other.positions) {
			assert_near(*a, *b);
		}
		assert_eq!(m.uvs, other.uvs);
		assert_eq!(m.colors, other.colors);
		assert_eq!(m.materials, other.materials);
		assert_eq!(m.stats, other.stats);
	}
	meshes.into_iter().next().unwrap()
}

#[track_caller]
fn assert_near(a: impl Into<Vec3>, b: impl Into<Vec3>) {
	let (a, b) = (a.into(), b.into());
	assert!(
		a.to_array()
			.iter()
			.zip(b.to_array())
			.all(|(x, y)| (x - y).abs() < 1e-4),
		"{a:?} vs {b:?}"
	);
}

/// The vertices at `p`.
fn at(mesh: &Mesh, p: impl Into<Vec3>) -> Vec<usize> {
	let p = p.into();
	(0..mesh.positions.len())
		.filter(|&i| {
			mesh.positions[i]
				.to_array()
				.iter()
				.zip(p.to_array())
				.all(|(a, b)| (a - b).abs() < 1e-4)
		})
		.collect()
}

/// The one vertex at `p`.
#[track_caller]
fn one(mesh: &Mesh, p: impl Into<Vec3>) -> usize {
	let p = p.into();
	let found = at(mesh, p);
	assert_eq!(found.len(), 1, "vertices at {p:?}: {found:?} in {:?}", mesh.positions);
	found[0]
}

/// The winding normal of triangle `t`.
fn winding(mesh: &Mesh, t: usize) -> DVec3 {
	let [a, b, c] = [0, 1, 2].map(|k| DVec3::from(mesh.positions[mesh.indices[t * 3 + k] as usize]));
	(b - a).cross(c - a)
}

/// One model (id 1) holding `geo` (id 2) at the root.
fn single(geo: N) -> Vec<N> {
	file(vec![], vec![model(1, "m", vec![]), geo], vec![oo(1, 0), oo(2, 1)])
}

const TRIANGLE: [f64; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];

#[test]
fn missing_control_points_do_not_affect_the_remaining_normals() {
	let mesh = load(&single(geometry(2, TRIANGLE.to_vec(), vec![0, 1, i32::MIN, 0, 1, -3], vec![])));
	assert_eq!((mesh.stats.skipped, mesh.stats.triangles), (1, 1));
	assert_eq!(mesh.normals, [Vec3::Z; 3]);
}

#[test]
fn quad_and_triangle() {
	let vertices = vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 2.0, 0.0, 0.0];
	let mesh = load(&single(geometry(2, vertices, vec![0, 1, 2, -4, 1, 4, -3], vec![])));
	assert_eq!(mesh.stats.faces, 2);
	assert_eq!(mesh.stats.triangles, 3);
	assert_eq!(mesh.stats.skipped, 0);
	assert_eq!(mesh.positions.len(), 5);
	assert_eq!(mesh.parts.len(), 1);
	assert!(!mesh.parts[0].mapped);
	for t in 0..3 {
		assert!(winding(&mesh, t).z > 0.0);
	}
	for n in &mesh.normals {
		assert_near(*n, [0.0, 0.0, 1.0]);
	}
}

#[test]
fn concave_ngon_is_ear_clipped() {
	let l = vec![
		0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 2.0, 1.0, 0.0, 1.0, 1.0, 0.0, 1.0, 2.0, 0.0, 0.0, 2.0, 0.0,
	];
	let mesh = load(&single(geometry(2, l, vec![0, 1, 2, 3, 4, -6], vec![])));
	assert_eq!(mesh.stats.triangles, 4);
	let area: f64 = (0..4).map(|t| winding(&mesh, t).z / 2.0).sum();
	assert!((area - 3.0).abs() < 1e-6, "{area}");
}

#[test]
fn lines_and_points_from_short_polygons_and_loose_meshes() {
	let mesh = load(&single(geometry(2, TRIANGLE.to_vec(), vec![0, -2, -3], vec![])));
	assert_eq!((mesh.stats.lines, mesh.stats.points), (1, 1));
	let points = geometry(2, TRIANGLE.to_vec(), vec![], vec![]);
	let mesh = load(&single(points));
	assert_eq!(mesh.stats.points, 3);
	assert_eq!(mesh.parts[0].primitive, Primitive::Points);
}

/// A triangle whose corners name control points 1, 2, 0 (so corner and
/// control point orders differ), with `element` as its only layer.
fn mapped(element: N) -> Mesh {
	load(&single(geometry(2, TRIANGLE.to_vec(), vec![1, 2, -1], vec![element])))
}

/// Control point positions of [`TRIANGLE`].
const CP: [Vec3; 3] =
	[Vec3::new(0.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), Vec3::new(0.0, 1.0, 0.0)];

#[test]
fn uv_mappings_and_references() {
	let uv = |mapping: &str, reference: &str, values: &[f64], index: &[i32]| {
		let mut arrays = vec![floats("UV", values)];
		if !index.is_empty() {
			arrays.push(ints("UVIndex", index));
		}
		let mesh = mapped(layer("LayerElementUV", mapping, reference, arrays));
		let uvs = mesh.uvs.clone().unwrap();
		assert!(mesh.parts[0].mapped);
		CP.map(|p| uvs[one(&mesh, p)])
	};
	// Corners 0, 1, 2 sit on control points 1, 2, 0.
	let corner = [0.1, 0.0, 0.2, 0.0, 0.3, 0.0];
	assert_eq!(uv("ByPolygonVertex", "Direct", &corner, &[]), [
		Vec2::new(0.3, 0.0),
		Vec2::new(0.1, 0.0),
		Vec2::new(0.2, 0.0)
	]);
	assert_eq!(uv("ByPolygonVertex", "IndexToDirect", &[0.5, 0.5, 0.7, 0.7], &[1, 0, 1]), [
		Vec2::new(0.7, 0.7),
		Vec2::new(0.7, 0.7),
		Vec2::new(0.5, 0.5)
	]);
	assert_eq!(uv("ByVertice", "Direct", &corner, &[]), [
		Vec2::new(0.1, 0.0),
		Vec2::new(0.2, 0.0),
		Vec2::new(0.3, 0.0)
	]);
	assert_eq!(uv("ByVertex", "IndexToDirect", &[0.9, 0.9, 0.4, 0.4], &[1, 0, 0]), [
		Vec2::new(0.4, 0.4),
		Vec2::new(0.9, 0.9),
		Vec2::new(0.9, 0.9)
	]);
	assert_eq!(uv("ByPolygon", "Direct", &[0.6, 0.6], &[]), [Vec2::new(0.6, 0.6); 3]);
	assert_eq!(
		uv("AllSame", "IndexToDirect", &[0.0, 0.0, 0.8, 0.8], &[1]),
		[Vec2::new(0.8, 0.8); 3]
	);
	// An index that names no value leaves the corner at the origin.
	assert_eq!(uv("ByPolygonVertex", "IndexToDirect", &[0.5, 0.5], &[0, -1, 7]), [
		Vec2::new(0.0, 0.0),
		Vec2::new(0.5, 0.5),
		Vec2::new(0.0, 0.0)
	]);
}

#[test]
fn uv_by_edge_follows_the_edges_array() {
	// Edges listed in reverse corner order: edge 0 starts at corner 2.
	let mut element = layer("LayerElementUV", "ByEdge", "Direct", vec![floats("UV", &[
		0.1, 0.1, 0.2, 0.2, 0.3, 0.3,
	])]);
	element.kids.push(n("Name", vec![s("map1")], vec![]));
	let geo =
		geometry(2, TRIANGLE.to_vec(), vec![1, 2, -1], vec![element, ints("Edges", &[2, 1, 0])]);
	let mesh = load(&single(geo));
	let uvs = mesh.uvs.clone().unwrap();
	// Corner 0 (control point 1) starts edge 2, corner 2 (point 0) edge 0.
	assert_eq!(uvs[one(&mesh, CP[1])], Vec2::new(0.3, 0.3));
	assert_eq!(uvs[one(&mesh, CP[0])], Vec2::new(0.1, 0.1));
}

#[test]
fn normal_mappings_and_references() {
	let normals = |mapping: &str, reference: &str, values: &[f64], index: &[i32]| {
		let mut arrays = vec![floats("Normals", values)];
		if !index.is_empty() {
			arrays.push(ints("NormalsIndex", index));
		}
		let mesh = mapped(layer("LayerElementNormal", mapping, reference, arrays));
		CP.map(|p| mesh.normals[one(&mesh, p)])
	};
	let x = Vec3::new(1.0, 0.0, 0.0);
	let y = Vec3::new(0.0, 1.0, 0.0);
	let z = Vec3::new(0.0, 0.0, 1.0);
	assert_eq!(
		normals("ByPolygonVertex", "Direct", &[1.0, 0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 1.0], &[]),
		[z, x, y]
	);
	assert_eq!(
		normals("ByVertice", "IndexToDirect", &[0.0, 0.0, 1.0, 1.0, 0.0, 0.0], &[1, 0, 0]),
		[x, z, z]
	);
	assert_eq!(normals("ByPolygon", "Direct", &[0.0, 1.0, 0.0], &[]), [Vec3::Y; 3]);
	assert_eq!(normals("AllSame", "Direct", &[0.0, 0.0, 3.0], &[]), [Vec3::Z; 3]);
}

#[test]
fn color_mappings_and_references() {
	let colors = |mapping: &str, reference: &str, values: &[f64], index: &[i32]| {
		let mut arrays = vec![floats("Colors", values)];
		if !index.is_empty() {
			arrays.push(ints("ColorIndex", index));
		}
		let mesh = mapped(layer("LayerElementColor", mapping, reference, arrays));
		let colors = mesh.colors.clone().unwrap();
		CP.map(|p| colors[one(&mesh, p)].0)
	};
	let red = [1.0, 0.0, 0.0, 1.0];
	let half = [0.5, 0.5, 0.5, 0.5];
	let both: Vec<f64> = red.iter().chain(&half).copied().collect();
	assert_eq!(colors("ByPolygonVertex", "IndexToDirect", &both, &[0, 1, 0]), [
		[255, 0, 0, 255],
		[255, 0, 0, 255],
		[128; 4]
	]);
	assert_eq!(colors("ByVertice", "Direct", &[both, red.to_vec()].concat(), &[]), [
		[255, 0, 0, 255],
		[128; 4],
		[255, 0, 0, 255]
	]);
	assert_eq!(colors("AllSame", "Direct", &half, &[]), [[128; 4]; 3]);
}

/// Two quads folded 90° along the edge x = 1 (control points 1 and 2).
fn fold(extra: Vec<N>) -> Mesh {
	let vertices = vec![
		0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, // flat quad
		1.0, 0.0, -1.0, 1.0, 1.0, -1.0, // the folded one
	];
	load(&single(geometry(2, vertices, vec![0, 1, 2, -4, 1, 4, 5, -3], extra)))
}

#[test]
fn smoothing_groups_and_hard_edges_split_normals() {
	// No smoothing information: smooth at every control point.
	assert_eq!(fold(vec![]).positions.len(), 6);
	let groups = |masks: &[i32]| {
		fold(vec![layer("LayerElementSmoothing", "ByPolygon", "Direct", vec![ints(
			"Smoothing",
			masks,
		)])])
	};
	assert_eq!(groups(&[1, 1]).positions.len(), 6);
	assert_eq!(groups(&[3, 2]).positions.len(), 6);
	let hard = groups(&[1, 2]);
	assert_eq!(hard.positions.len(), 8);
	// Mask 0 shades flat: the flat quad keeps its face normal.
	let flat = groups(&[0, 1]);
	assert_near(flat.normals[at(&flat, [0.0, 0.0, 0.0])[0]], [0.0, 0.0, 1.0]);

	// By edge: the shared edge (from corner 1, edge 1) hard or soft.
	let edges = |shared: i32| {
		fold(vec![
			layer("LayerElementSmoothing", "ByEdge", "Direct", vec![ints("Smoothing", &[
				1, shared, 1, 1, 1, 1, 1,
			])]),
			ints("Edges", &[0, 1, 2, 3, 4, 5, 6]),
		])
	};
	let soft = edges(1);
	assert_eq!(soft.positions.len(), 6);
	let n = soft.normals[one(&soft, [1.0, 0.0, 0.0])];
	assert_near(n, [std::f32::consts::FRAC_1_SQRT_2, 0.0, std::f32::consts::FRAC_1_SQRT_2]);
	let hard = edges(0);
	assert_eq!(hard.positions.len(), 8);
	for i in at(&hard, [1.0, 0.0, 0.0]) {
		let n = hard.normals[i];
		assert!(n == Vec3::Z || n == Vec3::X, "{n:?}");
	}
}

#[test]
fn holes_are_not_drawn() {
	let hole = layer("LayerElementHole", "ByPolygon", "Direct", vec![n(
		"Hole",
		vec![P::Ab(vec![false, true])],
		vec![],
	)]);
	let mesh = fold(vec![hole]);
	assert_eq!(mesh.stats.triangles, 2);
}

#[test]
fn every_property_type_reads() {
	let geo = obj("Geometry", 2, "geo", "Mesh", vec![
		n("Vertices", vec![P::Af(TRIANGLE.iter().map(|&v| v as f32).collect())], vec![]),
		n("PolygonVertexIndex", vec![P::Al(vec![0, 1, -3])], vec![]),
		n("Misc", vec![P::Y(-2), P::C(true), P::Z(7), P::F32(1.5), P::R(vec![1, 2, 3])], vec![]),
		n("Thumbnail", vec![P::Ac(vec![1, 2, 3, 4])], vec![]),
	]);
	let mesh = load(&single(geo));
	assert_eq!(mesh.stats.triangles, 1);
	assert_eq!(mesh.stats.skipped, 0);
}

/// One model with the transform properties `list` holding a triangle;
/// where its corner at local `p` lands.
fn placed(list: Vec<N>, p: impl Into<DVec3>) -> Vec3 {
	let p = p.into();
	let vertices = vec![p.x, p.y, p.z, p.x + 0.25, p.y, p.z, p.x, p.y + 0.25, p.z];
	let nodes =
		file(vec![], vec![model(1, "m", list), geometry(2, vertices, vec![0, 1, -3], vec![])], vec![
			oo(1, 0),
			oo(2, 1),
		]);
	let mesh = load(&nodes);
	let first = mesh.indices[0] as usize;
	mesh.positions[first]
}

#[test]
fn rotation_orders_match_their_matrices() {
	let x = DVec3::X;
	assert!(
		(transform::euler(DVec3::new(90.0, 90.0, 0.0), 0) * x - DVec3::new(0.0, 0.0, -1.0)).length()
			< 1e-9
	);
	assert!((transform::euler(DVec3::new(90.0, 90.0, 0.0), 5) * x - DVec3::Y).length() < 1e-9);
	let r = DVec3::new(30.0, 45.0, 60.0);
	let (rx, ry, rz) = (
		DMat3::from_rotation_x(30f64.to_radians()),
		DMat3::from_rotation_y(45f64.to_radians()),
		DMat3::from_rotation_z(60f64.to_radians()),
	);
	for (order, expected) in [
		(0, rz * ry * rx),
		(1, ry * rz * rx),
		(2, rx * rz * ry),
		(3, rz * rx * ry),
		(4, ry * rx * rz),
		(5, rx * ry * rz),
		(6, rz * ry * rx),
	] {
		assert!(transform::euler(r, order).abs_diff_eq(expected, 1e-12), "order {order}");
	}
	// RotationOrder applies to the Lcl Rotation of a model.
	let zyx = vec![
		vec3("Lcl Rotation", [90.0, 90.0, 0.0]),
		int("RotationOrder", 5),
		int("RotationActive", 1),
	];
	assert_near(placed(zyx, [1.0, 0.0, 0.0]), [0.0, 1.0, 0.0]);
}

#[test]
fn pivots_offsets_and_pre_post_rotation() {
	// Rotation about the rotation pivot.
	let pivot = vec![vec3("Lcl Rotation", [0.0, 0.0, 90.0]), vec3("RotationPivot", [1.0, 0.0, 0.0])];
	assert_near(placed(pivot, [2.0, 0.0, 0.0]), [1.0, 1.0, 0.0]);
	// Scaling about the scaling pivot, then the offsets.
	let scaling = vec![
		vec3("Lcl Scaling", [2.0, 2.0, 2.0]),
		vec3("ScalingPivot", [1.0, 0.0, 0.0]),
		vec3("ScalingOffset", [0.0, 0.0, 1.0]),
		vec3("RotationOffset", [0.0, 1.0, 0.0]),
		vec3("Lcl Translation", [10.0, 0.0, 0.0]),
	];
	assert_near(placed(scaling, [2.0, 0.0, 0.0]), [13.0, 1.0, 1.0]);
	// Pre-rotation before the rotation, post-rotation inverted after it;
	// both ignored when RotationActive is off or the rotation space is for
	// limits only.
	let pre = |extra: Vec<N>| {
		let mut list =
			vec![vec3("PreRotation", [0.0, 0.0, 90.0]), vec3("Lcl Rotation", [90.0, 0.0, 0.0])];
		list.extend(extra);
		list
	};
	assert_near(placed(pre(vec![int("RotationActive", 1)]), [1.0, 0.0, 0.0]), [0.0, 1.0, 0.0]);
	assert_near(placed(pre(vec![]), [0.0, 1.0, 0.0]), [0.0, 0.0, 1.0]);
	assert_near(placed(pre(vec![int("RotationActive", 0)]), [1.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
	let limits = vec![int("RotationActive", 1), int("RotationSpaceForLimitOnly", 1)];
	assert_near(placed(pre(limits), [1.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
	let post = vec![vec3("PostRotation", [0.0, 0.0, 90.0]), int("RotationActive", 1)];
	assert_near(placed(post, [1.0, 0.0, 0.0]), [0.0, -1.0, 0.0]);
}

#[test]
fn inherit_types_compose_parent_scale() {
	// Parent scaled (2, 1, 1); the child rotated 90° about Z.
	let child = |inherit: i32, p: DVec3| {
		let vertices = vec![p.x, p.y, p.z, p.x + 0.25, p.y, p.z, p.x, p.y + 0.25, p.z];
		let nodes = file(
			vec![],
			vec![
				obj("Model", 1, "parent", "Null", vec![props(vec![vec3("Lcl Scaling", [
					2.0, 1.0, 1.0,
				])])]),
				model(3, "child", vec![
					vec3("Lcl Rotation", [0.0, 0.0, 90.0]),
					int("InheritType", inherit),
				]),
				geometry(2, vertices, vec![0, 1, -3], vec![]),
			],
			vec![oo(1, 0), oo(3, 1), oo(2, 3)],
		);
		let mesh = load(&nodes);
		mesh.positions[mesh.indices[0] as usize]
	};
	// RrSs: the parent's scale applies after the child's rotation.
	assert_near(child(0, DVec3::new(1.0, 0.0, 0.0)), [0.0, 2.0, 0.0]);
	// RSrs: plain matrix composition.
	assert_near(child(1, DVec3::new(1.0, 0.0, 0.0)), [0.0, 1.0, 0.0]);
	assert_near(child(1, DVec3::new(0.0, 1.0, 0.0)), [-2.0, 0.0, 0.0]);
	// Rrs: the parent's scale is not inherited.
	assert_near(child(2, DVec3::new(1.0, 0.0, 0.0)), [0.0, 1.0, 0.0]);
	assert_near(child(2, DVec3::new(0.0, 1.0, 0.0)), [-1.0, 0.0, 0.0]);
}

#[test]
fn geometric_transform_applies_to_the_models_geometry_only() {
	let nodes = file(
		vec![],
		vec![
			model(1, "parent", vec![
				vec3("GeometricTranslation", [0.0, 0.0, 5.0]),
				vec3("GeometricScaling", [2.0, 2.0, 2.0]),
			]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
			model(3, "child", vec![vec3("Lcl Translation", [10.0, 0.0, 0.0])]),
			geometry(4, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
		],
		vec![oo(1, 0), oo(2, 1), oo(3, 1), oo(4, 3)],
	);
	let mesh = load(&nodes);
	assert_eq!(at(&mesh, [2.0, 0.0, 5.0]).len(), 1);
	assert_eq!(at(&mesh, [11.0, 0.0, 0.0]).len(), 1);
}

#[test]
fn z_up_files_turn_y_up_and_mirrors_rewind() {
	let max = vec![
		int("UpAxis", 2),
		int("UpAxisSign", 1),
		int("FrontAxis", 1),
		int("FrontAxisSign", -1),
		int("CoordAxis", 0),
		int("CoordAxisSign", 1),
		num("UnitScaleFactor", 2.54),
	];
	let tri = vec![0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 1.0, 1.0];
	let nodes = file(
		max,
		vec![model(1, "m", vec![]), geometry(2, tri.clone(), vec![0, 1, -3], vec![])],
		vec![oo(1, 0), oo(2, 1)],
	);
	let mesh = load(&nodes);
	// File up (+Z) is +Y, file +Y (away from the viewer) is −Z; units kept.
	one(&mesh, [0.0, 1.0, 0.0]);
	one(&mesh, [0.0, 1.0, -1.0]);
	// The file's +Z face normal now points up.
	assert_near(mesh.normals[0], [0.0, 1.0, 0.0]);
	assert!(winding(&mesh, 0).y > 0.0);

	// A mirroring scale rewinds the triangles so their front stays the
	// side the normals face.
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![vec3("Lcl Scaling", [-1.0, 1.0, 1.0])]),
			geometry(2, tri, vec![0, 1, -3], vec![]),
		],
		vec![oo(1, 0), oo(2, 1)],
	);
	let mesh = load(&nodes);
	assert!(winding(&mesh, 0).z > 0.0);
	assert_near(mesh.normals[0], [0.0, 0.0, 1.0]);
}

#[test]
fn per_polygon_materials_become_parts() {
	let two = vec![
		0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 5.0, 0.0, 0.0, 6.0, 0.0, 0.0, 5.0, 1.0, 0.0,
	];
	let element =
		layer("LayerElementMaterial", "ByPolygon", "IndexToDirect", vec![ints("Materials", &[1, 0])]);
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![]),
			geometry(2, two, vec![0, 1, -3, 3, 4, -6], vec![element]),
			obj("Material", 20, "A", "", vec![props(vec![])]),
			obj("Material", 21, "B", "", vec![props(vec![])]),
		],
		vec![oo(1, 0), oo(2, 1), oo(20, 1), oo(21, 1)],
	);
	let mesh = load(&nodes);
	assert_eq!(mesh.parts.len(), 2);
	let name_at = |p: Vec3| {
		let v = one(&mesh, p) as u32;
		let part = mesh
			.parts
			.iter()
			.find(|part| mesh.indices[part.range.start as usize..part.range.end as usize].contains(&v))
			.unwrap();
		mesh.materials[part.material.unwrap()].name.clone()
	};
	assert_eq!(name_at(Vec3::new(0.0, 0.0, 0.0)), "B");
	assert_eq!(name_at(Vec3::new(5.0, 0.0, 0.0)), "A");
}

fn color(name: &str, c: impl Into<DVec3>) -> N {
	prop(name, "Color", c.into().to_array().iter().map(|&x| P::F(x)).collect())
}

fn texture(id: i64, name: &str, kids: Vec<N>) -> N {
	obj("Texture", id, name, "", kids)
}

fn string(name: &'static str, v: &str) -> N {
	n(name, vec![s(v)], vec![])
}

#[test]
fn materials_textures_and_embedded_video() {
	let mut uv = layer("LayerElementUV", "ByPolygonVertex", "Direct", vec![floats("UV", &[0.0; 6])]);
	uv.kids.push(string("Name", "map1"));
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![uv]),
			obj("Material", 20, "Phong", "", vec![
				string("ShadingModel", "phong"),
				props(vec![
					color("DiffuseColor", [1.0, 0.0, 0.0]),
					num("DiffuseFactor", 0.5),
					color("SpecularColor", [1.0, 1.0, 1.0]),
					num("SpecularFactor", 0.5),
					num("ShininessExponent", 30.0),
					color("EmissiveColor", [1.0, 0.0, 0.0]),
					num("EmissiveFactor", 2.0),
					color("TransparentColor", [1.0, 1.0, 1.0]),
					num("TransparencyFactor", 0.25),
					num("BumpFactor", 2.0),
				]),
			]),
			texture(30, "wood", vec![
				string("RelativeFilename", "tex\\wood.png"),
				string("FileName", "C:\\art\\tex\\wood.png"),
				n("ModelUVScaling", vec![P::F(2.0), P::F(2.0)], vec![]),
				props(vec![
					int("WrapModeU", 1),
					vec3("Translation", [0.5, 0.0, 0.0]),
					prop("UVSet", "KString", vec![s("map1")]),
				]),
			]),
			texture(31, "glow", vec![]),
			obj("Video", 40, "glow", "Clip", vec![
				string("RelativeFilename", "glow.png"),
				n("Content", vec![P::R(vec![0x89, b'P', b'N', b'G', 1, 2])], vec![]),
			]),
			texture(32, "rock_normal", vec![string("RelativeFilename", "rock_normal.png")]),
			texture(33, "rock_height", vec![string("RelativeFilename", "rock_height.png")]),
		],
		vec![
			oo(1, 0),
			oo(2, 1),
			oo(20, 1),
			op(30, 20, "DiffuseColor"),
			op(31, 20, "EmissiveColor"),
			oo(40, 31),
			op(32, 20, "Bump"),
			op(33, 20, "SpecularColor"),
		],
	);
	let mesh = load(&nodes);
	let m = &mesh.materials[mesh.parts[0].material.unwrap()];
	assert_eq!(m.name, "Phong");
	// The texture replaces the diffuse color; the factor still scales it.
	assert_eq!(m.diffuse, Some([0.5; 3]));
	let map = m.diffuse_map.as_ref().unwrap();
	assert_eq!(
		map.source,
		MapSource::Files(vec![
			"tex/wood.png".into(),
			"C:/art/tex/wood.png".into(),
			"wood.png".into()
		])
	);
	assert_eq!(map.scale, Vec2::new(2.0, 2.0));
	assert_eq!(map.offset, Vec2::new(0.5, 0.0));
	assert_eq!(map.wrap, [Wrap::Clamp, Wrap::Repeat]);
	assert_eq!(map.uv_set, 0);
	let MapSource::Encoded { name, bytes } = &m.emissive_map.as_ref().unwrap().source else {
		panic!("embedded video");
	};
	assert_eq!(name, "glow.png");
	assert_eq!(&bytes[..], &[0x89, b'P', b'N', b'G', 1, 2]);
	// Emission past white in linear light stays brighter than 1.
	let e = m.emissive.unwrap();
	assert!(e[0] > 1.3 && e[1] == 0.0, "{e:?}");
	// A normal map in the bump slot (by its name), a specular map.
	assert!(m.normal_map.is_some() && m.bump_map.is_none());
	assert!(m.specular_map.is_some());
	assert_eq!(m.specular, Some([0.5; 3]));
	assert_eq!(m.shininess, Some(30.0));
	assert!((m.opacity - 0.75).abs() < 1e-6);
	assert_eq!(m.alpha_mode, AlphaMode::Auto);
	assert!((m.bump_scale - 2.0 / 256.0).abs() < 1e-9);
}

#[test]
fn opaque_lambert_and_legacy_opacity() {
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
			obj("Material", 20, "L", "", vec![
				string("ShadingModel", "Lambert"),
				props(vec![
					color("TransparentColor", [1.0; 3]),
					num("TransparencyFactor", 1.0),
					num("Opacity", 1.0),
				]),
			]),
		],
		vec![oo(1, 0), oo(2, 1), oo(20, 1)],
	);
	let mesh = load(&nodes);
	let m = &mesh.materials[0];
	// The legacy Opacity wins over Maya's factor 1.
	assert_eq!(m.opacity, 1.0);
	assert_eq!(m.alpha_mode, AlphaMode::Opaque);
	assert_eq!(m.specular, Some([0.0; 3]));
}

#[test]
fn pbr_materials() {
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
			obj("Material", 20, "Stingray", "", vec![props(vec![
				color("Maya|base_color", [0.2, 0.4, 0.6]),
				num("Maya|metallic", 1.0),
				num("Maya|roughness", 0.25),
				num("Maya|use_color_map", 1.0),
				num("Maya|use_normal_map", 0.0),
			])]),
			texture(30, "albedo", vec![string("RelativeFilename", "albedo.png")]),
			texture(31, "normal", vec![string("RelativeFilename", "n.png")]),
			obj("Material", 21, "Arnold", "", vec![props(vec![
				num("Maya|base", 0.5),
				color("Maya|baseColor", [1.0, 1.0, 1.0]),
				num("Maya|metalness", 0.0),
				num("Maya|specularRoughness", 0.4),
				num("Maya|specularIOR", 1.4),
				num("Maya|coat", 1.0),
			])]),
			texture(32, "rough", vec![string("RelativeFilename", "rough.png")]),
			model(3, "m2", vec![]),
			geometry(4, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
		],
		vec![
			oo(1, 0),
			oo(2, 1),
			oo(20, 1),
			op(30, 20, "Maya|TEX_color_map"),
			op(31, 20, "Maya|TEX_normal_map"),
			oo(3, 0),
			oo(4, 3),
			oo(21, 3),
			op(32, 21, "Maya|specularRoughness"),
		],
	);
	let mesh = load(&nodes);
	let stingray = mesh
		.materials
		.iter()
		.find(|m| m.name == "Stingray")
		.unwrap();
	let pbr = stingray.pbr.unwrap();
	assert_eq!((pbr.metallic, pbr.roughness), (1.0, 0.25));
	assert!(stingray.diffuse_map.is_some());
	assert_eq!(stingray.diffuse, Some([1.0; 3]));
	// use_normal_map 0 hides the connected normal map.
	assert!(stingray.normal_map.is_none());
	let arnold = mesh.materials.iter().find(|m| m.name == "Arnold").unwrap();
	let pbr = arnold.pbr.unwrap();
	assert_eq!(arnold.diffuse, Some([0.5; 3]));
	assert!((pbr.roughness - 0.4).abs() < 1e-6 && (pbr.ior - 1.4).abs() < 1e-6);
	assert_eq!(pbr.clearcoat, 1.0);
	assert_eq!(arnold.roughness_map.as_ref().unwrap().channel, Some(crate::Channel::R));
	assert!(arnold.map(Slot::Roughness).is_some());
}

/// A triangle with a blend shape channel at `percent` over `targets`
/// (full weight, z offset of control point 2).
fn blended(percent: f64, targets: &[(f64, f64)]) -> Mesh {
	let mut objects = vec![
		model(1, "m", vec![]),
		geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
		obj("Deformer", 10, "blend", "BlendShape", vec![]),
		obj("Deformer", 11, "smile", "BlendShapeChannel", vec![
			props(vec![num("DeformPercent", percent)]),
			floats("FullWeights", &targets.iter().map(|t| t.0).collect::<Vec<_>>()),
		]),
	];
	let mut connections = vec![oo(1, 0), oo(2, 1), oo(10, 2), oo(11, 10)];
	for (k, &(_, dz)) in targets.iter().enumerate() {
		let id = 100 + k as i64;
		objects.push(obj("Geometry", id, "shape", "Shape", vec![
			ints("Indexes", &[2]),
			floats("Vertices", &[0.0, 0.0, dz]),
		]));
		connections.push(oo(id, 11));
	}
	load(&file(vec![], objects, connections))
}

#[test]
fn blend_shapes_at_their_default_weight() {
	assert_eq!(at(&blended(0.0, &[(100.0, 2.0)]), [0.0, 1.0, 0.0]).len(), 1);
	assert_eq!(at(&blended(50.0, &[(100.0, 2.0)]), [0.0, 1.0, 1.0]).len(), 1);
	// In-between targets: halfway from the 50% target to the 100% one.
	assert_eq!(at(&blended(75.0, &[(50.0, 2.0), (100.0, 4.0)]), [0.0, 1.0, 3.0]).len(), 1);
	assert_eq!(at(&blended(25.0, &[(50.0, 2.0), (100.0, 4.0)]), [0.0, 1.0, 1.0]).len(), 1);
}

fn nurbs_surface(order_u: i32, points: &[f64], nu: i32, knots_u: &[f64]) -> N {
	obj("Geometry", 2, "surface", "NurbsSurface", vec![
		n("NurbsSurfaceOrder", vec![P::I32(order_u), P::I32(2)], vec![]),
		n("Dimensions", vec![P::I32(nu), P::I32(2)], vec![]),
		n("Step", vec![P::I32(2), P::I32(2)], vec![]),
		n("Form", vec![s("Open"), s("Open")], vec![]),
		floats("Points", points),
		floats("KnotVectorU", knots_u),
		floats("KnotVectorV", &[0.0, 0.0, 1.0, 1.0]),
	])
}

#[test]
fn nurbs_surfaces_tessellate() {
	let flat = [0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0];
	let mesh = load(&single(nurbs_surface(2, &flat, 2, &[0.0, 0.0, 1.0, 1.0])));
	assert_eq!(mesh.positions.len(), 9);
	assert_eq!(mesh.stats.triangles, 8);
	one(&mesh, [0.5, 0.5, 0.0]);
	assert!((0..8).all(|t| winding(&mesh, t).z > 0.0));
	assert_eq!(mesh.uvs.as_ref().unwrap()[one(&mesh, [1.0, 1.0, 0.0])], Vec2::ONE);

	// Each axis fits separately, but 513 × 513 vertices exceed the grid limit.
	let mut large = nurbs_surface(2, &flat, 2, &[0.0, 0.0, 1.0, 1.0]);
	let step = large.kids.iter_mut().find(|k| k.name == "Step").unwrap();
	step.props = vec![P::I32(512), P::I32(512)];
	let bytes = binary(&single(large), 7400, false);
	assert!(matches!(parse_bytes(&bytes), Err(Error::Empty)));

	// A rational quadratic quarter circle swept along z: every vertex on
	// the unit cylinder.
	let w = std::f64::consts::FRAC_1_SQRT_2;
	let mut points = Vec::new();
	for z in [0.0, 1.0] {
		points.extend([1.0, 0.0, z, 1.0, 1.0, 1.0, z, w, 0.0, 1.0, z, 1.0]);
	}
	let mesh = load(&single(nurbs_surface(3, &points, 3, &[0.0, 0.0, 0.0, 1.0, 1.0, 1.0])));
	assert!(mesh.positions.len() >= 6);
	for p in &mesh.positions {
		assert!((p[0].hypot(p[1]) - 1.0).abs() < 1e-5, "{p:?}");
	}
}

#[test]
fn nurbs_curve_sampling_at_and_beyond_the_limit() {
	// A corner halfway through the first unit must survive when every span fits.
	// Beyond the limit, even a large finite knot domain must give finite
	// positions.
	for (spans, scale) in [(1024, 1.0), (1025, 1e303)] {
		let mut points = vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0];
		let mut knots = vec![0.0, 0.0, 0.5 * scale];
		for i in 2..=spans {
			points.extend([f64::from(i), 0.0, 0.0, 1.0]);
			knots.push(f64::from(i) * scale);
		}
		knots.push(f64::from(spans) * scale);
		let curve = obj("Geometry", 2, "curve", "NurbsCurve", vec![
			n("Order", vec![P::I32(2)], vec![]),
			n("Points", vec![P::Ad(points)], vec![]),
			n("KnotVector", vec![P::Ad(knots)], vec![]),
		]);
		let mesh = load(&single(curve));
		assert_eq!(mesh.stats.lines, 1024);
		assert!(mesh.positions.iter().all(|p| p.is_finite()));
		one(&mesh, [0.0, 0.0, 0.0]);
		one(&mesh, [spans as f32, 0.0, 0.0]);
		if spans == 1024 {
			one(&mesh, [1.0, 1.0, 0.0]);
		}
	}
}

#[test]
fn curves_lines_and_patches() {
	let curve = obj("Geometry", 2, "curve", "NurbsCurve", vec![
		n("Order", vec![P::I32(2)], vec![]),
		string("Form", "Open"),
		floats("Points", &[0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0]),
		floats("KnotVector", &[0.0, 0.0, 1.0, 2.0, 2.0]),
	]);
	let mesh = load(&single(curve));
	assert_eq!(mesh.parts[0].primitive, Primitive::Lines);
	one(&mesh, [1.0, 0.0, 0.0]);
	one(&mesh, [1.0, 1.0, 0.0]);

	let line = obj("Geometry", 2, "line", "Line", vec![
		floats("Points", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 2.0, 0.0, 0.0, 3.0, 0.0, 0.0]),
		ints("PointsIndex", &[0, 1, 2, 3]),
		ints("EndPointsIndex", &[1, 3]),
	]);
	let mesh = load(&single(line));
	assert_eq!(mesh.stats.lines, 2);

	let mut points = Vec::new();
	for v in 0..4 {
		for u in 0..4 {
			points.extend([f64::from(u), f64::from(v), 0.0]);
		}
	}
	let patch = obj("Geometry", 2, "patch", "Patch", vec![
		n("PatchType", vec![P::I32(0), P::I32(0)], vec![]),
		n("Dimensions", vec![P::I32(4), P::I32(4)], vec![]),
		n("Steps", vec![P::I32(2), P::I32(2)], vec![]),
		floats("Points", &points),
	]);
	let mesh = load(&single(patch));
	assert_eq!(mesh.positions.len(), 9);
	one(&mesh, [1.5, 1.5, 0.0]);
	one(&mesh, [3.0, 3.0, 0.0]);
}

#[test]
fn camera_becomes_the_viewpoint() {
	let nodes = file(
		vec![],
		vec![
			obj("Model", 50, "cam", "Camera", vec![props(vec![
				vec3("Lcl Translation", [0.0, 0.0, 10.0]),
				vec3("Lcl Rotation", [0.0, 90.0, 0.0]),
			])]),
			obj("NodeAttribute", 51, "cam", "Camera", vec![props(vec![
				num("FocalLength", 35.0),
				num("FilmWidth", 1.417),
				num("FilmHeight", 0.945),
				num("AspectWidth", 1920.0),
				num("AspectHeight", 1080.0),
			])]),
			model(1, "m", vec![]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
		],
		vec![oo(50, 0), oo(51, 50), oo(1, 0), oo(2, 1)],
	);
	let view = load(&nodes).viewpoint.unwrap();
	assert_near(view.position.to_array(), [0.0, 0.0, 10.0]);
	assert_near(view.direction.to_array(), [0.0, 0.0, -1.0]);
	assert_near(view.up.to_array(), [0.0, 1.0, 0.0]);
	let half = 1.417 * 25.4 / 2.0 / 35.0;
	let vertical = 2.0 * (half / (1920.0 / 1080.0f64)).atan();
	assert!((f64::from(view.fov) - vertical).abs() < 1e-5, "{}", view.fov);
}

#[test]
fn instances_share_geometry_and_hidden_models_skip() {
	let nodes = file(
		vec![],
		vec![
			model(1, "a", vec![]),
			model(3, "b", vec![vec3("Lcl Translation", [5.0, 0.0, 0.0])]),
			model(4, "hidden", vec![num("Visibility", 0.0)]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
		],
		vec![oo(1, 0), oo(3, 0), oo(4, 0), oo(2, 1), oo(2, 3), oo(2, 4)],
	);
	let mesh = load(&nodes);
	assert_eq!(mesh.positions.len(), 6);
	assert_eq!(mesh.parts.len(), 1);
	one(&mesh, [5.0, 0.0, 0.0]);
}

const FBX6: &str = r#"; FBX 6.1.0 project file
; ----------------------------------------------------

FBXHeaderExtension:  {
	FBXHeaderVersion: 1003
	FBXVersion: 6100
}

Objects:  {
	Model: "Model::Tri", "Mesh" {
		Version: 232
		Properties60:  {
			Property: "Lcl Translation", "Lcl Translation", "A+",0,0,5
			Property: "Lcl Rotation", "Lcl Rotation", "A+",0,0,0
			Property: "Lcl Scaling", "Lcl Scaling", "A+",1,1,1
		}
		MultiLayer: 0
		Shading: Y
		Culling: "CullingOff"
		Vertices: 0,0,0,1,0,0
		,0,1,0,1,1,0
		PolygonVertexIndex: 0,1,-3,1,3,-3
		GeometryVersion: 124
		LayerElementNormal: 0 {
			Version: 101
			Name: ""
			MappingInformationType: "ByVertice"
			ReferenceInformationType: "Direct"
			Normals: 0,0,1,0,0,1,0,0,1,0,0,1
		}
		LayerElementUV: 0 {
			MappingInformationType: "ByVertice"
			ReferenceInformationType: "Direct"
			UV: 0,0,1,0,0,1,1,1
		}
		LayerElementMaterial: 0 {
			MappingInformationType: "AllSame"
			ReferenceInformationType: "IndexToDirect"
			Materials: 0
		}
		LayerElementTexture: 0 {
			MappingInformationType: "ByPolygon"
			ReferenceInformationType: "IndexToDirect"
			BlendMode: "Translucent"
			TextureId: 0,-1
		}
		Layer: 0 {
			Version: 100
			LayerElement:  {
				Type: "LayerElementNormal"
				TypedIndex: 0
			}
		}
	}
	Model: "Model::Producer Perspective", "Camera" {
		Properties60:  {
			Property: "Lcl Translation", "Lcl Translation", "A+",0,71,287
		}
	}
	Material: "Material::Red", "" {
		Version: 102
		ShadingModel: "lambert"
		Properties60:  {
			Property: "ShadingModel", "KString", "", "Lambert"
			Property: "DiffuseColor", "ColorRGB", "",1,0,0
		}
	}
	Texture: "Texture::Brick", "TextureVideoClip" {
		Type: "TextureVideoClip"
		Media: "Video::Brick"
		FileName: "C:\Maps\brick.jpg"
		RelativeFilename: "brick.jpg"
		ModelUVTranslation: 0,0
		ModelUVScaling: 1,1
	}
}

; Object connections
Connections:  {
	Connect: "OO", "Model::Tri", "Model::Scene"
	Connect: "OO", "Material::Red", "Model::Tri"
	Connect: "OO", "Texture::Brick", "Model::Tri"
}
"#;

#[test]
fn fbx6_ascii_legacy_layout() {
	let mesh = parse_bytes(FBX6.as_bytes()).unwrap();
	assert_eq!(mesh.stats.triangles, 2);
	assert!(mesh.positions.iter().all(|p| p[2] == 5.0));
	assert!(mesh.viewpoint.is_none());
	assert_eq!(mesh.parts.len(), 2);
	let textured = mesh
		.materials
		.iter()
		.find(|m| m.diffuse_map.is_some())
		.unwrap();
	assert_eq!(textured.name, "Red");
	assert_eq!(
		textured.diffuse_map.as_ref().unwrap().source,
		MapSource::Files(vec!["brick.jpg".into(), "C:/Maps/brick.jpg".into()])
	);
	let plain = mesh
		.materials
		.iter()
		.find(|m| m.diffuse_map.is_none())
		.unwrap();
	assert_eq!(plain.diffuse, Some([1.0, 0.0, 0.0]));
	assert_eq!(plain.specular, Some([0.0; 3]));
	assert!(mesh.uvs.is_some());
}

#[test]
fn fbx6_streamed_prefix() {
	let cut = &FBX6.as_bytes()[..FBX6.find("PolygonVertexIndex").unwrap() + 25];
	// The control points have arrived, the polygons not yet.
	let mesh = parse_any(Format::Fbx, cut, Input::Partial, &Files::default()).unwrap();
	assert_eq!((mesh.stats.points, mesh.stats.triangles), (4, 0));
}

#[test]
fn malformed_and_truncated_input() {
	let header = b"Kaydara FBX Binary  \0\x1a\0";
	assert!(matches!(parse_bytes(header), Err(Error::Truncated)));
	// A record ending before it starts.
	let mut bad = header.to_vec();
	bad.extend(7400u32.to_le_bytes());
	bad.extend(5u32.to_le_bytes());
	bad.extend([0; 8]);
	bad.push(1);
	bad.push(b'X');
	assert!(matches!(parse_bytes(&bad), Err(Error::Malformed(_))));
	// Cut in the middle: nothing whole to draw.
	let whole = binary(&single(geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![])), 7500, false);
	assert!(matches!(parse_bytes(&whole[..whole.len() / 2]), Err(Error::Truncated)));
	// Not FBX at all.
	assert!(matches!(parse_bytes(b"hello world\n"), Err(Error::Malformed(_))));
	// Nested past the depth limit.
	let mut deep = n("Leaf", vec![P::I(1)], vec![]);
	for _ in 0..80 {
		deep = n("Nest", vec![], vec![deep]);
	}
	assert!(matches!(parse_bytes(&binary(&[deep], 7400, false)), Err(Error::Malformed(_))));
	// A corrupt compressed array: the mesh has nothing to draw.
	let mut corrupt =
		binary(&single(geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![])), 7400, true);
	let at = corrupt
		.array_windows()
		.position(|w| w == b"Vertices")
		.unwrap()
		+ 8
		+ 13;
	corrupt[at..at + 4].copy_from_slice(&[0xff; 4]);
	assert!(matches!(parse_bytes(&corrupt), Err(Error::Empty)));
}

#[test]
fn oversized_compressed_vertices_are_skipped() {
	// Only the declared double count exceeds 64 MiB. Keep the valid zlib stream
	// tiny.
	let mut bytes =
		binary(&single(geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![])), 7400, true);
	let at = bytes
		.array_windows()
		.position(|w| w == b"Verticesd")
		.unwrap()
		+ 9;
	bytes[at..at + 4].copy_from_slice(&8_388_609u32.to_le_bytes());
	assert!(matches!(parse_bytes(&bytes), Err(Error::Empty)));
}

#[test]
fn unknown_property_types_are_skipped() {
	let mut bytes = binary(
		&single(geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![n(
			"Misc",
			vec![P::I32(7)],
			vec![],
		)])),
		7400,
		false,
	);
	let at = bytes.array_windows().position(|w| w == b"Misc").unwrap() + 4;
	bytes[at] = b'Q';
	let mesh = parse_bytes(&bytes).unwrap();
	assert_eq!(mesh.stats.triangles, 1);
	assert_eq!(mesh.stats.skipped, 1);
}

/// Column-major 4×4 matrix values of a translation.
fn translation(t: impl Into<DVec3>) -> Vec<f64> {
	let mut m = vec![0.0; 16];
	for k in 0..4 {
		m[k * 5] = 1.0;
	}
	m[12..15].copy_from_slice(&t.into().to_array());
	m
}

/// A mesh model (1, at `at`) whose geometry (2: control points (0,0,0),
/// (1,0,0), (0,2,0)) a skin (10) binds to bones posed by `bones` (Lcl
/// Rotation about Z, weight of control point 1), bound at identity.
fn skinned(
	at: impl Into<DVec3>,
	bones: &[(f64, f64)],
	skin: Vec<N>,
	header: Vec<N>,
	pose: bool,
) -> Mesh {
	let mut objects = vec![
		model(1, "m", vec![vec3("Lcl Translation", at)]),
		geometry(2, vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 2.0, 0.0], vec![0, 1, -3], vec![]),
		obj("Deformer", 10, "skin", "Skin", skin),
	];
	let mut connections = vec![oo(1, 0), oo(2, 1), oo(10, 2)];
	for (k, &(angle, weight)) in bones.iter().enumerate() {
		let (bone, cluster) = (50 + k as i64, 20 + k as i64);
		objects
			.push(obj("Model", bone, "bone", "LimbNode", vec![props(vec![vec3("Lcl Rotation", [
				0.0, 0.0, angle,
			])])]));
		objects.push(obj("Deformer", cluster, "cluster", "Cluster", vec![
			ints("Indexes", &[1]),
			floats("Weights", &[weight]),
			floats("Transform", &translation([0.0; 3])),
			floats("TransformLink", &translation([0.0; 3])),
		]));
		connections.extend([oo(bone, 0), oo(cluster, 10), oo(bone, cluster)]);
	}
	if pose {
		objects.push(obj("Pose", 30, "bind", "BindPose", vec![n("PoseNode", vec![], vec![
			n("Node", vec![P::I(1)], vec![]),
			floats("Matrix", &translation([0.0; 3])),
		])]));
	}
	let mut nodes = file(vec![], objects, connections);
	nodes[0].kids.extend(header);
	load(&nodes)
}

#[test]
fn skins_pose_the_mesh_by_their_bones() {
	// The bone turned 90° about Z carries control point 1; the unweighted
	// ones stay where the mesh puts them.
	let mesh = skinned([0.0; 3], &[(90.0, 1.0)], vec![], vec![], false);
	one(&mesh, [0.0, 1.0, 0.0]);
	one(&mesh, [0.0, 2.0, 0.0]);
	assert!(at(&mesh, [1.0, 0.0, 0.0]).is_empty());

	// Two bones half each: linear blending shortens, dual quaternions turn.
	let half = [(0.0, 0.5), (90.0, 0.5)];
	let linear = skinned([0.0; 3], &half, vec![], vec![], false);
	one(&linear, [0.5, 0.5, 0.0]);
	let dq = skinned([0.0; 3], &half, vec![string("SkinningType", "DualQuaternion")], vec![], false);
	let r = std::f32::consts::FRAC_1_SQRT_2;
	one(&dq, [r, r, 0.0]);

	// A skinned mesh moved off its bind pose: as bound (the SDK), except in
	// files Maya wrote, where the move applies on top.
	let moved = skinned([5.0, 0.0, 0.0], &[(90.0, 1.0)], vec![], vec![], true);
	one(&moved, [0.0, 1.0, 0.0]);
	let maya =
		n("SceneInfo", vec![P::Name("SceneInfo", "GlobalInfo".into()), s("UserData")], vec![props(
			vec![prop("Original|ApplicationName", "KString", vec![s("Maya")])],
		)]);
	let moved = skinned([5.0, 0.0, 0.0], &[(90.0, 1.0)], vec![], vec![maya], true);
	one(&moved, [5.0, 1.0, 0.0]);
	one(&moved, [5.0, 2.0, 0.0]);
}

#[test]
fn every_hidden_model_shows_when_nothing_else_would() {
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![num("Visibility", 0.0)]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
		],
		vec![oo(1, 0), oo(2, 1)],
	);
	assert_eq!(load(&nodes).stats.triangles, 1);
}

#[test]
fn blender_blend_shape_weights_are_child_nodes() {
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
			obj("Deformer", 10, "blend", "BlendShape", vec![]),
			obj("Deformer", 11, "squash", "BlendShapeChannel", vec![
				n("DeformPercent", vec![P::F(-40.0)], vec![]),
				floats("FullWeights", &[100.0, 100.0]),
			]),
			obj("Geometry", 12, "shape", "Shape", vec![
				ints("Indexes", &[2]),
				floats("Vertices", &[0.0, 0.0, 5.0]),
			]),
		],
		vec![oo(1, 0), oo(2, 1), oo(10, 2), oo(11, 10), oo(12, 11)],
	);
	one(&load(&nodes), [0.0, 1.0, -2.0]);
}

#[test]
fn polygons_without_end_marker_or_finite_points() {
	// The last polygon lacks its negative end marker: it ends with the
	// array, as the SDK reads it.
	let mesh = load(&single(geometry(2, TRIANGLE.to_vec(), vec![0, 1, 2], vec![])));
	assert_eq!(mesh.stats.triangles, 1);
	// A polygon on a non-finite point is dropped.
	let vertices = [&TRIANGLE[..], &[f64::INFINITY, 0.0, 0.0]].concat();
	let mesh = load(&single(geometry(2, vertices, vec![0, 1, -3, 0, 1, -4], vec![])));
	assert_eq!((mesh.stats.triangles, mesh.stats.skipped), (1, 1));
	assert!(
		mesh
			.positions
			.iter()
			.flat_map(|p| p.to_array())
			.all(|v| v.is_finite())
	);
}

#[test]
fn max_pbr_spec_gloss_material() {
	let nodes = file(
		vec![],
		vec![
			model(1, "m", vec![]),
			geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![]),
			obj("Material", 20, "PBR", "", vec![props(vec![
				prop("3dsMax|main|basecolor", "ColorAndAlpha", [0.5, 0.5, 0.5, 1.0].map(P::F).to_vec()),
				prop("3dsMax|main|Specular", "ColorAndAlpha", [1.0, 1.0, 0.0, 1.0].map(P::F).to_vec()),
				num("3dsMax|main|glossiness", 0.25),
				int("3dsMax|main|useGlossiness", 1),
				prop(
					"3dsMax|main|emit_color",
					"ColorAndAlpha",
					[1.0, 0.0, 1.0, 1.0].map(P::F).to_vec(),
				),
				num("3dsMax|main|bump_map_amt", 0.5),
				int("3dsMax|settings|normal_flip_green", 1),
			])]),
			texture(30, "n", vec![string("RelativeFilename", "n.png")]),
		],
		vec![oo(1, 0), oo(2, 1), oo(20, 1), op(30, 20, "3dsMax|main|norm_map")],
	);
	let mesh = load(&nodes);
	let m = &mesh.materials[0];
	let pbr = m.pbr.unwrap();
	assert_eq!(m.diffuse, Some([0.5; 3]));
	assert_eq!((pbr.metallic, pbr.roughness, pbr.specular), (0.0, 0.75, 1.0));
	assert_eq!(pbr.specular_color, [1.0, 1.0, 0.0]);
	assert_eq!(m.emissive, Some([1.0, 0.0, 1.0]));
	assert!(m.normal_map.is_some());
	assert_eq!(m.normal_scale, Vec2::new(0.5, -0.5));
}

#[test]
fn closed_nurbs_curves_wrap_their_points() {
	// Closed: one knot more than the open form, the first point repeats.
	let curve = obj("Geometry", 2, "curve", "NurbsCurve", vec![
		n("Order", vec![P::I32(2)], vec![]),
		string("Form", "Closed"),
		floats("Points", &[0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.0, 1.0]),
		floats("KnotVector", &[0.0, 0.0, 1.0, 2.0, 3.0, 3.0]),
	]);
	let mesh = load(&single(curve));
	assert_eq!(mesh.stats.skipped, 0);
	// The closing segment returns to the first point.
	assert!(mesh.stats.lines >= 3);
	assert_eq!(at(&mesh, [0.0, 0.0, 0.0]).len(), 2);
}

const FBX5: &str = "; FBX 5.8.0 project file
FBXHeaderExtension:  {
    FBXVersion: 5800
}
Model: \"Model::Root\" {
    Version: 194
    Type: \"Null\"
    Channel: \"Transform\" {
        Channel: \"T\" {
            Channel: \"X\" {
                Default: 10
            }
            Channel: \"Y\" {
                Default: 0
            }
            Channel: \"Z\" {
                Default: 0
            }
        }
    }
    Children: \"Model::Quad\"
}
Model: \"Model::Quad\" {
    Version: 194
    Material: \"Material::Red\" {
        ShadingModel: \"phong\"
        Diffuse: 1,0,0
        Specular: 0.5,0.5,0.5
        Shininess: 8
        Alpha: 0.5
    }
    Material: \"Material::Blue\" {
        ShadingModel: \"phong\"
        Diffuse: 0,0,1
    }
    GeometryVersion: 123
    Vertices: 0,0,0,1,0,0,
     1,1,0,0,1,0
    Normals: 0,0,1,0,0,1,0,0,1,0,0,1
    MaterialAssignation: \"ByPolygon\"
    Materials: 0,1
    PolygonVertexIndex: 0,1,-3,0,2,-4
    GeometryUVInfo:  {
        Version: 240
        MappingInformationType: \"ByPolygon\"
        TextureUV: 0,0,1,0,1,1,0,1
        TextureUVVerticeIndex: 0,1,2,0,2,3
    }
}
Takes:  {
    Current: \"Take 001\"
    Take: \"Take 001\" {
        Model: \"Model::Quad\" {
            Channel: \"Transform\" {
                Channel: \"T\" {
                    Channel: \"X\" {
                        Default: 0
                        Key: 
                            1924423250,0,L
                    }
                    Channel: \"Y\" {
                        Default: 5
                    }
                    Channel: \"Z\" {
                        Default: 0
                    }
                }
            }
        }
    }
}
";

#[test]
fn fbx5_legacy_models_children_and_channels() {
	let mesh = parse_bytes(FBX5.as_bytes()).unwrap();
	assert_eq!(mesh.stats.triangles, 2);
	assert_eq!(mesh.stats.skipped, 0);
	// Root's channel moves it by 10 in x, the take's moves the quad by 5 in y.
	one(&mesh, [10.0, 5.0, 0.0]);
	one(&mesh, [11.0, 6.0, 0.0]);
	assert_eq!(mesh.parts.len(), 2);
	let red = mesh.materials.iter().find(|m| m.name == "Red").unwrap();
	assert_eq!(red.diffuse, Some([1.0, 0.0, 0.0]));
	assert_eq!(red.opacity, 0.5);
	assert_eq!(red.shininess, Some(8.0));
	let blue = mesh.materials.iter().find(|m| m.name == "Blue").unwrap();
	assert_eq!(blue.diffuse, Some([0.0, 0.0, 1.0]));
	let uvs = mesh.uvs.as_ref().unwrap();
	assert_eq!(uvs[one(&mesh, [11.0, 6.0, 0.0])], Vec2::ONE);
	assert!(mesh.normals.iter().all(|&n| n == Vec3::Z));
}

#[test]
fn damaged_binary_header() {
	let mut bytes =
		binary(&single(geometry(2, TRIANGLE.to_vec(), vec![0, 1, -3], vec![])), 7400, false);
	bytes[20] = b' ';
	assert!(matches!(parse_bytes(&bytes), Err(Error::Malformed(_))));
}
