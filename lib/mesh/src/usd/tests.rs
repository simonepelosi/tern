//! Behavioral tests: text layers, crate files built byte by byte, and
//! composition across layers.

use std::sync::Arc;

use stencil_math::{Vec2, Vec3};

use super::{layer::Names, text, usdc};
use crate::{
	AlphaMode, Channel, Error, Files, Format, Input, Map, MapSource, Mesh, Primitive, Wrap, parse,
};

/// The body of a one-triangle mesh in the XY plane.
const TRI: &str = r#"
	int[] faceVertexCounts = [3]
	int[] faceVertexIndices = [0, 1, 2]
	point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
	uniform token subdivisionScheme = "none"
"#;

/// Parses a complete text layer without files beside it.
fn usda(text: &str) -> Mesh {
	parse(Format::Usd, text.as_bytes(), Input::Complete, &Files::default()).expect("parses")
}

/// Parses with `files` beside the model.
fn usda_with(text: &str, files: &Files) -> Mesh {
	parse(Format::Usd, text.as_bytes(), Input::Complete, files).expect("parses")
}

/// The positions the triangles use, in index order.
fn corners(mesh: &Mesh) -> Vec<Vec3> {
	mesh
		.indices
		.iter()
		.map(|&i| mesh.positions[i as usize])
		.collect()
}

/// Whether two points are within 1e-4.
fn near(a: Vec3, b: Vec3) -> bool {
	(a - b).abs().max_element() < 1e-4
}

/// Whether `mesh` has a vertex at `p`.
fn has_point(mesh: &Mesh, p: Vec3) -> bool {
	mesh.positions.iter().any(|&q| near(q, p))
}

/// A file set from (path, text) pairs.
fn files(entries: &[(&str, &str)]) -> Files {
	let mut files = Files::default();
	for (path, text) in entries {
		files.insert(path, Arc::from(text.as_bytes()));
	}
	files
}

#[test]
fn cube_with_face_varying_st_and_display_color() {
	let mesh = usda(
		r#"#usda 1.0
(
	defaultPrim = "Cube"
	metersPerUnit = 0.01
)

def Mesh "Cube" (
	kind = "component"
)
{
	int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]
	int[] faceVertexIndices = [0, 1, 3, 2, 2, 3, 5, 4, 4, 5, 7, 6, 6, 7, 1, 0, 1, 7, 5, 3, 6, 0, 2, 4]
	point3f[] points = [(-1, -1, 1), (1, -1, 1), (-1, 1, 1), (1, 1, 1), (-1, 1, -1), (1, 1, -1), (-1, -1, -1), (1, -1, -1)]
	texCoord2f[] primvars:st = [(0, 0), (1, 0), (1, 1), (0, 1), (0, 0), (1, 0), (1, 1), (0, 1), (0, 0), (1, 0), (1, 1), (0, 1), (0, 0), (1, 0), (1, 1), (0, 1), (0, 0), (1, 0), (1, 1), (0, 1), (0, 0), (1, 0), (1, 1), (0, 1)] (
		interpolation = "faceVarying"
	)
	color3f[] primvars:displayColor = [(1, 0, 0)]
	uniform token subdivisionScheme = "none"
	# A comment between properties.
}
"#,
	);
	assert_eq!(mesh.stats.faces, 6);
	assert_eq!(mesh.stats.triangles, 12);
	assert_eq!(mesh.positions.len(), 24, "one vertex per face corner");
	let uvs = mesh.uvs.as_ref().expect("st read");
	assert_eq!(uvs[mesh.indices[0] as usize], Vec2::ZERO);
	assert!(mesh.normals.iter().all(|n| *n == Vec3::ZERO), "scheme none without normals: flat");
	assert_eq!(mesh.parts.len(), 1);
	let material = &mesh.materials[mesh.parts[0].material.expect("display color material")];
	assert_eq!(material.diffuse, Some([1.0, 0.0, 0.0]));
	assert!(material.one_sided, "doubleSided defaults to false");
	assert!(mesh.colors.is_none(), "a constant display color is a material, not vertex colors");
	// Outward winding: the +Z face's triangles face +Z.
	let c = corners(&mesh);
	let front = c
		.as_chunks::<3>()
		.0
		.iter()
		.find(|t| t.iter().all(|p| p[2] == 1.0))
		.expect("front face");
	let (u, v) = (sub(front[1], front[0]), sub(front[2], front[0]));
	assert!(u[0] * v[1] - u[1] * v[0] > 0.0);
}

/// `a - b`.
fn sub(a: Vec3, b: Vec3) -> Vec3 {
	a - b
}

#[test]
fn vertex_display_colors_become_vertex_colors_and_subdivision_smooths() {
	let mesh = usda(
		r#"#usda 1.0
def Mesh "M" {
	int[] faceVertexCounts = [3]
	int[] faceVertexIndices = [0, 1, 2]
	point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
	color3f[] primvars:displayColor = [(1, 0, 0), (0, 1, 0), (0, 0, 1)] (interpolation = "vertex")
	float[] primvars:displayOpacity = [0.5] (interpolation = "constant")
}
"#,
	);
	let colors = mesh.colors.as_ref().expect("vertex colors");
	assert_eq!(colors[0].0, [255, 0, 0, 128]);
	assert_eq!(colors[2].0, [0, 0, 255, 128]);
	assert_eq!(mesh.normals[0], Vec3::new(0.0, 0.0, 1.0), "catmullClark default: smooth normals");
}

#[test]
fn transform_ops_reset_and_invert() {
	let mesh = usda(&format!(
		r#"#usda 1.0
def Xform "P" {{
	double3 xformOp:translate = (10, 0, 0)
	uniform token[] xformOpOrder = ["xformOp:translate"]
	def Xform "C" {{
		double3 xformOp:translate:pivot = (1, 0, 0)
		float xformOp:rotateZ = 90
		uniform token[] xformOpOrder = ["xformOp:translate:pivot", "xformOp:rotateZ", "!invert!xformOp:translate:pivot"]
		def Mesh "M" {{
			int[] faceVertexCounts = [3]
			int[] faceVertexIndices = [0, 1, 2]
			point3f[] points = [(2, 0, 0), (3, 0, 0), (2, 1, 0)]
		}}
	}}
	def Xform "R" {{
		double3 xformOp:translate = (0, 5, 0)
		uniform token[] xformOpOrder = ["!resetXformStack!", "xformOp:translate"]
		def Mesh "M" {{ {TRI} }}
	}}
	def Xform "E" {{
		float3 xformOp:rotateXYZ = (90, 0, 90)
		float3 xformOp:scale = (2, 2, 2)
		uniform token[] xformOpOrder = ["xformOp:rotateXYZ", "xformOp:scale"]
		def Mesh "M" {{
			int[] faceVertexCounts = [3]
			int[] faceVertexIndices = [0, 1, 2]
			point3f[] points = [(100, 0, 0), (100, 1, 0), (100, 0, 1)]
		}}
	}}
	def Xform "Q" {{
		quatf xformOp:orient = (0.70710677, 0, 0.70710677, 0)
		matrix4d xformOp:transform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 7, 1) )
		uniform token[] xformOpOrder = ["xformOp:orient", "xformOp:transform"]
		def Mesh "M" {{ {TRI} }}
	}}
}}
"#
	));
	// Pivot rotation: (2,0,0) → (1,1,0), then the parent's +10.
	assert!(has_point(&mesh, Vec3::new(11.0, 1.0, 0.0)));
	assert!(has_point(&mesh, Vec3::new(11.0, 2.0, 0.0)));
	// Reset: the parent's translation is ignored.
	assert!(has_point(&mesh, Vec3::new(0.0, 5.0, 0.0)));
	assert!(has_point(&mesh, Vec3::new(1.0, 5.0, 0.0)));
	// rotateXYZ applies X first, then Z; scale before rotation:
	// (100,0,0) → (200,0,0) → Rx (200,0,0) → Rz (0,200,0), +10 x.
	assert!(has_point(&mesh, Vec3::new(10.0, 200.0, 0.0)));
	// (100,1,0) → (200,2,0) → Rx (200,0,2) → Rz (0,200,2).
	assert!(has_point(&mesh, Vec3::new(10.0, 200.0, 2.0)));
	// The transform op moves z by 7 first, then orient turns 90° about Y:
	// (1,0,0) → (1,0,7) → (7,0,-1).
	assert!(has_point(&mesh, Vec3::new(17.0, 0.0, -1.0)));
}

#[test]
fn z_up_stage_turns_y_up() {
	let mesh = usda(
		r#"#usda 1.0
(
	upAxis = "Z"
)
def Mesh "M" {
	int[] faceVertexCounts = [3]
	int[] faceVertexIndices = [0, 1, 2]
	point3f[] points = [(0, 0, 1), (1, 0, 1), (0, 1, 1)]
}
"#,
	);
	assert!(has_point(&mesh, Vec3::new(0.0, 1.0, 0.0)), "+Z becomes +Y");
	assert!(has_point(&mesh, Vec3::new(0.0, 1.0, -1.0)), "+Y becomes -Z");
}

#[test]
fn left_handed_meshes_rewind() {
	let mesh = usda(&format!(
		"#usda 1.0\ndef Mesh \"M\" {{ {TRI} uniform token orientation = \"leftHanded\" uniform \
		 token subdivisionScheme = \"catmullClark\" }}"
	));
	let c = corners(&mesh);
	assert_eq!(c, [Vec3::ZERO, Vec3::new(0.0, 1.0, 0.0), Vec3::new(1.0, 0.0, 0.0)]);
	assert_eq!(mesh.normals[0], Vec3::new(0.0, 0.0, -1.0), "smooth normals follow the front face");
	// A mirroring transform rewinds a left-handed mesh back.
	let mirrored = usda(&format!(
		"#usda 1.0\ndef Mesh \"M\" {{ {TRI} uniform token orientation = \"leftHanded\" float3 \
		 xformOp:scale = (-1, 1, 1) uniform token[] xformOpOrder = [\"xformOp:scale\"] }}"
	));
	assert_eq!(corners(&mirrored), [
		Vec3::ZERO,
		Vec3::new(-1.0, 0.0, 0.0),
		Vec3::new(0.0, 1.0, 0.0)
	]);
}

#[test]
fn sublayers_references_and_payloads_compose() {
	let root = r#"#usda 1.0
(
	subLayers = [@sub.usda@ (offset = 0; scale = 1)]
)
def Xform "World" {
	def "Ref" (
		prepend references = @parts/asset.usda@
	) {
	}
	def "Pay" (
		payload = @parts/asset.usda@</Tri>
	) {
		double3 xformOp:translate = (10, 0, 0)
		uniform token[] xformOpOrder = ["xformOp:translate"]
	}
	def "Internal" (
		references = </World/Src>
	) {
	}
	over "Src" {
		def Mesh "Inner" {
			int[] faceVertexCounts = [3]
			int[] faceVertexIndices = [0, 1, 2]
			point3f[] points = [(0, 0, 50), (1, 0, 50), (0, 1, 50)]
		}
	}
}
"#;
	let asset = format!("#usda 1.0\n(\n\tdefaultPrim = \"Tri\"\n)\ndef Mesh \"Tri\" {{ {TRI} }}\n");
	let sub = r#"#usda 1.0
over "World" {
	def Mesh "FromSub" {
		int[] faceVertexCounts = [3]
		int[] faceVertexIndices = [0, 1, 2]
		point3f[] points = [(0, 0, -5), (1, 0, -5), (0, 1, -5)]
	}
}
"#;
	let first = usda(root);
	assert_eq!(first.requires, ["sub.usda", "parts/asset.usda"]);
	assert_eq!(first.stats.triangles, 1, "only the internal reference is drawn yet");
	assert!(has_point(&first, Vec3::new(0.0, 0.0, 50.0)));
	let all = usda_with(root, &files(&[("sub.usda", sub), ("parts/asset.usda", asset.as_str())]));
	assert!(all.requires.is_empty());
	assert_eq!(all.stats.triangles, 4);
	assert!(
		has_point(&all, Vec3::new(10.0, 0.0, 0.0)),
		"the payload sits under its prim's transform"
	);
	assert!(has_point(&all, Vec3::new(0.0, 0.0, -5.0)), "the sublayer's prim");
	let mut absent = Files::default();
	absent.mark_absent("sub.usda");
	absent.mark_absent("parts/asset.usda");
	let without = usda_with(root, &absent);
	assert!(without.requires.is_empty());
	assert!(without.stats.skipped >= 2);
}

#[test]
fn variant_selections_pick_their_variant() {
	let mesh = usda(
		r#"#usda 1.0
def Xform "Thing" (
	variants = {
		string shape = "tri"
	}
	prepend variantSets = "shape"
) {
	variantSet "shape" = {
		"quad" {
			def Mesh "Quad" {
				int[] faceVertexCounts = [4]
				int[] faceVertexIndices = [0, 1, 2, 3]
				point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0)]
			}
		}
		"tri" {
			def Mesh "Tri" {
				int[] faceVertexCounts = [3]
				int[] faceVertexIndices = [0, 1, 2]
				point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
			}
		}
	}
}
def "Quad" (
	references = </Thing>
	variants = {
		string shape = "quad"
	}
) {
}
def "Unselected" (
	references = </Thing>
	variants = {
		string shape = ""
	}
) {
}
"#,
	);
	// Thing: the tri; Quad: its stronger selection; Unselected: nothing.
	assert_eq!(mesh.stats.triangles, 3);
	assert_eq!(mesh.stats.faces, 2);
}

#[test]
fn instances_ignore_local_opinions_below_them() {
	let mesh = usda(&format!(
		r#"#usda 1.0
class "Proto" {{
	def Mesh "M" {{ {TRI} }}
}}
def "A" (
	instanceable = true
	references = </Proto>
) {{
	over "M" {{
		point3f[] points = [(9, 9, 9), (9, 9, 9), (9, 9, 9)]
	}}
}}
def "B" (
	instanceable = true
	references = </Proto>
) {{
	double3 xformOp:translate = (5, 0, 0)
	uniform token[] xformOpOrder = ["xformOp:translate"]
}}
def "Off" (
	active = false
	references = </Proto>
) {{
}}
def "Hidden" (
	references = </Proto>
) {{
	token visibility = "invisible"
}}
"#
	));
	assert_eq!(mesh.stats.triangles, 2, "the class, inactive and invisible prims are not drawn");
	assert!(!has_point(&mesh, Vec3::new(9.0, 9.0, 9.0)));
	assert!(has_point(&mesh, Vec3::new(5.0, 0.0, 0.0)));
}

#[test]
fn point_instancers_copy_their_prototypes() {
	let mesh = usda(&format!(
		r#"#usda 1.0
def PointInstancer "PI" {{
	rel prototypes = [</PI/Protos/Tri>]
	int[] protoIndices = [0, 0, 0]
	point3f[] positions = [(0, 0, 0), (10, 0, 0), (20, 0, 0)]
	quath[] orientations = [(1, 0, 0, 0), (1, 0, 0, 0), (0.70710677, 0, 0, 0.70710677)]
	float3[] scales = [(1, 1, 1), (1, 1, 1), (2, 2, 2)]
	int64[] invisibleIds = [1]
	def Scope "Protos" {{
		def Mesh "Tri" {{ {TRI} }}
	}}
}}
"#
	));
	assert_eq!(mesh.stats.triangles, 2, "one instance hidden, prototypes not drawn directly");
	assert!(has_point(&mesh, Vec3::new(1.0, 0.0, 0.0)));
	assert!(!has_point(&mesh, Vec3::new(11.0, 0.0, 0.0)));
	// Scaled by 2 and turned 90° about Z: (1,0,0) → (0,2,0), then +20 x.
	assert!(has_point(&mesh, Vec3::new(20.0, 2.0, 0.0)));
}

#[test]
fn point_instancer_with_only_itself_as_prototype_is_empty() {
	let layer = br#"#usda 1.0
def PointInstancer "A" {
	rel prototypes = [</A>]
	int[] protoIndices = [0]
}
"#;
	assert!(matches!(
		parse(Format::Usd, layer, Input::Complete, &Files::default()),
		Err(Error::Empty)
	));
}

#[test]
fn point_instancers_skip_only_the_cyclic_prototype() {
	let mesh = usda(&format!(
		r#"#usda 1.0
def PointInstancer "A" {{
	rel prototypes = [</B>, </A/Tri>]
	int[] protoIndices = [0, 1]
	point3f[] positions = [(10, 0, 0), (1, 0, 0)]
	def Mesh "Tri" {{ {TRI} }}
}}
def PointInstancer "B" {{
	rel prototypes = [</A>, </A/Tri>]
	int[] protoIndices = [0, 1]
	point3f[] positions = [(20, 0, 0), (2, 0, 0)]
}}
"#
	));
	// A and B each draw the shared triangle directly and through the other.
	assert_eq!(mesh.stats.skipped, 2);
	assert_eq!(mesh.stats.triangles, 4);
	for x in [1.0, 2.0, 12.0, 21.0] {
		assert!(has_point(&mesh, Vec3::new(x, 1.0, 0.0)));
	}
}

#[test]
fn point_instancer_cycle_checks_only_visited_ancestors() {
	let mesh = usda(&format!(
		r#"#usda 1.0
def PointInstancer "A" {{
	rel prototypes = [</B/Group>]
	int[] protoIndices = [0]
	point3f[] positions = [(10, 0, 0)]
}}
def PointInstancer "B" {{
	rel prototypes = [</B/Tri>]
	int[] protoIndices = [0]
	def Mesh "Tri" {{ {TRI} }}
	def Xform "Group" {{
		def PointInstancer "Nested" {{
			rel prototypes = [</B/Group>, </B>]
			int[] protoIndices = [0, 1]
			point3f[] positions = [(100, 0, 0), (2, 0, 0)]
		}}
	}}
}}
"#
	));
	// A entered Group directly. Group is active, but B is not.
	assert_eq!(mesh.stats.skipped, 1);
	assert_eq!(mesh.stats.triangles, 2);
	assert!(has_point(&mesh, Vec3::ZERO));
	assert!(has_point(&mesh, Vec3::new(12.0, 0.0, 0.0)));
}

#[test]
fn prototype_ancestor_can_draw_a_standin_instead_of_recursing() {
	let mesh = usda(
		r#"#usda 1.0
def Xform "Group" (kind = "component") {
 def PointInstancer "PI" {
 uniform token model:drawMode = "origin"
 rel prototypes = [</Group>]
 int[] protoIndices = [0]
 point3f[] positions = [(0,0,0)]
 }
}
"#,
	);
	assert_eq!(mesh.stats.lines, 3);
	assert_eq!(mesh.stats.skipped, 0);
}

#[test]
fn point_instancer_limits_deep_chains_but_keeps_shallow_instances() {
	use std::fmt::Write as _;

	let mut text = String::from(
		r#"#usda 1.0
def PointInstancer "PI" {
	rel prototypes = [</PI/P0>, </PI/P1>]
	int[] protoIndices = [0, 1]
	point3f[] positions = [(0, 0, 0), (6, 0, 0)]
"#,
	);
	// The initial jump into P0 or P1 makes 17 or 16 jumps in total.
	for i in 0..16 {
		writeln!(
			text,
			r#"def PointInstancer "P{i}" {{
	rel prototypes = [</PI/P{}>]
	int[] protoIndices = [0]
}}"#,
			i + 1
		)
		.unwrap();
	}
	writeln!(text, r#"def Mesh "P16" {{ {TRI} }} }}"#).unwrap();
	let mesh = usda(&text);
	assert_eq!(mesh.stats.skipped, 1);
	assert_eq!(mesh.stats.triangles, 1);
	assert!(has_point(&mesh, Vec3::new(6.0, 0.0, 0.0)));
}

#[test]
fn preview_surface_with_uv_texture_and_transform() {
	let mesh = usda(
		r#"#usda 1.0
def Mesh "M" (
	prepend apiSchemas = ["MaterialBindingAPI"]
) {
	int[] faceVertexCounts = [3]
	int[] faceVertexIndices = [0, 1, 2]
	point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
	texCoord2f[] primvars:uvs = [(0, 0), (1, 0), (0, 1)] (interpolation = "vertex")
	rel material:binding = </Looks/Mat>
}
def Scope "Looks" {
	def Material "Mat" {
		string inputs:stName = "uvs"
		token outputs:surface.connect = </Looks/Mat/PBR.outputs:surface>
		def Shader "PBR" {
			uniform token info:id = "UsdPreviewSurface"
			color3f inputs:diffuseColor.connect = </Looks/Mat/Tex.outputs:rgb>
			float inputs:roughness = 0.25
			float inputs:metallic = 1
			float inputs:opacity.connect = </Looks/Mat/Tex.outputs:a>
			float inputs:opacityThreshold = 0.5
			normal3f inputs:normal.connect = </Looks/Mat/Normal.outputs:rgb>
			color3f inputs:emissiveColor = (0.5, 0.5, 0.5)
			token outputs:surface
		}
		def Shader "Tex" {
			uniform token info:id = "UsdUVTexture"
			asset inputs:file = @textures/wood.png@
			token inputs:wrapS = "mirror"
			token inputs:wrapT = "clamp"
			float2 inputs:st.connect = </Looks/Mat/Xf.outputs:result>
			float3 outputs:rgb
			float outputs:a
		}
		def Shader "Xf" {
			uniform token info:id = "UsdTransform2d"
			float2 inputs:in.connect = </Looks/Mat/Reader.outputs:result>
			float inputs:rotation = 90
			float2 inputs:scale = (2, 3)
			float2 inputs:translation = (0.5, 0.25)
			float2 outputs:result
		}
		def Shader "Reader" {
			uniform token info:id = "UsdPrimvarReader_float2"
			string inputs:varname.connect = </Looks/Mat.inputs:stName>
			float2 outputs:result
		}
		def Shader "Normal" {
			uniform token info:id = "UsdUVTexture"
			asset inputs:file = @n.png@
			float4 inputs:scale = (2, 2, 2, 1)
			float4 inputs:bias = (-1, -1, -1, 0)
			float3 outputs:rgb
		}
	}
}
"#,
	);
	assert_eq!(mesh.materials.len(), 1);
	let m = &mesh.materials[0];
	let diffuse = m.diffuse_map.as_ref().expect("diffuse map");
	let MapSource::Files(paths) = &diffuse.source else {
		panic!("a file map");
	};
	assert_eq!(paths[0], "textures/wood.png");
	assert_eq!(diffuse.wrap, [Wrap::Mirror, Wrap::Clamp]);
	assert_eq!(diffuse.scale, Vec2::new(2.0, 3.0));
	assert!((diffuse.rotation - std::f32::consts::FRAC_PI_2).abs() < 1e-6);
	assert_eq!(diffuse.offset, Vec2::new(0.5, 0.25));
	assert_eq!(diffuse.uv_set, 0);
	assert_eq!(m.diffuse, Some([1.0; 3]));
	let opacity = m.opacity_map.as_ref().expect("opacity from the alpha");
	assert_eq!(opacity.channel, Some(Channel::A));
	assert_eq!(m.alpha_mode, AlphaMode::Mask(0.5));
	let pbr = m.pbr.expect("physically based");
	assert_eq!(pbr.roughness, 0.25);
	assert_eq!(pbr.metallic, 1.0);
	assert_eq!(m.normal_scale, Vec2::splat(1.0));
	assert!(
		matches!(&m.normal_map, Some(Map { source: MapSource::Files(p), .. }) if p[0] == "n.png")
	);
	let e = m.emissive.expect("emissive");
	assert!((e[0] - 0.7354).abs() < 1e-3, "linear 0.5 in sRGB");
	assert_eq!(mesh.uvs.as_ref().map(|u| u[1]), Some(Vec2::new(1.0, 0.0)), "the reader's primvar");
	assert!(mesh.parts[0].mapped);
}

#[test]
fn normal_map_decodings_flip_single_axes() {
	let material = |scale: &str, bias: &str| {
		let mesh = usda(&format!(
			r#"#usda 1.0
def Mesh "M" {{
	{TRI}
	rel material:binding = </Mat>
}}
def Material "Mat" {{
	token outputs:surface.connect = </Mat/S.outputs:surface>
	def Shader "S" {{
		uniform token info:id = "UsdPreviewSurface"
		normal3f inputs:normal.connect = </Mat/N.outputs:rgb>
		token outputs:surface
	}}
	def Shader "N" {{
		uniform token info:id = "UsdUVTexture"
		asset inputs:file = @n.png@
		float4 inputs:scale = {scale}
		float4 inputs:bias = {bias}
		float3 outputs:rgb
	}}
}}
"#
		));
		mesh.materials[0].normal_scale
	};
	assert_eq!(material("(-2, 2, 2, 1)", "(1, -1, -1, 0)"), Vec2::new(-1.0, 1.0), "reversed x");
	assert_eq!(material("(2, -2, 2, 1)", "(-1, 1, -1, 0)"), Vec2::new(1.0, -1.0), "reversed y");
	assert_eq!(material("(1, 1, 1, 1)", "(0, 0, 0, 0)"), Vec2::new(1.0, 1.0), "undecoded: standard");
	assert_eq!(material("(1, 1, 1, 1)", "(-0.5, -0.5, -0.5, 0)"), Vec2::new(0.5, 0.5), "flattened");
}

#[test]
fn materialx_documents_compose_as_layers() {
	let root = format!(
		r#"#usda 1.0
def Xform "Asset" {{
	def Scope "Materials" (
		references = @looks/look.mtlx@</MaterialX/Materials>
	) {{
	}}
	def Mesh "M" {{
		{TRI}
		texCoord2f[] primvars:st = [(0, 0), (1, 0), (0, 1)] (interpolation = "vertex")
		rel material:binding = </Asset/Materials/M_Gold>
	}}
}}
"#
	);
	let mtlx = r#"<?xml version="1.0"?>
<materialx version="1.38" fileprefix="tex/">
  <nodegraph name="NG">
    <image name="base" type="color3">
      <input name="file" type="filename" value="gold.png" />
      <input name="uaddressmode" type="string" value="mirror" />
    </image>
    <image name="rough" type="float">
      <input name="file" type="filename" value="rough.png" />
    </image>
    <output name="base_out" type="color3" nodename="base" />
    <output name="rough_out" type="float" nodename="rough" />
  </nodegraph>
  <standard_surface name="SR_Gold" type="surfaceshader">
    <input name="base_color" type="color3" nodegraph="NG" output="base_out" />
    <input name="metalness" type="float" value="1" />
    <input name="specular_roughness" type="float" nodegraph="NG" output="rough_out" />
  </standard_surface>
  <surfacematerial name="M_Gold" type="material">
    <input name="surfaceshader" type="surfaceshader" nodename="SR_Gold" />
  </surfacematerial>
</materialx>
"#;
	let first = usda(&root);
	assert_eq!(first.requires, ["looks/look.mtlx"]);
	let mesh = usda_with(&root, &files(&[("looks/look.mtlx", mtlx)]));
	let m = &mesh.materials[mesh.parts[0].material.expect("bound")];
	assert_eq!(m.name, "M_Gold");
	assert_eq!(m.pbr.expect("pbr").metallic, 1.0);
	let base = m.diffuse_map.as_ref().expect("base color map");
	assert!(matches!(&base.source, MapSource::Files(p) if p[0] == "looks/tex/gold.png"));
	assert_eq!(base.wrap[0], Wrap::Mirror);
	let rough = m.roughness_map.as_ref().expect("roughness map");
	assert_eq!(rough.channel, Some(Channel::R));
	assert_eq!(mesh.stats.skipped, 0);
}

#[test]
fn component_draw_modes_draw_stand_ins() {
	let mesh = usda(&format!(
		r#"#usda 1.0
def Xform "Origin" (
	kind = "component"
) {{
	uniform token model:drawMode = "origin"
	def Mesh "M" {{ {TRI} }}
}}
def Xform "Bounds" (
	kind = "component"
) {{
	uniform token model:drawMode = "bounds"
	float3 model:drawModeColor = (1, 0, 0)
	def Mesh "M" {{ {TRI} }}
}}
def Xform "Cards" (
	kind = "component"
) {{
	uniform token model:drawMode = "cards"
	uniform token model:cardGeometry = "box"
	asset model:cardTextureXPos = @x.png@
	def Mesh "M" {{ {TRI} }}
}}
def Xform "NotApplied" {{
	uniform token model:drawMode = "bounds"
	def Mesh "M" {{ {TRI} }}
}}
"#
	));
	assert_eq!(mesh.stats.lines, 3 + 12, "the origin's axes and the box's edges");
	assert_eq!(mesh.stats.triangles, 1 + 4, "the plain prim, then two box sides");
	let red = mesh
		.materials
		.iter()
		.find(|m| m.diffuse == Some([1.0, 0.0, 0.0]))
		.expect("drawModeColor");
	assert!(red.unlit);
	let cards: Vec<_> = mesh
		.materials
		.iter()
		.filter_map(|m| m.diffuse_map.as_ref())
		.collect();
	assert_eq!(cards.len(), 2, "+X and the mirrored -X");
	assert!(cards.iter().any(|map| map.scale == Vec2::new(-1.0, 1.0)));
}

#[test]
fn geom_subsets_get_their_materials() {
	let mesh = usda(
		r#"#usda 1.0
def Mesh "M" {
	int[] faceVertexCounts = [4, 4]
	int[] faceVertexIndices = [0, 1, 2, 3, 1, 4, 5, 2]
	point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0), (2, 0, 0), (2, 1, 0)]
	uniform token subdivisionScheme = "none"
	rel material:binding = </Blue>
	def GeomSubset "Right" {
		uniform token elementType = "face"
		uniform token familyName = "materialBind"
		int[] indices = [1]
		rel material:binding = </Red>
	}
}
def Material "Red" {
	token outputs:surface.connect = </Red/S.outputs:surface>
	def Shader "S" {
		uniform token info:id = "UsdPreviewSurface"
		color3f inputs:diffuseColor = (1, 0, 0)
		token outputs:surface
	}
}
def Material "Blue" {
	token outputs:surface.connect = </Blue/S.outputs:surface>
	def Shader "S" {
		uniform token info:id = "UsdPreviewSurface"
		color3f inputs:diffuseColor = (0, 0, 1)
		token outputs:surface
	}
}
"#,
	);
	assert_eq!(mesh.parts.len(), 2);
	let diffuse = |part: usize| mesh.materials[mesh.parts[part].material.expect("bound")].diffuse;
	assert_eq!(diffuse(0), Some([0.0, 0.0, 1.0]));
	assert_eq!(diffuse(1), Some([1.0, 0.0, 0.0]));
	let red: Vec<Vec3> = mesh.indices
		[mesh.parts[1].range.start as usize..mesh.parts[1].range.end as usize]
		.iter()
		.map(|&i| mesh.positions[i as usize])
		.collect();
	assert!(red.iter().all(|p| p[0] >= 1.0), "the subset's face");
}

#[test]
fn collection_bindings_and_stronger_ancestors() {
	let mesh = usda(&format!(
		r#"#usda 1.0
def Xform "World" (
	prepend apiSchemas = ["CollectionAPI:shiny", "MaterialBindingAPI"]
) {{
	rel collection:shiny:includes = [</World/B>]
	rel material:binding:collection:shiny = [</World.collection:shiny>, </Gold>]
	def Mesh "A" {{ {TRI} rel material:binding = </Plain> }}
	def Mesh "B" {{ {TRI} rel material:binding = </Plain> }}
	def Xform "Forced" (
		prepend apiSchemas = ["MaterialBindingAPI"]
	) {{
		rel material:binding = </Gold> (
			bindMaterialAs = "strongerThanDescendants"
		)
		def Mesh "C" {{ {TRI} rel material:binding = </Plain> }}
	}}
}}
def Material "Gold" {{
	token outputs:surface.connect = </Gold/S.outputs:surface>
	def Shader "S" {{
		uniform token info:id = "UsdPreviewSurface"
		float inputs:metallic = 1
		token outputs:surface
	}}
}}
def Material "Plain" {{
	token outputs:surface.connect = </Plain/S.outputs:surface>
	def Shader "S" {{
		uniform token info:id = "UsdPreviewSurface"
		float inputs:metallic = 0
		token outputs:surface
	}}
}}
"#
	));
	let metallic: Vec<f32> = mesh
		.parts
		.iter()
		.map(|p| {
			mesh.materials[p.material.expect("bound")]
				.pbr
				.expect("pbr")
				.metallic
		})
		.collect();
	// A keeps its own; B's collection binding on World is nearer than
	// nothing but weaker than its own direct one; C's ancestor is stronger.
	assert_eq!(mesh.stats.triangles, 3);
	assert!(metallic.contains(&0.0));
	assert!(metallic.contains(&1.0));
	let gold = mesh
		.parts
		.iter()
		.find(|p| mesh.materials[p.material.unwrap_or(0)].name == "Gold")
		.expect("gold");
	assert_eq!(gold.range.len(), 3, "only C: B's own direct binding is nearer than World's");
}

#[test]
fn implicit_gprims_curves_and_points() {
	let mesh = usda(
		r#"#usda 1.0
def Cube "C" { double size = 2 }
def Sphere "S" { double radius = 0.5 }
def Cone "K" { double height = 1  uniform token axis = "Y" }
def Capsule "P" { }
def Cylinder "Y" { }
def Plane "L" { }
def BasisCurves "Curve" {
	uniform token type = "linear"
	int[] curveVertexCounts = [3]
	point3f[] points = [(0, 0, 0), (1, 0, 0), (1, 1, 0)]
}
def BasisCurves "Bezier" {
	uniform token type = "cubic"
	uniform token basis = "bezier"
	int[] curveVertexCounts = [4]
	point3f[] points = [(0, 0, 0), (0, 1, 0), (1, 1, 0), (1, 0, 0)]
}
def Points "Pts" {
	point3f[] points = [(0, 0, 0), (5, 5, 5)]
	float[] widths = [1, 1]
}
"#,
	);
	assert!(mesh.stats.triangles > 12);
	assert_eq!(mesh.stats.lines, 2 + super::shapes::CURVE_STEPS);
	assert_eq!(mesh.stats.points, 2);
	assert!(has_point(&mesh, Vec3::new(1.0, 1.0, 1.0)), "the cube's corner");
	assert!(has_point(&mesh, Vec3::new(0.0, -0.5, 1.0)), "the cone's base ring around Y");
	assert!(mesh.parts.iter().any(|p| p.primitive == Primitive::Lines));
}

#[test]
fn cameras_set_the_viewpoint() {
	let mesh = usda(&format!(
		r#"#usda 1.0
def Camera "Cam" {{
	float focalLength = 24
	float horizontalAperture = 36
	float verticalAperture = 24
	double3 xformOp:translate = (0, 0, 10)
	uniform token[] xformOpOrder = ["xformOp:translate"]
}}
def Mesh "M" {{ {TRI} }}
"#
	));
	let view = mesh.viewpoint.expect("camera");
	assert_eq!(view.position.to_array(), [0.0, 0.0, 10.0]);
	assert_eq!(view.direction.to_array(), [0.0, 0.0, -1.0]);
	assert_eq!(view.up.to_array(), [0.0, 1.0, 0.0]);
	assert!((view.fov - 2.0 * (12.0f32 / 24.0).atan()).abs() < 1e-5);
}

#[test]
fn time_samples_show_the_start_time_or_the_earliest() {
	let samples = |start: &str| {
		usda(&format!(
			r#"#usda 1.0
(
	{start}
)
def Mesh "M" {{
	{TRI}
	double3 xformOp:translate.timeSamples = {{
		10: (0, 0, 0),
		20: (10, 0, 0),
	}}
	uniform token[] xformOpOrder = ["xformOp:translate"]
}}
"#
		))
	};
	assert!(has_point(&samples("startTimeCode = 15"), Vec3::new(5.0, 0.0, 0.0)));
	assert!(has_point(&samples(""), Vec3::new(0.0, 0.0, 0.0)));
	assert!(!has_point(&samples(""), Vec3::new(10.0, 0.0, 0.0)));
}

#[test]
fn skinned_meshes_draw_at_the_animation_pose() {
	let mesh = usda(
		r#"#usda 1.0
def SkelRoot "Root" (
	prepend apiSchemas = ["SkelBindingAPI"]
) {
	rel skel:skeleton = </Root/Skel>
	def Skeleton "Skel" {
		uniform token[] joints = ["hip"]
		uniform matrix4d[] bindTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )]
		uniform matrix4d[] restTransforms = [( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (0, 0, 0, 1) )]
		rel skel:animationSource = </Root/Skel/Anim>
		def SkelAnimation "Anim" {
			uniform token[] joints = ["hip"]
			float3[] translations = [(0, 3, 0)]
			quatf[] rotations = [(1, 0, 0, 0)]
			half3[] scales = [(1, 1, 1)]
		}
	}
	def Mesh "M" {
		int[] faceVertexCounts = [3]
		int[] faceVertexIndices = [0, 1, 2]
		point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
		int[] primvars:skel:jointIndices = [0, 0, 0] (interpolation = "vertex" elementSize = 1)
		float[] primvars:skel:jointWeights = [1, 1, 1] (interpolation = "vertex" elementSize = 1)
	}
}
"#,
	);
	assert!(has_point(&mesh, Vec3::new(0.0, 3.0, 0.0)), "the joint moved the mesh up by 3");
	assert!(has_point(&mesh, Vec3::new(1.0, 3.0, 0.0)));
}

#[test]
fn partial_layers_draw_complete_prims_only() {
	let text = format!(
		"#usda 1.0\ndef Xform \"W\" {{\n\tdef Mesh \"A\" {{ {TRI} }}\n\tdef Mesh \"B\" \
		 {{\n\t\tint[] faceVertexCounts = [3]\n\t\tpoint3f[] points = [(0, 0, 0), (1, 0"
	);
	let mesh =
		parse(Format::Usd, text.as_bytes(), Input::Partial, &Files::default()).expect("partial");
	assert_eq!(mesh.stats.triangles, 1);
	assert_eq!(mesh.stats.skipped, 0);
}

#[test]
fn malformed_inputs_fail_without_panicking() {
	assert!(matches!(
		parse(
			Format::Usd,
			b"#usda 1.0\ndef Mesh \"M\" { int[] x = [1, 2",
			Input::Complete,
			&Files::default()
		),
		Err(Error::Malformed(_) | Error::Empty)
	));
	assert!(matches!(
		parse(Format::Usd, b"PXR-USDC", Input::Complete, &Files::default()),
		Err(Error::Malformed(_))
	));
	let mut header = b"PXR-USDC\x00\x08\x00\x00\x00\x00\x00\x00".to_vec();
	header.extend_from_slice(&u64::MAX.to_le_bytes());
	header.resize(88, 0);
	assert!(matches!(
		parse(Format::Usd, &header, Input::Complete, &Files::default()),
		Err(Error::Malformed(_))
	));
	let mut old = header.clone();
	old[9] = 3;
	assert!(matches!(
		parse(Format::Usd, &old, Input::Complete, &Files::default()),
		Err(Error::Unsupported(_))
	));
	// Every truncation and byte flip of a valid crate file reads or fails
	// cleanly.
	let good = crate_triangle();
	for len in (0..good.len()).step_by(7) {
		let _ = parse(Format::Usd, &good[..len], Input::Complete, &Files::default());
	}
	for at in 0..good.len() {
		let mut bad = good.clone();
		bad[at] ^= 0xa5;
		let _ = parse(Format::Usd, &bad, Input::Complete, &Files::default());
	}
	// Faces naming missing points are skipped.
	let mesh = usda(&format!(
		"#usda 1.0\ndef Mesh \"M\" {{ {TRI} }}\ndef Mesh \"N\" {{ int[] faceVertexCounts = [3, 3] \
		 int[] faceVertexIndices = [0, 1, 9, 0, 1, 2] point3f[] points = [(0,0,0),(1,0,0),(0,1,0)] \
		 }}"
	));
	assert_eq!(mesh.stats.triangles, 2);
	assert_eq!(mesh.stats.skipped, 1);
}

#[test]
fn text_values_lists_and_dictionaries() {
	let mut names = Names::default();
	let parsed = text::parse(
		br#"#usda 1.0
(
	"layer doc"
	customLayerData = {
		string creator = "test"
		dictionary nested = {
			int[] values = [1, 2]
		}
	}
	relocates = {
		</A>: </B>
	}
)
def "P" (
	add references = [@a.usda@ (offset = 2; scale = 0.5), </Q>]
	delete inherits = </C>
	customData = { bool flag = true }
)
{
	custom float3 v = (1, 2, 3e1)
	quatd q = (1, 2, 3, 4)
	string s = """multi
line"""
	asset a = @@@weird@name@@@
	rel r
	prepend rel r = [</X>, </Y>]
}
"#,
		false,
		&mut names,
	)
	.expect("parses");
	let layer = parsed.layer;
	assert!(!parsed.damaged);
	let p = layer.specs[layer.specs[0].children[0] as usize].clone();
	let Some(super::layer::Value::RefOp(op)) = super::layer::field(&p.fields, "references") else {
		panic!("references");
	};
	assert_eq!(op.added.len(), 2);
	assert_eq!(op.added[0].offset, 2.0);
	assert_eq!(op.added[0].scale, 0.5);
	assert_eq!(&*op.added[1].path, "/Q");
	let value =
		|name: &str| super::layer::field(&p.property(name).expect(name).fields, "default").cloned();
	assert_eq!(value("v"), Some(super::layer::Value::Tuple(vec![1.0, 2.0, 30.0])));
	assert_eq!(value("q"), Some(super::layer::Value::Tuple(vec![2.0, 3.0, 4.0, 1.0])), "x y z w");
	assert_eq!(value("s"), Some(super::layer::Value::Token("multi\nline".into())));
	assert_eq!(value("a"), Some(super::layer::Value::Asset("weird@name".into())));
	let Some(super::layer::Value::PathOp(targets)) =
		super::layer::field(&p.property("r").expect("r").fields, "targetPaths")
	else {
		panic!("targets");
	};
	assert_eq!(targets.prepended.len(), 2);
}

/// USD integer coding: the most common delta, two-bit codes, then the
/// other deltas as i8/i16/i32.
fn encode_ints(values: &[i32]) -> Vec<u8> {
	let mut deltas = Vec::with_capacity(values.len());
	let mut prev = 0i32;
	for &v in values {
		deltas.push(v.wrapping_sub(prev));
		prev = v;
	}
	let mut counts = std::collections::BTreeMap::new();
	for &d in &deltas {
		*counts.entry(d).or_insert(0) += 1;
	}
	let common = counts
		.iter()
		.max_by_key(|(_, c)| **c)
		.map_or_default(|(d, _)| *d);
	let mut out = common.to_le_bytes().to_vec();
	let mut codes = vec![0u8; values.len().div_ceil(4)];
	let mut rest = Vec::new();
	for (i, &d) in deltas.iter().enumerate() {
		let code = if d == common {
			0
		} else if let Ok(b) = i8::try_from(d) {
			rest.extend(b.to_le_bytes());
			1
		} else if let Ok(h) = i16::try_from(d) {
			rest.extend(h.to_le_bytes());
			2
		} else {
			rest.extend(d.to_le_bytes());
			3
		};
		codes[i / 4] |= code << (2 * (i % 4));
	}
	out.extend(codes);
	out.extend(rest);
	out
}

/// `TfFastCompression` of `data`: one LZ4 block.
fn fast(data: &[u8]) -> Vec<u8> {
	let mut out = vec![0u8];
	out.extend(lz4_flex::block::compress(data));
	out
}

/// A crate file under construction (version 0.8.0).
struct Writer {
	/// The file so far (value data after the 88-byte header).
	file:   Vec<u8>,
	/// Tokens.
	tokens: Vec<String>,
	/// Fields: token, representation.
	fields: Vec<(i32, u64)>,
	/// Field sets (−1 separated).
	sets:   Vec<i32>,
	/// Specs: path, field set, type.
	specs:  Vec<(i32, i32, i32)>,
}

impl Writer {
	/// An empty file with the token `""` first (token 0 never names a
	/// property: its negation would be ambiguous).
	fn new() -> Self {
		let mut w = Self {
			file:   vec![0; 88],
			tokens: Vec::new(),
			fields: Vec::new(),
			sets:   Vec::new(),
			specs:  Vec::new(),
		};
		w.token("");
		w
	}

	/// Token index of `s`.
	fn token(&mut self, s: &str) -> u32 {
		if let Some(at) = self.tokens.iter().position(|t| t == s) {
			return at as u32;
		}
		self.tokens.push(s.to_owned());
		(self.tokens.len() - 1) as u32
	}

	/// Appends value data; returns its offset.
	fn blob(&mut self, bytes: &[u8]) -> u64 {
		let at = self.file.len() as u64;
		self.file.extend_from_slice(bytes);
		at
	}

	/// An inlined token value.
	fn inline_token(&mut self, s: &str) -> u64 {
		rep(11, false, true, false, u64::from(self.token(s)))
	}

	/// A `float3[]`/`float2[]` array (type 24/20).
	fn floats(&mut self, ty: u8, values: &[f32], width: usize) -> u64 {
		let mut b = ((values.len() / width) as u64).to_le_bytes().to_vec();
		for v in values {
			b.extend(v.to_le_bytes());
		}
		rep(ty, true, false, false, self.blob(&b))
	}

	/// An `int[]`, compressed from 16 values on.
	fn ints(&mut self, values: &[i32]) -> u64 {
		let mut b = (values.len() as u64).to_le_bytes().to_vec();
		let compressed = values.len() >= 16;
		if compressed {
			let packed = fast(&encode_ints(values));
			b.extend((packed.len() as u64).to_le_bytes());
			b.extend(packed);
		} else {
			for v in values {
				b.extend(v.to_le_bytes());
			}
		}
		rep(3, true, false, compressed, self.blob(&b))
	}

	/// A token array or vector.
	fn tokens(&mut self, ty: u8, array: bool, values: &[&str]) -> u64 {
		let mut b = (values.len() as u64).to_le_bytes().to_vec();
		for v in values {
			let t = self.token(v);
			b.extend(t.to_le_bytes());
		}
		rep(ty, array, false, false, self.blob(&b))
	}

	/// A field; returns its index.
	fn field(&mut self, name: &str, rep: u64) -> i32 {
		let t = self.token(name) as i32;
		self.fields.push((t, rep));
		(self.fields.len() - 1) as i32
	}

	/// A spec of `kind` at path index `path` with `fields`.
	fn spec(&mut self, path: i32, kind: i32, fields: &[i32]) {
		let set = self.sets.len() as i32;
		self.sets.extend_from_slice(fields);
		self.sets.push(-1);
		self.specs.push((path, set, kind));
	}

	/// The finished file: `paths` are (path index, element token, jump) in
	/// depth-first order.
	fn finish(mut self, paths: &[(i32, i32, i32)]) -> Vec<u8> {
		let ints = |out: &mut Vec<u8>, values: &[i32]| {
			let packed = fast(&encode_ints(values));
			out.extend((packed.len() as u64).to_le_bytes());
			out.extend(packed);
		};
		let mut sections: Vec<(&str, u64, u64)> = Vec::new();
		// TOKENS
		let start = self.file.len() as u64;
		let mut text = Vec::new();
		for t in &self.tokens {
			text.extend(t.as_bytes());
			text.push(0);
		}
		let packed = fast(&text);
		let mut s = Vec::new();
		s.extend((self.tokens.len() as u64).to_le_bytes());
		s.extend((text.len() as u64).to_le_bytes());
		s.extend((packed.len() as u64).to_le_bytes());
		s.extend(packed);
		self.file.extend(&s);
		sections.push(("TOKENS", start, s.len() as u64));
		// STRINGS (none)
		let start = self.file.len() as u64;
		self.file.extend(0u64.to_le_bytes());
		sections.push(("STRINGS", start, 8));
		// FIELDS
		let start = self.file.len() as u64;
		let mut s = (self.fields.len() as u64).to_le_bytes().to_vec();
		ints(&mut s, &self.fields.iter().map(|f| f.0).collect::<Vec<_>>());
		let reps: Vec<u8> = self.fields.iter().flat_map(|f| f.1.to_le_bytes()).collect();
		let packed = fast(&reps);
		s.extend((packed.len() as u64).to_le_bytes());
		s.extend(packed);
		self.file.extend(&s);
		sections.push(("FIELDS", start, s.len() as u64));
		// FIELDSETS
		let start = self.file.len() as u64;
		let mut s = (self.sets.len() as u64).to_le_bytes().to_vec();
		ints(&mut s, &self.sets);
		self.file.extend(&s);
		sections.push(("FIELDSETS", start, s.len() as u64));
		// PATHS
		let start = self.file.len() as u64;
		let mut s = (paths.len() as u64).to_le_bytes().to_vec();
		s.extend((paths.len() as u64).to_le_bytes());
		ints(&mut s, &paths.iter().map(|p| p.0).collect::<Vec<_>>());
		ints(&mut s, &paths.iter().map(|p| p.1).collect::<Vec<_>>());
		ints(&mut s, &paths.iter().map(|p| p.2).collect::<Vec<_>>());
		self.file.extend(&s);
		sections.push(("PATHS", start, s.len() as u64));
		// SPECS
		let start = self.file.len() as u64;
		let mut s = (self.specs.len() as u64).to_le_bytes().to_vec();
		ints(&mut s, &self.specs.iter().map(|p| p.0).collect::<Vec<_>>());
		ints(&mut s, &self.specs.iter().map(|p| p.1).collect::<Vec<_>>());
		ints(&mut s, &self.specs.iter().map(|p| p.2).collect::<Vec<_>>());
		self.file.extend(&s);
		sections.push(("SPECS", start, s.len() as u64));
		// TOC and bootstrap.
		let toc = self.file.len() as u64;
		self.file.extend((sections.len() as u64).to_le_bytes());
		for (name, start, size) in sections {
			let mut n = [0u8; 16];
			n[..name.len()].copy_from_slice(name.as_bytes());
			self.file.extend(n);
			self.file.extend(start.to_le_bytes());
			self.file.extend(size.to_le_bytes());
		}
		self.file[..8].copy_from_slice(b"PXR-USDC");
		self.file[8..11].copy_from_slice(&[0, 8, 0]);
		self.file[16..24].copy_from_slice(&toc.to_le_bytes());
		self.file
	}
}

/// A value representation.
fn rep(ty: u8, array: bool, inlined: bool, compressed: bool, payload: u64) -> u64 {
	(u64::from(array) << 63)
		| (u64::from(inlined) << 62)
		| (u64::from(compressed) << 61)
		| (u64::from(ty) << 48)
		| (payload & ((1 << 48) - 1))
}

/// A crate file (version 0.8.0) holding `defaultPrim` `name`, a Mesh of
/// that name with `points`, `counts` and `indices`; `extra` adds a
/// face-varying `primvars:st`, `subdivisionScheme = "none"` and a
/// translation by (1, 2, 3).
fn crate_mesh(
	name: &str,
	points: &[f32],
	counts: &[i32],
	indices: &[i32],
	st: Option<&[f32]>,
) -> Vec<u8> {
	let mut w = Writer::new();
	let element = |w: &mut Writer, s: &str| w.token(s) as i32;
	// Root.
	let default_prim = w.inline_token(name);
	let up = w.inline_token("Y");
	let children = w.tokens(41, false, &[name]);
	let f = [
		w.field("defaultPrim", default_prim),
		w.field("upAxis", up),
		w.field("primChildren", children),
	];
	w.spec(0, 7, &f);
	// The prim.
	let def = rep(42, false, true, false, 0);
	let mesh = w.inline_token("Mesh");
	let f = [w.field("specifier", def), w.field("typeName", mesh)];
	w.spec(1, 6, &f);
	let mut props: Vec<(&str, Vec<i32>)> = Vec::new();
	let ty = w.inline_token("int[]");
	let v = w.ints(counts);
	props.push(("faceVertexCounts", vec![w.field("typeName", ty), w.field("default", v)]));
	let v = w.ints(indices);
	props.push(("faceVertexIndices", vec![w.field("typeName", ty), w.field("default", v)]));
	let ty = w.inline_token("point3f[]");
	let v = w.floats(24, points, 3);
	props.push(("points", vec![w.field("typeName", ty), w.field("default", v)]));
	if let Some(st) = st {
		let ty = w.inline_token("texCoord2f[]");
		let v = w.floats(20, st, 2);
		let interp = w.inline_token("faceVarying");
		props.push(("primvars:st", vec![
			w.field("typeName", ty),
			w.field("default", v),
			w.field("interpolation", interp),
		]));
		let ty = w.inline_token("token");
		let none = w.inline_token("none");
		let uniform = rep(44, false, true, false, 1);
		props.push(("subdivisionScheme", vec![
			w.field("typeName", ty),
			w.field("default", none),
			w.field("variability", uniform),
		]));
		let ty = w.inline_token("double3");
		let blob = [1.0f64, 2.0, 3.0]
			.iter()
			.flat_map(|v| v.to_le_bytes())
			.collect::<Vec<_>>();
		let at = w.blob(&blob);
		props.push(("xformOp:translate", vec![
			w.field("typeName", ty),
			w.field("default", rep(23, false, false, false, at)),
		]));
		let ty = w.inline_token("token[]");
		let v = w.tokens(11, true, &["xformOp:translate"]);
		props.push(("xformOpOrder", vec![w.field("typeName", ty), w.field("default", v)]));
	} else {
		let ty = w.inline_token("token");
		let none = w.inline_token("none");
		props.push(("subdivisionScheme", vec![w.field("typeName", ty), w.field("default", none)]));
	}
	let mut paths = vec![(0, 0, -1), (1, element(&mut w, name), -1)];
	let count = props.len();
	for (k, (prop, fields)) in props.into_iter().enumerate() {
		let path = 2 + k as i32;
		w.spec(path, 1, &fields);
		let jump = if k + 1 == count { -2 } else { 0 };
		paths.push((path, -element(&mut w, prop), jump));
	}
	w.finish(&paths)
}

/// A crate layer (version 0.8.0) with `defaultPrim = "Tri"` and one
/// triangle mesh `/Tri`: points (0,0,0), (1,0,0), (0,1,0); counts [3];
/// indices [0, 1, 2] — one triangle, three vertices.
pub fn crate_triangle() -> Vec<u8> {
	crate_mesh("Tri", &[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0], &[3], &[0, 1, 2], None)
}

#[test]
fn crate_files_parse_like_their_text_twin() {
	let points = [
		0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 1.0, 0.0, 2.0, 1.0, 0.0,
		0.0, 2.0, 0.0, 1.0, 2.0, 0.0, 2.0, 2.0, 0.0,
	];
	let counts = [4, 4, 4, 4];
	let indices = [0, 1, 4, 3, 1, 2, 5, 4, 3, 4, 7, 6, 4, 5, 8, 7];
	let st: Vec<f32> = (0..32).map(|i| i as f32 / 32.0).collect();
	let binary = crate_mesh("Grid", &points, &counts, &indices, Some(st.as_slice()));
	let fmt = |v: &[f32], w: usize| {
		v.chunks(w)
			.map(|c| format!("({})", c.iter().map(f32::to_string).collect::<Vec<_>>().join(", ")))
			.collect::<Vec<_>>()
			.join(", ")
	};
	let twin = format!(
		r#"#usda 1.0
(
	defaultPrim = "Grid"
	upAxis = "Y"
)
def Mesh "Grid" {{
	int[] faceVertexCounts = [4, 4, 4, 4]
	int[] faceVertexIndices = [{}]
	point3f[] points = [{}]
	texCoord2f[] primvars:st = [{}] (interpolation = "faceVarying")
	uniform token subdivisionScheme = "none"
	double3 xformOp:translate = (1, 2, 3)
	uniform token[] xformOpOrder = ["xformOp:translate"]
}}
"#,
		indices.map(|i| i.to_string()).join(", "),
		fmt(&points, 3),
		fmt(&st, 2),
	);
	let from_crate =
		parse(Format::Usd, &binary, Input::Complete, &Files::default()).expect("crate parses");
	let from_text = usda(&twin);
	assert_eq!(from_crate.stats, from_text.stats);
	assert_eq!(from_crate.positions, from_text.positions);
	assert_eq!(from_crate.indices, from_text.indices);
	assert_eq!(from_crate.normals, from_text.normals);
	assert_eq!(from_crate.uvs, from_text.uvs);
	assert_eq!(from_crate.stats.triangles, 8);
	assert!(has_point(&from_crate, Vec3::new(3.0, 4.0, 3.0)), "translated by (1, 2, 3)");
	let triangle =
		parse(Format::Usd, &crate_triangle(), Input::Complete, &Files::default()).expect("triangle");
	assert_eq!(triangle.stats.triangles, 1);
	assert_eq!(triangle.positions.len(), 3);
}

#[test]
fn crate_layers_compose_as_references() {
	let root = br#"#usda 1.0
def "Ref" (
	references = @tri.usdc@
)
{
	double3 xformOp:translate = (0, 0, 4)
	uniform token[] xformOpOrder = ["xformOp:translate"]
}
"#;
	let mut files = Files::default();
	files.insert("tri.usdc", Arc::from(crate_triangle()));
	let mesh = parse(Format::Usd, root, Input::Complete, &files).expect("parses");
	assert_eq!(mesh.stats.triangles, 1);
	assert!(has_point(&mesh, Vec3::new(1.0, 0.0, 4.0)));
}

#[test]
fn integer_coding_round_trips() {
	let mut names = Names::default();
	let values: Vec<i32> = (0..100)
		.map(|i| (i * 37) % 1000 - 500 + if i == 50 { 70_000 } else { 0 })
		.collect();
	let binary = crate_mesh("M", &[0.0; 9], &[3], &values, None);
	let parsed = usdc::parse(&binary, &mut names).expect("parses");
	let spec = &parsed.layer.specs[parsed.layer.specs[0].children[0] as usize];
	let field =
		super::layer::field(&spec.property("faceVertexIndices").expect("indices").fields, "default");
	assert_eq!(field, Some(&super::layer::Value::Ints(values)));
	assert_eq!(super::usdc::half(0x3c00), 1.0);
	assert_eq!(super::usdc::half(0xc000), -2.0);
	assert_eq!(super::usdc::half(0x0001), 2.0f32.powi(-24));
}
