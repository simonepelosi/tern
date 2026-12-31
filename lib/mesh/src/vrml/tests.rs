use std::{
	f32::consts::{FRAC_PI_2, FRAC_PI_4},
	fmt::Write,
	sync::Arc,
};

use stencil_color::Rgba8;
use stencil_hash::HashMap;
use stencil_math::{Mat3, Mat4, Quat, Vec2, Vec3};

use super::{eval::MAX_SHAPES, geometry::WHITE, syntax::Fields, *};
use crate::{
	Blend, Bounds, Files, Format, LightKind, Lighting, MapSource, Part, Pixels, Primitive,
	Viewpoint, Wrap, parse as parse_any,
};

fn wrl(text: &str) -> Mesh {
	parse_any(Format::Vrml, text.as_bytes(), Input::Complete, &Files::default()).unwrap()
}

fn partial(text: &str) -> Mesh {
	parse_any(Format::Vrml, text.as_bytes(), Input::Partial, &Files::default()).unwrap()
}

#[track_caller]
fn assert_bounds(mesh: &Mesh, min: Vec3, max: Vec3, tolerance: f32) {
	let Bounds { min: lo, max: hi } = mesh.bounds().expect("bounds");
	for k in 0..3 {
		assert!(
			(lo[k] - min[k]).abs() <= tolerance && (hi[k] - max[k]).abs() <= tolerance,
			"bounds {lo:?}..{hi:?}, expected {min:?}..{max:?}"
		);
	}
}

#[track_caller]
fn assert_near(a: Vec3, b: Vec3) {
	assert!((a - b).abs().max_element() < 1e-4, "{a:?} vs {b:?}");
}

#[test]
fn box_under_nested_transforms() {
	let mesh = wrl(
		"#VRML V2.0 utf8\nTransform { translation 10 0 0 children Transform { scale 2 2 2 children \
		 Shape { geometry Box { size 1 2 3 } } } }",
	);
	assert_bounds(&mesh, Vec3::new(9.0, -2.0, -3.0), Vec3::new(11.0, 2.0, 3.0), 1e-5);
	assert_eq!(mesh.stats.faces, 6);
	assert_eq!(mesh.stats.triangles, 12);
	assert_eq!(mesh.stats.skipped, 0);
	// Box faces carry their outward normals.
	assert!(
		mesh
			.normals
			.iter()
			.all(|n| n.to_array().iter().filter(|c| c.abs() == 1.0).count() == 1)
	);
}

#[test]
fn curved_primitives_land_in_place() {
	let sphere =
		wrl("Transform { translation 0 5 0 children Shape { geometry Sphere { radius 1 } } }");
	assert_bounds(&sphere, Vec3::new(-1.0, 4.0, -1.0), Vec3::new(1.0, 6.0, 1.0), 1e-5);
	let n = sphere.normals[sphere.indices[40] as usize];
	assert!((n.length() - 1.0).abs() < 1e-5, "smooth sphere normals");

	let cylinder = wrl(
		"Transform { rotation 0 0 1 1.5707963 children Shape { geometry Cylinder { radius 0.5 \
		 height 4 } } }",
	);
	assert_bounds(&cylinder, Vec3::new(-2.0, -0.5, -0.5), Vec3::new(2.0, 0.5, 0.5), 1e-4);
	// Side (32 quads) + two caps.
	assert_eq!(cylinder.stats.faces, 34);

	// Rotated half a turn around Z about (0, 1, 0): y' = 2 − y.
	let cone = wrl(
		"Transform { center 0 1 0 rotation 0 0 1 3.14159265 children Shape { geometry Cone {} } }",
	);
	assert_bounds(&cone, Vec3::new(-1.0, 1.0, -1.0), Vec3::new(1.0, 3.0, 1.0), 1e-4);

	// Scaling along the scale orientation's X (world Y).
	let scaled = wrl(
		"Transform { scale 2 1 1 scaleOrientation 0 0 1 1.5707963 children Shape { geometry Box {} \
		 } }",
	);
	assert_bounds(&scaled, Vec3::new(-1.0, -2.0, -1.0), Vec3::new(1.0, 2.0, 1.0), 1e-4);
}

#[test]
fn def_use_geometry_and_material() {
	let mesh = wrl(
		"Shape { appearance Appearance { material DEF M Material { diffuseColor 1 0 0 } } geometry \
		 DEF G IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 0 1 0] } coordIndex [0 1 2 \
		 -1] } }
		 Transform { translation 5 0 0 children Shape { appearance Appearance { material USE M } \
		 geometry USE G } }",
	);
	assert_eq!(mesh.stats.triangles, 2);
	assert_eq!(mesh.positions.len(), 6);
	assert_bounds(&mesh, Vec3::splat(0.0), Vec3::new(6.0, 1.0, 0.0), 0.0);
	assert_eq!(mesh.parts, [Part {
		primitive: Primitive::Triangles,
		range:     0..6,
		material:  Some(0),
		mapped:    true,
		scope:     0,
	}]);
	let [m] = &mesh.materials[..] else {
		panic!("{:?}", mesh.materials)
	};
	assert_eq!(m.name, "M");
	assert!(m.defined && !m.unlit);
	assert_eq!(m.diffuse, Some([1.0, 0.0, 0.0]));
}

#[test]
fn materials_share_looks_and_name_themselves() {
	let shape =
		|mat: &str| format!("Shape {{ appearance Appearance {{ {mat} }} geometry Box {{}} }}\n");
	let text = [
		shape("material Material { shininess 0.5 transparency 0.25 specularColor 1 1 1 }"),
		shape("material Material { diffuseColor 0 0 1 emissiveColor 0 0.5 0 }"),
		shape("material Material { shininess 0.5 transparency 0.25 specularColor 1 1 1 }"),
	]
	.concat();
	let mesh = wrl(&text);
	assert_eq!(mesh.parts.len(), 2);
	let [a, b] = &mesh.materials[..] else {
		panic!("{:?}", mesh.materials)
	};
	assert_eq!(a.name, "vrml0");
	assert_eq!(b.name, "vrml1");
	assert_eq!(a.shininess, Some(64.0));
	assert_eq!(a.opacity, 0.75);
	assert_eq!(a.specular, Some([1.0; 3]));
	assert_eq!(a.diffuse, Some([0.8; 3]), "VRML default diffuse");
	assert_eq!(a.emissive, None);
	assert_eq!(b.emissive, Some([0.0, 0.5, 0.0]));
}

#[test]
fn shape_without_material_is_unlit_white() {
	let mesh =
		wrl("Shape { geometry Box {} } Shape { appearance Appearance {} geometry Sphere {} }");
	let [m] = &mesh.materials[..] else {
		panic!("{:?}", mesh.materials)
	};
	assert!(m.unlit && m.defined);
	assert_eq!(m.diffuse, Some([1.0; 3]));
}

#[test]
fn textures_list_local_urls_and_keep_the_material() {
	let mesh = wrl(
		"Shape { appearance Appearance { material Material { diffuseColor 1 0 0 transparency 0.5 } \
		 texture ImageTexture { url [\"http://x.org/a.png\" \"tex/a b.png\" \"b.jpg\"] repeatT \
		 FALSE } } geometry Box {} }",
	);
	let m = &mesh.materials[0];
	let map = m.diffuse_map.as_ref().expect("map");
	assert_eq!(map.source, MapSource::Files(vec!["tex/a b.png".to_owned(), "b.jpg".to_owned()]));
	assert_eq!(map.wrap, [Wrap::Repeat, Wrap::Clamp]);
	assert_eq!(map.blend, Blend::Vrml);
	assert_eq!(m.diffuse, Some([1.0, 0.0, 0.0]), "the authored diffuse stays for the build");
	assert_eq!(m.opacity, 0.5);
	let uvs = mesh.uvs.as_ref().expect("textured shapes have uvs");
	assert!(
		uvs.iter()
			.all(|uv| uv.to_array().iter().all(|c| (0.0..=1.0).contains(c)))
	);
	assert!(wrl("Shape { geometry Box {} }").uvs.is_none());

	// Only remote urls: no texture.
	let remote = wrl(
		"Shape { appearance Appearance { texture ImageTexture { url \"https://x.org/a.png\" repeatS \
		 FALSE } } geometry Box {} }",
	);
	assert!(remote.materials[0].diffuse_map.is_none());
	assert!(remote.uvs.is_none());

	// A Color node still whitens the diffuse under a texture.
	let colored = wrl(
		"Shape { appearance Appearance { material Material { diffuseColor 1 0 0 } texture \
		 ImageTexture { url \"a.png\" repeatS FALSE } } geometry IndexedFaceSet { coord Coordinate \
		 { point [0 0 0, 1 0 0, 0 1 0] } coordIndex [0 1 2] color Color { color [0 1 0] } \
		 colorPerVertex FALSE } }",
	);
	let m = &colored.materials[0];
	assert_eq!(m.diffuse, Some([1.0; 3]));
	assert_eq!(m.diffuse_map.as_ref().map(|map| map.wrap), Some([Wrap::Clamp, Wrap::Repeat]));
}

const QUAD: &str =
	"coord Coordinate { point [0 0 0, 1 0 0, 1 1 0, 0 1 0] } coordIndex [0 1 2 -1 0 2 3 -1]";

#[test]
fn per_face_colors_with_and_without_index() {
	let red = Rgba8::new(255, 0, 0, 255);
	let blue = Rgba8::new(0, 0, 255, 255);
	for (index, first, second) in [("", red, blue), ("colorIndex [1 0]", blue, red)] {
		let mesh = wrl(&format!(
			"Shape {{ geometry IndexedFaceSet {{ {QUAD} colorPerVertex FALSE {index} color Color {{ \
			 color [1 0 0, 0 0 1] }} }} }}"
		));
		let colors = mesh.colors.as_ref().unwrap();
		let face = |f: usize| {
			mesh.indices[f * 3..f * 3 + 3]
				.iter()
				.map(|&i| colors[i as usize])
		};
		assert!(face(0).all(|c| c == first), "{index}");
		assert!(face(1).all(|c| c == second), "{index}");
		assert_eq!(mesh.positions.len(), 6, "shared points split by color");
		let m = &mesh.materials[0];
		assert!(m.unlit);
		assert_eq!(m.diffuse, Some([1.0; 3]));
	}
}

#[test]
fn per_vertex_colors_with_index() {
	let mesh = wrl(
		"Shape { appearance Appearance { material Material { diffuseColor 1 1 0 } } geometry \
		 IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 0 1 0] } coordIndex [0 1 2 -1] \
		 color Color { color [1 0 0, 0 1 0, 0 0 1] } colorIndex [2 1 0 -1] } }",
	);
	let colors = mesh.colors.as_ref().unwrap();
	let at = |point: Vec3| colors[mesh.positions.iter().position(|p| *p == point).unwrap()];
	assert_eq!(at(Vec3::ZERO), Rgba8::new(0, 0, 255, 255));
	assert_eq!(at(Vec3::new(1.0, 0.0, 0.0)), Rgba8::new(0, 255, 0, 255));
	assert_eq!(at(Vec3::new(0.0, 1.0, 0.0)), Rgba8::new(255, 0, 0, 255));
	assert_eq!(mesh.materials[0].diffuse, Some([1.0; 3]), "colors replace the diffuse");
	assert!(!mesh.materials[0].unlit);
}

#[test]
fn crease_angle() {
	let roof = |crease: &str| {
		wrl(&format!(
			"Shape {{ geometry IndexedFaceSet {{ coord Coordinate {{ point [0 0 0, 0 0 1, 1 1 0, -1 \
			 1 0] }} coordIndex [0 1 2 -1 1 0 3 -1] {crease} }} }}"
		))
	};
	let flat = roof("");
	assert!(flat.normals.iter().all(|n| *n == Vec3::ZERO));
	assert_eq!(flat.positions.len(), 4);

	let smooth = roof("creaseAngle 3.1416");
	assert_eq!(smooth.positions.len(), 4);
	let ridge = smooth.normals[smooth
		.positions
		.iter()
		.position(|p| *p == Vec3::ZERO)
		.unwrap()];
	assert_near(ridge, Vec3::new(0.0, 1.0, 0.0));

	// 90° between the faces: below the crease angle they stay sharp.
	let sharp = roof("creaseAngle 0.5");
	assert_eq!(sharp.positions.len(), 6);
	let r = std::f32::consts::FRAC_1_SQRT_2;
	assert!(
		sharp
			.normals
			.iter()
			.all(|n| (n[0].abs() - r).abs() < 1e-5 && (n[1] - r).abs() < 1e-5)
	);
}

#[test]
fn ccw_and_mirroring_set_the_front() {
	let tri = |ccw: &str, scale: &str| {
		let mesh = wrl(&format!(
			"Transform {{ scale {scale} children Shape {{ geometry IndexedFaceSet {{ coord \
			 Coordinate {{ point [0 0 0, 1 0 0, 0 1 0] }} coordIndex [0 1 2] creaseAngle 4 {ccw} }} \
			 }} }}"
		));
		mesh.normals[0][2]
	};
	assert_eq!(tri("", "1 1 1"), 1.0);
	assert_eq!(tri("ccw FALSE", "1 1 1"), -1.0);
	assert_eq!(tri("", "-1 1 1"), 1.0, "a mirror keeps the front");
}

#[test]
fn given_normals_transform_by_inverse_transpose() {
	let mesh = wrl(
		"Transform { scale 1 4 1 children Shape { geometry IndexedFaceSet { coord Coordinate { \
		 point [0 0 0, 1 0 0, 0 1 0] } coordIndex [0 1 2] normal Normal { vector [1 1 0] } \
		 normalPerVertex FALSE } } }",
	);
	let n = mesh.normals[0];
	assert!((n - Vec3::new(4.0, 1.0, 0.0).normalize()).length() < 1e-5, "{n}");
}

#[test]
fn emissive_line_color() {
	let mesh = wrl(
		"Shape { appearance Appearance { material Material { emissiveColor 1 0 0 diffuseColor 0 1 0 \
		 } } geometry IndexedLineSet { coord Coordinate { point [0 0 0, 1 0 0, 1 1 0] } coordIndex \
		 [0 1 2] } }",
	);
	assert_eq!(mesh.stats.lines, 2);
	assert_eq!(mesh.indices, [0, 1, 1, 2]);
	assert_eq!(mesh.parts[0].primitive, Primitive::Lines);
	let m = &mesh.materials[0];
	assert!(m.unlit);
	assert_eq!(m.diffuse, Some([1.0, 0.0, 0.0]));
	assert!(mesh.normals.iter().all(|n| *n == Vec3::ZERO));
}

#[test]
fn lines_and_points_ignore_transparency() {
	let mesh = wrl(
		"DEF M Material { emissiveColor 1 0 0 transparency 0.5 }
		 Shape { appearance Appearance { material USE M } geometry IndexedLineSet { coord DEF C \
		 Coordinate { point [0 0 0, 1 0 0] } coordIndex [0 1] } }
		 Shape { appearance Appearance { material USE M } geometry PointSet { coord USE C } }
		 Shape { appearance Appearance { material USE M } geometry Box { } }",
	);
	let opacity = |primitive| {
		let part = mesh
			.parts
			.iter()
			.find(|p| p.primitive == primitive)
			.unwrap();
		mesh.materials[part.material.unwrap()].opacity
	};
	assert_eq!(opacity(Primitive::Lines), 1.0, "Table 4.5: A = 1");
	assert_eq!(opacity(Primitive::Points), 1.0);
	assert_eq!(opacity(Primitive::Triangles), 0.5, "surfaces keep it");
}

#[test]
fn line_colors_per_polyline_and_point_sets() {
	let mesh = wrl(
		"Shape { geometry IndexedLineSet { coord DEF C Coordinate { point [0 0 0, 1 0 0, 1 1 0] } \
		 coordIndex [0 1 -1 1 2 -1] colorPerVertex FALSE color Color { color [1 0 0, 0 1 0] } } }
		 Shape { geometry PointSet { coord USE C color Color { color [0 0 1] } } }",
	);
	assert_eq!((mesh.stats.lines, mesh.stats.points), (2, 3));
	let colors = mesh.colors.unwrap();
	assert_eq!(colors[mesh.indices[0] as usize], Rgba8::new(255, 0, 0, 255));
	assert_eq!(colors[mesh.indices[2] as usize], Rgba8::new(0, 255, 0, 255));
	let points = &mesh.parts[1];
	assert_eq!(points.primitive, Primitive::Points);
	let first = colors[mesh.indices[points.range.start as usize] as usize];
	assert_eq!(first, Rgba8::new(0, 0, 255, 255));
	let last = colors[mesh.indices[points.range.end as usize - 1] as usize];
	assert_eq!(last, WHITE, "points past the colors are white");
}

#[test]
fn switch_and_lod_select() {
	let mesh = wrl(
		"Switch { whichChoice 1 choice [ Shape { geometry Box { size 1 1 1 } } Shape { geometry Box \
		 { size 4 4 4 } } ] }
		 LOD { level [ Shape { geometry Sphere { radius 3 } } Shape { geometry Box { size 9 9 9 } } ] }
		 Switch { choice Shape { geometry Box { size 20 20 20 } } }
		 Group { children Shape { geometry Box { size 1 1 1 } } }",
	);
	assert_bounds(&mesh, Vec3::splat(-3.0), Vec3::splat(3.0), 1e-4);
	assert_eq!(mesh.stats.faces, 6 + 32 * 16 + 6);
}

#[test]
fn extrusion_of_a_square_is_a_box() {
	let mesh = wrl("Shape { geometry Extrusion { spine [0 0 0, 0 3 0] } }");
	assert_bounds(&mesh, Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 3.0, 1.0), 1e-6);
	assert_eq!(mesh.stats.faces, 6);
	assert_eq!(mesh.stats.triangles, 12);
	// Along X (collinear spine): the cross-section plane turns to face X.
	let mesh =
		wrl("Shape { geometry Extrusion { spine [0 0 0, 2 0 0] scale [0.5 0.5] beginCap FALSE } }");
	assert_bounds(&mesh, Vec3::new(0.0, -0.5, -0.5), Vec3::new(2.0, 0.5, 0.5), 1e-6);
	assert_eq!(mesh.stats.faces, 5);
	// A bent spine and a closed one stay finite.
	let bent = wrl(
		"Shape { geometry Extrusion { crossSection [1 0, 0 1, -1 0, 0 -1, 1 0] spine [0 0 0, 0 2 0, \
		 2 2 0, 2 2 2] orientation [0 1 0 0.3] creaseAngle 1 } }",
	);
	assert!(bent.positions.iter().all(|p| p.is_finite()));
	assert_bounds(&bent, Vec3::new(-1.0, -0.0, -1.0), Vec3::new(3.0, 3.0, 2.0), 1.01);
	// A closed spine still has the caps its flags ask for (VRML97 §6.18.5).
	// (Its radius keeps the inner side faces clear of the axis: faces without
	// area are skipped.)
	let ring = |caps: &str| {
		wrl(&format!(
			"Shape {{ geometry Extrusion {{ spine [5 0 0, 0 0 5, -5 0 0, 0 0 -5, 5 0 0] {caps} }} }}"
		))
		.stats
		.faces
	};
	assert_eq!(ring(""), 18);
	assert_eq!(ring("beginCap FALSE"), 17);
	assert_eq!(ring("endCap FALSE scale [1 1, 2 2, 1 1, 2 2, 3 3]"), 17);
	assert_eq!(ring("beginCap FALSE endCap FALSE"), 16);
}

#[test]
fn out_of_range_extrusion_coordinates_skip_only_the_invalid_shape() {
	assert!(matches!(
		parse_any(
			Format::Vrml,
			b"#VRML V2.0 utf8\nShape { geometry Extrusion { spine [1e39 0 0, 0 0 0] } }",
			Input::Complete,
			&Files::default(),
		),
		Err(Error::Empty)
	));

	for field in [
		"spine [0 0 0, 0 -1e39 0, 0 2 0]",
		"crossSection [1 1, 1 -1, -1 -1, -1 1e39, 1 1]",
		"spine [0 0 0, 0 1e20 0]",
		"spine [-1e19 0 0, 1e19 0 0]",
		"spine [0 0 0, -1e19 0 0, 1e19 0 0]",
		"crossSection [-1e19 0, 1e19 0, 0 1, -1e19 0]",
	] {
		let mesh = wrl(&format!(
			"Shape {{ geometry Extrusion {{ {field} }} }}
			 Shape {{ geometry Extrusion {{ spine [0 0 0, 0 2 0] }} }}"
		));
		assert_eq!(
			(mesh.stats.skipped, mesh.stats.faces, mesh.stats.triangles),
			(1, 6, 12),
			"{field}"
		);
		assert_bounds(&mesh, Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0), 1e-6);
	}
}

#[test]
fn coincident_spine_points_can_sweep_a_flat_ring() {
	let mesh = wrl(
		"Shape { geometry Extrusion { spine [1 2 3, 1 2 3] scale [1 1, 2 2]
		 beginCap FALSE endCap FALSE } }",
	);
	assert_eq!((mesh.stats.skipped, mesh.stats.faces, mesh.stats.triangles), (0, 4, 8));
	assert_bounds(&mesh, Vec3::new(-1.0, 2.0, 1.0), Vec3::new(3.0, 2.0, 5.0), 1e-6);
}

#[test]
fn elevation_grid() {
	let mesh = wrl(
		"Shape { geometry ElevationGrid { xDimension 3 zDimension 2 xSpacing 2 zSpacing 1 height [0 \
		 1 0, 0 2 0] creaseAngle 4 colorPerVertex FALSE color Color { color [1 0 0, 0 1 0] } } }",
	);
	assert_bounds(&mesh, Vec3::splat(0.0), Vec3::new(4.0, 2.0, 1.0), 0.0);
	assert_eq!(mesh.stats.triangles, 4);
	assert!(mesh.normals.iter().all(|n| n[1] > 0.0), "faces up");
	let short = wrl(
		"Shape { geometry ElevationGrid { xDimension 2 zDimension 2 height [0 0 0] } } Shape { \
		 geometry Box {} }",
	);
	assert_eq!(short.stats.skipped, 1, "too few heights");
}

#[test]
fn partial_faces_grow_whole() {
	let prefix = "Shape { geometry IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 1 1 0, \
	              0 1 0] } coordIndex [0 1 2 -1 0 2 3";
	assert_eq!(partial(prefix).stats.triangles, 1);
	assert_eq!(partial(&format!("{prefix} -1")).stats.triangles, 1, "a cut -1 may still be -10");
	assert_eq!(partial(&format!("{prefix} -1 ")).stats.triangles, 2);
	assert_eq!(partial(&format!("{prefix}]")).stats.triangles, 2, "a closed list ends its face");
	let complete = wrl(prefix);
	assert_eq!(complete.stats.triangles, 2);
	assert_eq!(complete.stats.skipped, 3, "list, IndexedFaceSet, Shape never closed");
}

#[test]
fn partial_primitives_wait_for_their_brace() {
	assert!(partial("Shape { geometry Box { size 1 1 1").is_empty());
	assert_eq!(
		partial("Shape { geometry Box { size 1 1 1 }")
			.stats
			.triangles,
		12
	);
	assert!(
		partial("Transform { translation 1 2 3 children [ Shape { geometry Sphere {").is_empty()
	);
	let mesh = partial(
		"Transform { translation 5 0 0 children [ Shape { geometry Box { } } Shape { geometry Cone {",
	);
	assert_bounds(&mesh, Vec3::new(4.0, -1.0, -1.0), Vec3::new(6.0, 1.0, 1.0), 0.0);
}

#[test]
fn partial_drops_a_cut_number() {
	let mesh = partial("Shape { geometry PointSet { coord Coordinate { point [0 0 0, 1 1 1, 2 2 2");
	assert_eq!(mesh.stats.points, 2);
	assert_bounds(&mesh, Vec3::splat(0.0), Vec3::splat(1.0), 0.0);
}

#[test]
fn versions_and_headers() {
	let err = parse_any(
		Format::Vrml,
		b"#VRML V1.0 ascii\nSeparator { Cube {} }",
		Input::Complete,
		&Files::default(),
	)
	.unwrap_err();
	assert!(matches!(&err, Error::Unsupported(v) if v == "VRML 1.0"));
	assert_eq!(err.to_string(), "VRML 1.0 is not supported");
	assert!(matches!(
		parse_any(Format::Vrml, b"#VRML V1.0 ascii\n", Input::Partial, &Files::default()),
		Err(Error::Unsupported(_))
	));
	assert_eq!(wrl("Shape { geometry Box {} }").stats.triangles, 12, "no header needed");
	assert!(matches!(
		parse_any(
			Format::Vrml,
			b"#VRML V2.0 utf8\nWorldInfo { title \"x\" }\n",
			Input::Complete,
			&Files::default(),
		),
		Err(Error::Empty)
	));
	assert!(partial("#VRML V2.0 utf8\n").is_empty());
}

#[test]
fn unknown_and_skipped_nodes_are_counted() {
	let mesh = wrl(
		"PROTO P [ field SFFloat x 1 ] { Box {} }
		 Viewpoint { position 0 0 10 } DirectionalLight { }
		 Inline { url \"other.wrl\" }
		 		 P { x 2 y 3 }
		 Shape { geometry Text { string \"hi\" } }
		 Shape { geometry IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 0 1 0] } coordIndex \
		 [0 1 2 -1 0 1 9 -1 0 1 -1] } }
		 Transform { frob 1 }
		 ROUTE T.fraction_changed TO I.set_fraction",
	);
	// P's unknown field y, Text (no fonts), two bad faces, Transform's
	// unknown field, the route between unknown nodes.
	assert_eq!(mesh.stats.skipped, 6);
	assert!(mesh.fonts_missing);
	assert_eq!(mesh.inlines.len(), 1);
	assert_eq!(mesh.stats.triangles, 1);
}

#[test]
fn headlight_alone_lights_a_scene_without_lights() {
	let lighting = |text: &str| {
		wrl(&format!("{text} Shape {{ geometry Box {{}} }}"))
			.environment
			.lighting
	};
	let headlight = Some(Lighting { lights: Vec::new(), headlight: true });
	assert_eq!(lighting(""), headlight, "no lights, headlight on: the headlight alone");
	assert_eq!(lighting("NavigationInfo { headlight TRUE } PointLight { on FALSE }"), headlight);
	assert_eq!(
		lighting("NavigationInfo { headlight FALSE }"),
		Some(Lighting { lights: Vec::new(), headlight: false }),
		"the headlight off alone leaves only what glows"
	);
	let obj = parse_any(
		Format::Obj,
		b"v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n",
		Input::Complete,
		&Files::default(),
	);
	assert_eq!(obj.unwrap().environment.lighting, None, "other formats keep the studio");
}

#[test]
fn lights_keep_their_own_frames() {
	let mesh = wrl(
		"NavigationInfo { type [\"EXAMINE\" \"ANY\"] headlight FALSE }
		 NavigationInfo { headlight TRUE }
		 DEF T Transform { translation 1 2 3 rotation 0 1 0 1.5707963 scale 1 4 1 children [
			DirectionalLight { color 1 0.5 0 intensity 2 ambientIntensity 0.25 }
			PointLight { location 1 0 0 radius 10 attenuation 1 1 1 }
			SpotLight { cutOffAngle 3 }
		 ] }
		 Shape { geometry Box {} }",
	);
	let lit = mesh.environment.lighting.expect("lights");
	assert!(!lit.headlight, "the first NavigationInfo binds");
	let [sun, bulb, spot] = lit.lights[..] else {
		panic!("three lights: {:?}", lit.lights);
	};
	assert_eq!((sun.color, sun.intensity, sun.ambient), ([1.0, 0.5, 0.0], 1.0, 0.25));
	let LightKind::Directional { direction } = sun.kind else {
		panic!("{sun:?}")
	};
	// −Z turned a quarter about Y, in model space.
	assert_near(direction, Vec3::new(-1.0, 0.0, 0.0));
	assert_eq!(sun.frame, Mat4::IDENTITY);
	assert!(sun.scoped && !bulb.scoped && !spot.scoped);
	// Point and spot lights keep their own values: the stretch is in the
	// frame, not averaged into the reach.
	let LightKind::Point { position, radius, attenuation } = bulb.kind else {
		panic!("{bulb:?}")
	};
	assert_eq!((position, radius, attenuation), (Vec3::X, 10.0, [1.0; 3]));
	let frame = Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0))
		* Mat4::from_rotation_y(FRAC_PI_2)
		* Mat4::from_scale(Vec3::new(1.0, 4.0, 1.0));
	assert!(bulb.frame.abs_diff_eq(frame, 1e-5), "{:?}", bulb.frame);
	// The light's reach along local Y is 4 times its reach along X.
	let far_up = bulb.frame.transform_point3(Vec3::new(1.0, 10.0, 0.0));
	let at = bulb.frame.transform_point3(position);
	assert!((far_up.distance(at) - 40.0).abs() < 1e-3);
	let LightKind::Spot { position, direction, beam, cutoff, .. } = spot.kind else {
		panic!("{spot:?}")
	};
	assert_eq!((position, direction), (Vec3::ZERO, Vec3::NEG_Z));
	assert_eq!((beam, cutoff), (FRAC_PI_2, FRAC_PI_2), "angles past a right angle clamp");
}

#[test]
fn directional_lights_light_their_group_only() {
	let mesh = wrl(
		"DirectionalLight { direction 0 -1 0 }
		 Group { children [
			DirectionalLight { }
			Shape { appearance Appearance { material Material { } } geometry Box { } }
			Transform { translation 5 0 0 children [
				DirectionalLight { intensity 0.5 }
				Shape { appearance Appearance { material Material { } } geometry Sphere { } }
			] }
		 ] }
		 Shape { appearance Appearance { material Material { } } geometry Cone { } }",
	);
	let lights = &mesh.environment.lighting.as_ref().unwrap().lights;
	let scoped: Vec<bool> = lights.iter().map(|l| l.scoped).collect();
	assert_eq!(scoped, [false, true, true], "the top-level light lights everything");
	assert_eq!(mesh.scopes[0], [0u32; 0]);
	// The box: its group's light; the sphere: both scoped lights; the cone
	// outside the group: none.
	let scopes: Vec<(usize, &[u32])> = mesh
		.parts
		.iter()
		.map(|p| (p.range.len(), mesh.scopes[p.scope as usize].as_slice()))
		.collect();
	assert_eq!(scopes.len(), 3, "{scopes:?}");
	assert_eq!(scopes[0], (36, &[1][..]));
	assert_eq!(scopes[1].1, [1, 2]);
	assert_eq!(scopes[2].1, [0u32; 0]);
}

/// A prototype of a colored sphere placed and sized by its fields.
const BALL: &str = "PROTO Ball [
	field SFVec3f at 0 0 0
	field SFVec3f size 1 1 1
	field SFColor coat 0.4 0.35 0.29
	eventIn SFVec3f set_at
] {
	Transform {
		translation IS at
		scale IS size
		set_translation IS set_at
		children [
			Shape {
				appearance Appearance { material Material { diffuseColor IS coat } }
				geometry Sphere { radius 1 }
			}
		]
	}
	Shape { geometry Box { size 100 100 100 } }
}
";

#[test]
fn proto_instances_take_their_fields() {
	let mesh = wrl(&format!(
		"{BALL}Ball {{ at 10 0 0 size 2 2 2 coat 1 0 0 }}\nBall {{ at 0 -5 0 size 0.5 0.5 0.5 coat \
		 0 0 1 }}"
	));
	assert_eq!(mesh.stats.skipped, 0);
	assert_eq!(mesh.stats.faces, 2 * 32 * 16, "only the first body node draws");
	assert_bounds(&mesh, Vec3::new(-0.5, -5.5, -2.0), Vec3::new(12.0, 2.0, 2.0), 1e-4);
	let [red, blue] = &mesh.materials[..] else {
		panic!("{:?}", mesh.materials)
	};
	assert_eq!(red.diffuse, Some([1.0, 0.0, 0.0]));
	assert_eq!(blue.diffuse, Some([0.0, 0.0, 1.0]));
	let red_part = &mesh.parts[0];
	let first = mesh.positions[mesh.indices[red_part.range.start as usize] as usize];
	assert!(first[0] > 7.0, "the red ball is the one at x = 10");
}

#[test]
fn proto_defaults_apply() {
	let mesh = wrl(&format!("{BALL}Ball {{ }}"));
	assert_bounds(&mesh, Vec3::splat(-1.0), Vec3::splat(1.0), 1e-4);
	assert_eq!(mesh.materials[0].diffuse, Some([0.4, 0.35, 0.29]));
}

#[test]
fn proto_node_fields() {
	let mesh = wrl(
		"PROTO Pack [ field MFNode kids [] field SFNode look NULL field SFNode shape Box {} ] {
			Transform { translation 5 0 0 children IS kids }
		}
		PROTO Solo [ field SFNode look Appearance { material Material { diffuseColor 0 1 0 } } field \
		 SFNode shape Box { } ] {
			Shape { appearance IS look geometry IS shape }
		}
		Pack { kids [ Solo { } Solo { shape Sphere { radius 3 } } ] }",
	);
	// A box (±1) and a sphere (±3), both moved to x = 5.
	assert_bounds(&mesh, Vec3::new(2.0, -3.0, -3.0), Vec3::new(8.0, 3.0, 3.0), 1e-4);
	assert_eq!(mesh.stats.faces, 6 + 32 * 16);
	let [green] = &mesh.materials[..] else {
		panic!("{:?}", mesh.materials)
	};
	assert_eq!(green.diffuse, Some([0.0, 1.0, 0.0]));
}

#[test]
fn proto_using_a_proto() {
	let mesh = wrl(&format!(
		"{BALL}PROTO Pair [ field SFVec3f gap 4 0 0 field SFColor tint 0 1 0 ] {{
			Group {{ children [ Ball {{ coat IS tint }} Ball {{ at IS gap coat IS tint }} ] }}
		}}
		Pair {{ gap 0 6 0 }}"
	));
	assert_bounds(&mesh, Vec3::splat(-1.0), Vec3::new(1.0, 7.0, 1.0), 1e-4);
	let [green] = &mesh.materials[..] else {
		panic!("{:?}", mesh.materials)
	};
	assert_eq!(green.diffuse, Some([0.0, 1.0, 0.0]));
	assert_eq!(mesh.stats.skipped, 0);
}

#[test]
fn proto_defs_are_local_per_instance() {
	let mesh = wrl(
		"PROTO Twin [ field SFColor c 1 1 1 field SFVec3f at 0 0 0 ] {
			Transform { translation IS at children [
				DEF M Shape { appearance Appearance { material Material { diffuseColor IS c } } geometry Box { \
		 } }
				Transform { translation 0 3 0 children USE M }
			] }
		}
		DEF M Shape { geometry Sphere { } }
		Twin { c 1 0 0 }
		Twin { c 0 0 1 at 10 0 0 }
		Transform { translation 0 -10 0 children USE M }",
	);
	// Each Twin: two red/blue boxes; the outer M is still the sphere.
	assert_eq!(mesh.stats.faces, 4 * 6 + 2 * 32 * 16);
	assert_bounds(&mesh, Vec3::new(-1.0, -11.0, -1.0), Vec3::new(11.0, 4.0, 1.0), 1e-4);
	let diffuse: Vec<_> = mesh.materials.iter().map(|m| m.diffuse).collect();
	assert_eq!(diffuse, [Some([1.0; 3]), Some([1.0, 0.0, 0.0]), Some([0.0, 0.0, 1.0])]);
	assert_eq!(mesh.stats.skipped, 0);
}

#[test]
fn externprotos_load_through_files_and_ask_for_the_rest() {
	let text =
		"EXTERNPROTO Far [ field SFVec3f at ] [ \"lib/far.wrl#Far\" \"http://x.org/lib.wrl#Far\" ]
		 Far { at 5 0 0 }
		 Shape { geometry Box { } }";
	let unknown = World::parse(text.as_bytes(), Input::Complete, &Files::default()).unwrap();
	let mesh = unknown.mesh();
	assert_eq!(mesh.requires, ["lib/far.wrl"]);
	assert_eq!((mesh.stats.faces, mesh.stats.skipped), (6, 0), "the instance draws nothing yet");
	// The instance keeps the interface's type default meanwhile.
	let far = unknown.roots()[0];
	let at = unknown.find(far, b"at").unwrap();
	assert_eq!(*unknown.value(far, at).unwrap(), Value::Nums(vec![5.0, 0.0, 0.0], true));

	let mut files = Files::default();
	files.insert(
		"lib/far.wrl",
		Arc::from(
			&b"#VRML V2.0 utf8
			PROTO Near [ ] { Group { } }
			PROTO Far [ field SFVec3f at 0 0 0 field SFFloat r 2 ] {
				Transform { translation IS at children Shape { geometry Sphere { radius IS r } } }
			}"[..],
		),
	);
	let loaded = World::parse(text.as_bytes(), Input::Complete, &files).unwrap();
	let mesh = loaded.mesh();
	assert!(mesh.requires.is_empty());
	assert_bounds(mesh, Vec3::new(-1.0, -2.0, -2.0), Vec3::new(7.0, 2.0, 2.0), 1e-4);
	assert_eq!(mesh.stats.skipped, 0);
}

#[test]
fn recursive_protos_stay_bounded() {
	let mesh = wrl(
		"PROTO Tree [ ] { Group { children [ Shape { geometry PointSet { coord Coordinate { point \
		 [0 0 0] } } } Tree { } Tree { } ] } }
		 Tree { }",
	);
	assert!(mesh.stats.points > 0);
	assert!(mesh.stats.skipped > 0);
}

#[test]
fn streamed_instances_wait_for_their_brace() {
	let text = format!("{BALL}Ball {{ at 10 0 0 coat 1 0 0 }}\nBall {{ at 0 5 0 size 2 2 2 }}\n");
	let cut = text.rfind('}').unwrap();
	let mesh = partial(&text[..cut]);
	assert_eq!(mesh.stats.faces, 32 * 16, "only the closed instance");
	assert_bounds(&mesh, Vec3::new(9.0, -1.0, -1.0), Vec3::new(11.0, 1.0, 1.0), 1e-4);
	assert_eq!(partial(&text[..=cut]).stats.faces, 2 * 32 * 16);
	// A declaration still open declares nothing.
	let open = &BALL[..BALL.rfind('}').unwrap()];
	assert!(partial(open).is_empty());
	assert!(partial(&format!("{}Ball {{ }}", &BALL[..40])).is_empty());
}

#[test]
fn viewpoint_under_a_transform() {
	let mesh = wrl(
		"Transform { translation 1 2 3 rotation 0 1 0 1.5707963 children [
			Viewpoint { position 0 0 10 orientation 1 0 0 -0.5 fieldOfView 0.6 }
			Shape { geometry Box { } }
		] }
		Viewpoint { position 9 9 9 }",
	);
	let v = mesh.viewpoint.expect("viewpoint");
	// Turned 90° around Y: +Z goes to +X.
	assert_near(v.position, Vec3::new(11.0, 2.0, 3.0));
	let pitch = Vec3::new(0.0, -0.5f32.sin(), -0.5f32.cos());
	assert_near(v.direction, Vec3::new(pitch.z, pitch.y, -pitch.x));
	assert_near(v.up, Vec3::new(-(0.5f32.sin()), 0.5f32.cos(), 0.0));
	assert_eq!(v.fov, 0.6);

	let defaults = wrl("Viewpoint { } Shape { geometry Box { } }")
		.viewpoint
		.unwrap();
	assert_eq!(defaults.position, Vec3::new(0.0, 0.0, 10.0));
	assert_eq!(defaults.direction, Vec3::new(0.0, 0.0, -1.0));
	assert_eq!(defaults.up, Vec3::Y);
	assert_eq!(defaults.fov, FRAC_PI_4);
	assert_eq!(
		partial("Viewpoint { position 1 2 3 } Shape { geometry Box { } }")
			.viewpoint
			.map(|v| v.position.to_array()),
		Some([1.0, 2.0, 3.0])
	);
	assert_eq!(
		partial("Shape { geometry Box { } } Viewpoint { position 1 2 3 ").viewpoint,
		Some(Viewpoint::default()),
		"a viewpoint still open does not bind"
	);
}

#[test]
fn spec_defaults_without_bindables() {
	let mesh = wrl("Shape { geometry Box { } }");
	assert_eq!(mesh.viewpoint, Some(Viewpoint::default()));
	assert_eq!(mesh.viewpoint.as_ref().map(|v| v.position), Some(Vec3::new(0.0, 0.0, 10.0)));
	assert!(mesh.viewpoints.is_empty());
	let nav = mesh.navigation.expect("the default navigation");
	assert_eq!(nav.types, ["WALK", "ANY"]);
	assert_eq!(
		(nav.speed, nav.avatar, nav.visibility_limit),
		(1.0, Vec3::new(0.25, 1.6, 0.75), 0.0)
	);
	assert!(nav.headlight);
	assert_eq!(mesh.environment.fog, None);
	assert_eq!(mesh.environment.background, None, "no Background: the renderer's black sky");
	assert_eq!(mesh.info, None);
}

#[test]
fn use_bombs_stay_bounded() {
	let mut text =
		String::from("DEF A0 Shape { geometry PointSet { coord Coordinate { point [0 0 0] } } }\n");
	for i in 1..64 {
		writeln!(text, "DEF A{i} Group {{ children [ USE A{p} USE A{p} ] }}", p = i - 1).unwrap();
	}
	let mesh = wrl(&text);
	assert_eq!(mesh.stats.points, MAX_SHAPES);
	assert_eq!(mesh.stats.skipped, 1);
}

#[test]
fn use_bombs_without_geometry_stay_bounded() {
	for leaf in ["Group { }", "Shape { appearance Appearance { } }", "WorldInfo { }"] {
		let mut text = format!("Shape {{ geometry Box {{ }} }}\nDEF A0 {leaf}\n");
		for i in 1..61 {
			writeln!(text, "DEF A{i} Group {{ children [ USE A{p} USE A{p} ] }}", p = i - 1).unwrap();
		}
		text.push_str("Shape { geometry Sphere { } }\n");
		let mesh = wrl(&text);
		assert_eq!(mesh.stats.triangles, 12, "{leaf}: the box before stays, the walk stopped");
		assert_eq!(mesh.stats.skipped, 1, "{leaf}");
	}
}

/// Triangles of `mesh` as corner positions.
fn triangles(mesh: &Mesh) -> Vec<[Vec3; 3]> {
	mesh
		.indices
		.as_chunks::<3>()
		.0
		.iter()
		.map(|t| t.map(|i| mesh.positions[i as usize]))
		.collect()
}

/// The area of a triangle.
fn area([a, b, c]: [Vec3; 3]) -> f32 {
	(b - a).cross(c - a).length() * 0.5
}

/// Whether (x, y) is inside the U [0, 3]² without (1, 2) × (1, 3).
fn in_u(x: f32, y: f32) -> bool {
	(0.0..=3.0).contains(&x) && (0.0..=3.0).contains(&y) && !(x > 1.0 && x < 2.0 && y > 1.0)
}

const U: [Vec2; 8] = [
	Vec2::new(0.0, 0.0),
	Vec2::new(3.0, 0.0),
	Vec2::new(3.0, 3.0),
	Vec2::new(2.0, 3.0),
	Vec2::new(2.0, 1.0),
	Vec2::new(1.0, 1.0),
	Vec2::new(1.0, 3.0),
	Vec2::new(0.0, 3.0),
];

#[test]
fn concave_faces_fill_only_their_inside() {
	let points = U.iter().fold(String::new(), |mut s, Vec2 { x, y }| {
		write!(s, "{x} {y} 0, ").unwrap();
		s
	});
	for reversed in [false, true] {
		for first in 0..U.len() {
			let mut order: Vec<usize> = (0..U.len()).map(|k| (first + k) % U.len()).collect();
			if reversed {
				order.reverse();
			}
			let index = order.iter().fold(String::new(), |mut s, k| {
				write!(s, "{k} ").unwrap();
				s
			});
			let mesh = wrl(&format!(
				"Shape {{ appearance Appearance {{ texture ImageTexture {{ url \"t.png\" }} }} \
				 geometry IndexedFaceSet {{ coord Coordinate {{ point [{points}] }} coordIndex \
				 [{index}] convex FALSE solid FALSE }} }}"
			));
			let tris = triangles(&mesh);
			assert_eq!(tris.len(), 6, "start {first}");
			let total: f32 = tris.iter().map(|&t| area(t)).sum();
			assert!((total - 7.0).abs() < 1e-4, "area {total} from {first}");
			for t in &tris {
				let c = (t[0] + t[1] + t[2]) / 3.0;
				assert!(in_u(c.x, c.y), "{t:?} outside");
				// Wound like the polygon.
				let n = (t[1] - t[0]).cross(t[2] - t[0]).z;
				assert_eq!(n > 0.0, !reversed);
			}
			// Each corner keeps its own texture coordinate (the default mapping).
			let uvs = mesh.uvs.as_ref().unwrap();
			for (p, uv) in mesh.positions.iter().zip(uvs) {
				let expected = Vec2::new(p[0], p[1]) / 3.0;
				assert!((*uv).distance(expected) < 1e-6, "{uv:?} at {p:?}");
			}
		}
	}
	// A polygon without area is skipped.
	let flat = wrl(
		"Shape { geometry IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 2 0 0, 0 1 0] } \
		 coordIndex [0 1 2 -1 0 1 3 -1] convex FALSE } }",
	);
	assert_eq!((flat.stats.triangles, flat.stats.skipped), (1, 1));
}

#[test]
fn concave_extrusion_caps() {
	let cross: String = U
		.iter()
		.chain(&U[..1])
		.fold(String::new(), |mut s, Vec2 { x, y }| {
			write!(s, "{x} {y}, ").unwrap();
			s
		});
	let mesh = wrl(&format!(
		"Shape {{ geometry Extrusion {{ crossSection [{cross}] spine [0 0 0, 0 1 0] endCap FALSE }} \
		 }}"
	));
	let cap: Vec<[Vec3; 3]> = triangles(&mesh)
		.into_iter()
		.filter(|t| t.iter().all(|p| p.y == 0.0))
		.collect();
	let total: f32 = cap.iter().map(|&t| area(t)).sum();
	assert!((total - 7.0).abs() < 1e-4, "cap area {total}");
	for t in &cap {
		let c = (t[0] + t[1] + t[2]) / 3.0;
		assert!(in_u(c.x, c.z), "{t:?} outside");
	}
}

#[test]
fn carriage_return_lines() {
	let mesh = wrl("#VRML V2.0 utf8\rShape { # a box\r geometry Box {} }\r");
	assert_eq!(mesh.stats.triangles, 12);
	assert_eq!(mesh.stats.skipped, 0);
}

#[test]
fn creases_are_decided_before_nonuniform_scale() {
	// The roof's faces meet at 90°: sharp under creaseAngle 0.5 even though
	// the scale flattens them to ≈ 11° in world space.
	let mesh = wrl(
		"Transform { scale 1 0.1 1 children Shape { geometry IndexedFaceSet { coord Coordinate { \
		 point [0 0 0, 0 0 1, 1 1 0, -1 1 0] } coordIndex [0 1 2 -1 1 0 3 -1] creaseAngle 0.5 } } }",
	);
	assert_eq!(mesh.positions.len(), 6);
	// Local face normals (∓1, 1, 0) through the inverse transpose.
	let k = 101f32.sqrt();
	assert!(
		mesh
			.normals
			.iter()
			.all(|n| (n[0].abs() - 1.0 / k).abs() < 1e-5 && (n[1] - 10.0 / k).abs() < 1e-5),
		"{:?}",
		mesh.normals
	);
}

#[test]
fn smoothing_follows_edges() {
	// A fan of many coplanar triangles around one point.
	let n = 20_000;
	let mut points = String::from("0 0 0, ");
	let mut index = String::new();
	for i in 0..=n {
		let (s, c) = (std::f32::consts::TAU * i as f32 / n as f32).sin_cos();
		write!(points, "{c} {s} 0, ").unwrap();
		if i > 0 {
			write!(index, "0 {i} {} -1 ", i + 1).unwrap();
		}
	}
	let fan = wrl(&format!(
		"Shape {{ geometry IndexedFaceSet {{ coord Coordinate {{ point [{points}] }} coordIndex \
		 [{index}] creaseAngle 1 }} }}"
	));
	assert_eq!(fan.stats.triangles, n);
	assert_eq!(fan.positions.len(), n + 2);
	assert!(fan.normals.iter().all(|v| v.distance(Vec3::Z) < 1e-5));

	// Two triangles touching at one point only do not smooth together.
	let touching = wrl(
		"Shape { geometry IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 0 1 0, 0 -1 0, 0 \
		 0 -1] } coordIndex [0 1 2 -1 0 3 4 -1] creaseAngle 4 } }",
	);
	assert_eq!(touching.positions.len(), 6);
	for t in touching.indices.as_chunks::<3>().0 {
		let n = touching.normals[t[0] as usize];
		assert!(t.iter().all(|&i| touching.normals[i as usize] == n));
		assert!(n == Vec3::new(0.0, 0.0, 1.0) || n == Vec3::new(1.0, 0.0, 0.0), "{n:?}");
	}
}

#[test]
fn closed_extrusions_are_seamless() {
	let ring = |n: usize, r: f32, z: bool| -> String {
		(0..=n)
			.map(|i| {
				let (s, c) = (std::f32::consts::TAU * (i % n) as f32 / n as f32).sin_cos();
				if z {
					format!("{} 0 {}, ", c * r, s * r)
				} else {
					format!("{} {}, ", c * r, s * r)
				}
			})
			.collect()
	};
	let mesh = wrl(&format!(
		"Shape {{ appearance Appearance {{ texture ImageTexture {{ url \"t.png\" }} }} geometry \
		 Extrusion {{ crossSection [{}] spine [{}] creaseAngle 1 beginCap FALSE endCap FALSE }} }}",
		ring(16, 1.0, false),
		ring(8, 5.0, true)
	));
	let uvs = mesh.uvs.as_ref().unwrap();
	let mut by_position: HashMap<[u32; 3], Vec<usize>> = HashMap::default();
	for (i, p) in mesh.positions.iter().enumerate() {
		by_position
			.entry(p.to_array().map(f32::to_bits))
			.or_default()
			.push(i);
	}
	let mut seams = 0;
	for ids in by_position.values() {
		let n = mesh.normals[ids[0]];
		for &i in ids {
			assert!(mesh.normals[i].distance(n) < 1e-4, "a lighting seam");
		}
		seams += usize::from(ids.iter().any(|&i| uvs[i] != uvs[ids[0]]));
	}
	assert!(seams > 0, "the texture seam keeps its own coordinates");
}

#[test]
fn texture_transform_moves_coordinates() {
	// uv' = −C · S · R · C · T · uv with C (0.5, 0.5), a quarter turn, S (2, 1)
	// and T (0.25, 0): (1, 0) → (−1.5, 1.25), (0, 0) → (−1.5, 0.25).
	let transform =
		"TextureTransform { center 0.5 0.5 rotation 1.5707963 scale 2 1 translation 0.25 0 }";
	let has = |mesh: &Mesh, part: usize, uv: Vec2| {
		let range = mesh.parts[part].range.clone();
		let uvs = mesh.uvs.as_ref().unwrap();
		mesh.indices[range.start as usize..range.end as usize]
			.iter()
			.any(|&i| uvs[i as usize].distance(uv) < 1e-5)
	};
	let mesh = wrl(&format!(
		"PROTO T [ field SFVec2f s 2 1 ] {{ TextureTransform {{ center 0.5 0.5 rotation 1.5707963 \
		 scale IS s translation 0.25 0 }} }}
		 Shape {{ appearance Appearance {{ texture DEF I ImageTexture {{ url \"t.png\" }} \
		 textureTransform DEF X {transform} }} geometry IndexedFaceSet {{ coord Coordinate {{ point \
		 [0 0 0, 1 0 0, 0 1 0] }} coordIndex [0 1 2] texCoord TextureCoordinate {{ point [0 0, 1 0, \
		 0 1] }} }} }}
		 Shape {{ appearance Appearance {{ material Material {{ }} texture USE I textureTransform USE X \
		 }} geometry Box {{ }} }}
		 Shape {{ appearance Appearance {{ material Material {{ diffuseColor 1 0 0 }} texture USE I \
		 textureTransform T {{ }} }} geometry Box {{ }} }}"
	));
	let uvs = mesh.uvs.as_ref().unwrap();
	let at = mesh
		.positions
		.iter()
		.position(|p| *p == Vec3::new(1.0, 0.0, 0.0))
		.unwrap();
	assert!(uvs[at].distance(Vec2::new(-1.5, 1.25)) < 1e-5, "{:?}", uvs[at]);
	assert_eq!(mesh.parts.len(), 3);
	assert!(has(&mesh, 1, Vec2::new(-1.5, 0.25)), "through USE on a primitive");
	assert!(has(&mesh, 2, Vec2::new(-1.5, 0.25)), "through PROTO/IS");
	assert!(!has(&mesh, 2, Vec2::ZERO));
	assert_eq!(mesh.stats.skipped, 0);
}

/// The embedded image of the texture `texture` and the parse's skip count.
fn pixel_texture(texture: &str) -> (Option<Arc<Pixels>>, usize) {
	let mesh =
		wrl(&format!("Shape {{ appearance Appearance {{ texture {texture} }} geometry Box {{ }} }}"));
	let image = match mesh.materials[0].diffuse_map.as_ref().map(|m| &m.source) {
		Some(MapSource::Pixels(image)) => Some(Arc::clone(image)),
		_ => None,
	};
	(image, mesh.stats.skipped)
}

#[test]
fn pixel_textures() {
	let gray = |v: u8, a: u8| Rgba8::new(v, v, v, a);
	let (image, _) = pixel_texture("PixelTexture { image 2 2 1 0x00 0x40 0x80 0xFF repeatS FALSE }");
	let image = image.expect("intensity");
	assert_eq!((image.width, image.height, image.components), (2, 2, 1));
	// The file's bottom row comes first; the image's top row does.
	assert_eq!(image.rgba, [gray(0x80, 255), gray(0xff, 255), gray(0, 255), gray(0x40, 255)]);

	let (image, _) = pixel_texture("PixelTexture { image 1 1 2 0x807F }");
	assert_eq!(image.unwrap().rgba, [gray(0x80, 0x7f)]);
	let (image, _) = pixel_texture("PixelTexture { image 1 1 3 0xFF8000 }");
	assert_eq!(image.unwrap().rgba, [Rgba8::new(255, 128, 0, 255)]);
	let (image, _) = pixel_texture("PixelTexture { image 2 1 4 0x11223344 4278190335 }");
	let image = image.unwrap();
	assert_eq!(image.components, 4);
	assert_eq!(image.rgba, [Rgba8::new(0x11, 0x22, 0x33, 0x44), Rgba8::new(255, 0, 0, 255)]);

	let mesh = wrl(
		"Shape { appearance Appearance { material Material { diffuseColor 0 1 0 } texture \
		 PixelTexture { image 1 1 3 0xFF0000 repeatT FALSE } } geometry Box { } }",
	);
	let m = &mesh.materials[0];
	let map = m.diffuse_map.as_ref().unwrap();
	assert_eq!((map.wrap, map.blend), ([Wrap::Repeat, Wrap::Clamp], Blend::Vrml));
	assert_eq!(m.diffuse, Some([0.0, 1.0, 0.0]));
	assert!(mesh.uvs.is_some());

	for malformed in ["2 2 3 1 2 3", "1 1 5 0", "1 1 1 256", "1 1 1 0.5", "-1 1 1 0", "1 1"] {
		let (image, skipped) = pixel_texture(&format!("PixelTexture {{ image {malformed} }}"));
		assert!(image.is_none(), "{malformed}");
		assert_eq!(skipped, 1, "{malformed}");
	}
	let (image, skipped) = pixel_texture("PixelTexture { image 0 0 0 }");
	assert!(image.is_none());
	assert_eq!(skipped, 0, "an empty image is no texture");
	// Too many pixels: refused before anything is decoded.
	let (image, skipped) = pixel_texture("PixelTexture { image 100000 100000 1 0 }");
	assert!(image.is_none());
	assert_eq!(skipped, 1);
}

#[test]
fn solid_faces_are_one_sided() {
	let mesh = wrl(
		"Shape { geometry IndexedFaceSet { coord DEF C Coordinate { point [0 0 0, 1 0 0, 0 1 0] } \
		 coordIndex [0 1 2] } }
		 Shape { geometry IndexedFaceSet { coord USE C coordIndex [0 1 2] solid FALSE } }
		 Shape { geometry Sphere { } }
		 Shape { geometry ElevationGrid { xDimension 2 zDimension 2 height [0 0 0 0] solid FALSE } }
		 Shape { geometry Extrusion { solid FALSE } }
		 Shape { geometry IndexedLineSet { coord USE C coordIndex [0 1] } }",
	);
	let sides: Vec<bool> = mesh.materials.iter().map(|m| m.one_sided).collect();
	assert_eq!(sides, [true, false]);
	let material = |primitive| {
		mesh
			.parts
			.iter()
			.filter(|p| p.primitive == primitive)
			.map(|p| p.material)
			.collect::<Vec<_>>()
	};
	assert_eq!(material(Primitive::Triangles), [Some(0), Some(1)]);
	assert_eq!(material(Primitive::Lines), [Some(1)], "lines are never culled");
	assert_eq!(mesh.stats.faces, 1 + 1 + 32 * 16 + 1 + 6);
}

#[test]
fn inlines_are_listed_under_their_transforms() {
	let mesh = wrl(
		"Transform { translation 1 2 3 children [
			Inline { url [\"http://x.org/a.wrl\" \"a.wrl\" \"b/c.wrl\"] \
		 bboxSize 1 1 1 }
			Inline { url \"https://x.org/only.wrl\" }
		] }
		Transform { scale 2 2 2 children Inline { url \"d.wrl\" } }
		Shape { geometry Box { } }",
	);
	assert_eq!(mesh.stats.skipped, 0);
	let [a, d] = &mesh.inlines[..] else {
		panic!("{:?}", mesh.inlines)
	};
	assert_eq!(a.urls, ["a.wrl", "b/c.wrl"]);
	assert!(
		a.transform
			.abs_diff_eq(Mat4::from_translation(Vec3::new(1.0, 2.0, 3.0)), 1e-6)
	);
	assert_eq!(d.urls, ["d.wrl"]);
	assert!(
		d.transform
			.abs_diff_eq(Mat4::from_scale(Vec3::splat(2.0)), 1e-6)
	);

	// A world of inlines only is not empty.
	let only = wrl("#VRML V2.0 utf8\nInline { url \"part.wrl\" }");
	assert!(only.is_empty());
	assert_eq!(only.inlines.len(), 1);
	// Streaming: once its brace arrived.
	assert!(partial("Inline { url \"part.wrl\" ").inlines.is_empty());
	assert_eq!(partial("Inline { url \"part.wrl\" }").inlines.len(), 1);
}

#[test]
fn numbers_beyond_f32_are_rejected_where_they_land() {
	let mesh = wrl(
		"Shape { geometry IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 0 1 0, 1e100 0 \
		 0] } coordIndex [0 1 2 -1 0 1 3 -1] } }
		 Shape { geometry IndexedLineSet { coord Coordinate { point [0 0 0, 1e100 0 0] } coordIndex [0 \
		 1] } }
		 Shape { geometry PointSet { coord Coordinate { point [0 0 0, 1e100 0 0] } } }",
	);
	assert_eq!(mesh.stats.triangles, 1);
	assert_eq!((mesh.stats.lines, mesh.stats.points), (0, 1));
	assert_eq!(mesh.stats.skipped, 3);
	assert!(mesh.positions.iter().all(|p| p.is_finite()));
	assert!(matches!(
		parse_any(
			Format::Vrml,
			b"Transform { scale 1e100 1 1 children Shape { geometry Box { } } }",
			Input::Complete,
			&Files::default(),
		),
		Err(Error::Empty)
	));

	// A malformed number drops its field instead of shifting the tuples.
	let mesh = wrl(
		"Shape { geometry PointSet { coord Coordinate { point [0 0 0, 1.2.3 5 5, 2 2 2] } } }
		 Shape { geometry Box { } }",
	);
	assert_eq!((mesh.stats.points, mesh.stats.triangles, mesh.stats.skipped), (0, 12, 1));
}

#[test]
fn many_materials() {
	let n = 3000;
	let shape = |i: usize| {
		format!(
			"Shape {{ appearance Appearance {{ material Material {{ diffuseColor {} 0 0 }} }} \
			 geometry USE G }}\n",
			i as f32 / n as f32
		)
	};
	let mut text = String::from(
		"Shape { geometry DEF G IndexedFaceSet { coord Coordinate { point [0 0 0, 1 0 0, 0 1 0] } \
		 coordIndex [0 1 2] } }\n",
	);
	for i in 0..n {
		text.push_str(&shape(i));
	}
	for i in (0..n).rev() {
		text.push_str(&shape(i));
	}
	let mesh = wrl(&text);
	assert_eq!(mesh.materials.len(), n + 1);
	assert_eq!(mesh.parts.len(), n + 1);
	assert_eq!(mesh.stats.triangles, 2 * n + 1);
	assert!(mesh.parts.iter().skip(1).all(|p| p.range.len() == 6));
}

#[test]
fn x3d_classic_vrml() {
	let text = "#X3D V3.3 utf8\nPROFILE Interchange\nCOMPONENT Rendering:3\nMETA \"title\" \
	            \"x\"\nUNIT angle degree 0.0174532925\nShape { geometry Box { } }\nTriangleSet2D { \
	            }\n";
	let mesh = parse_any(Format::Vrml, text.as_bytes(), Input::Complete, &Files::default()).unwrap();
	assert_eq!(mesh.stats.triangles, 12);
	assert_eq!(mesh.stats.skipped, 1, "the X3D-only node");
	assert_eq!(header(b"#X3D V4.0 utf8\n"), Some(Version::X3d));
}

#[test]
fn oversized_geometry_is_refused_before_it_is_built() {
	let mesh = wrl(
		"Shape { geometry Box { } }
		 Shape { geometry ElevationGrid { xDimension 100000 zDimension 100000 } }
		 Shape { geometry Sphere { } }",
	);
	assert_eq!(mesh.stats.triangles, 12);
	assert_eq!(mesh.stats.skipped, 1);
}

/// `text` as a world.
fn world(text: &str) -> World {
	World::parse(text.as_bytes(), Input::Complete, &Files::default()).unwrap()
}

/// The node `def` names among `world`'s nodes.
fn named(world: &World, def: &str) -> NodeId {
	world
		.ids()
		.find(|&id| world.node(id).def() == Some(def.as_bytes()))
		.unwrap_or_else(|| panic!("no {def}"))
}

/// A viewer at `position` looking along −Z.
fn viewer(position: Vec3) -> Viewer {
	Viewer { position, orientation: Quat::IDENTITY, clip: Mat4::IDENTITY, aspect: 1.0 }
}

#[test]
fn bindables_bind_in_read_order() {
	let mesh = wrl(
		"Switch { whichChoice 1 choice [
			Group { children [
				DEF Early Viewpoint { position 1 1 1 description \"early\" }
				Fog { visibilityRange 50 }
			] }
			Group { children [
				DEF Late Viewpoint { position 2 2 2 jump FALSE }
				Shape { geometry Box { } }
			] }
		 ] }
		 LOD { level [ Group { } Background { skyColor [0 0 1] } ] }
		 NavigationInfo { speed 3 }
		 NavigationInfo { speed 4 }
		 WorldInfo { title \"Read order\" info [\"by me\"] }
		 WorldInfo { title \"second\" }",
	);
	let bound = mesh.viewpoint.as_ref().unwrap();
	assert_eq!(
		bound.position.to_array(),
		[1.0, 1.0, 1.0],
		"the unchosen choice's viewpoint came first"
	);
	assert_eq!(bound.name.as_deref(), Some("Early"));
	let listed: Vec<(Option<&str>, &str, bool)> = mesh
		.viewpoints
		.iter()
		.map(|v| (v.name.as_deref(), v.description.as_str(), v.jump))
		.collect();
	assert_eq!(listed, [(Some("Early"), "early", true), (Some("Late"), "", false)]);
	assert_eq!(mesh.navigation.as_ref().map(|n| n.speed), Some(3.0));
	assert_eq!(mesh.environment.fog.map(|f| f.range), Some(50.0), "fog in a hidden choice");
	let sky = mesh
		.environment
		.background
		.as_ref()
		.map(|b| b.sky_colors.clone());
	assert_eq!(sky, Some(vec![[0.0, 0.0, 1.0]]), "a background in another LOD level");
	let info = mesh.info.as_ref().unwrap();
	assert_eq!(
		(info.title.as_str(), info.info.as_slice()),
		("Read order", &["by me".to_owned()][..])
	);
	assert_bounds(&mesh, Vec3::splat(-1.0), Vec3::splat(1.0), 0.0);
}

#[test]
fn navigation_scales_with_the_bound_viewpoint() {
	let mesh = wrl(
		"NavigationInfo { speed 2 avatarSize [0.5 1 0.25] visibilityLimit 100 type \"EXAMINE\" }
		 Transform { scale 3 3 3 translation 9 0 0 children Viewpoint { } }
		 Shape { geometry Box { } }",
	);
	assert_eq!(mesh.viewpoint.as_ref().map(|v| v.position.to_array()), Some([9.0, 0.0, 30.0]));
	let nav = mesh.navigation.unwrap();
	assert_eq!(nav.types, ["EXAMINE"]);
	assert!((nav.speed - 6.0).abs() < 1e-5);
	assert_near(nav.avatar, Vec3::new(1.5, 3.0, 0.75));
	assert!((nav.visibility_limit - 300.0).abs() < 1e-3);
}

#[test]
fn fog_and_background_follow_their_frames() {
	let mesh = wrl(
		"Transform { scale 2 2 2 rotation 0 1 0 1.5707963 translation 5 0 0 children [
			Fog { color \
		 0.5 0.5 0.5 fogType \"EXPONENTIAL\" visibilityRange 10 }
			Background { skyColor [0 0 1, 1 1 \
		 1] skyAngle [1.5] groundColor [0 1 0] frontUrl [\"http://x.org/f.png\" \"sky/front.png\"] }
		 ] }
		 Shape { geometry Box { } }",
	);
	let fog = mesh.environment.fog.unwrap();
	assert!(fog.exponential);
	assert_eq!((fog.color, fog.range), ([0.5; 3], 10.0), "the range stays in the fog's units");
	assert!((Mat3::from_mat4(fog.frame).determinant() - 8.0).abs() < 1e-4);
	let background = mesh.environment.background.unwrap();
	assert_eq!(background.sky_colors, [[0.0, 0.0, 1.0], [1.0; 3]]);
	assert_eq!(background.sky_angles, [1.5]);
	assert_eq!(background.ground_colors, [[0.0, 1.0, 0.0]]);
	assert!(background.ground_angles.is_empty());
	let front = background.faces[0].as_ref().map(|m| m.source.clone());
	assert_eq!(front, Some(MapSource::Files(vec!["sky/front.png".to_owned()])));
	assert!(background.faces[1..].iter().all(Option::is_none));
	// Rotation only: no scale.
	let turned = background.rotation * Vec3::NEG_Z;
	assert_near(turned, Vec3::new(-1.0, 0.0, 0.0));
	assert!((background.rotation.determinant() - 1.0).abs() < 1e-5);
	// No visibility range: no fog.
	assert_eq!(wrl("Fog { } Shape { geometry Box { } }").environment.fog, None);
}

#[test]
fn routes_resolve_exposed_field_names_and_interfaces() {
	let world = world(
		"DEF Clock TimeSensor { loop TRUE }
		 DEF Path PositionInterpolator { key [0 1] keyValue [0 0 0, 1 0 0] }
		 DEF Mover Transform { children Shape { geometry Box { } } }
		 PROTO Spin [ eventIn SFFloat go exposedField SFColor tint 1 1 1 ] {
			DEF Turn OrientationInterpolator { set_fraction IS go }
			DEF T Transform { rotation 0 1 0 0 }
			ROUTE Turn.value_changed TO T.rotation
		 }
		 DEF S Spin { }
		 ROUTE Clock.fraction_changed TO Path.set_fraction
		 ROUTE Clock.fraction TO Path.fraction
		 ROUTE Path.value_changed TO Mover.set_translation
		 ROUTE Path.value TO Mover.translation
		 ROUTE Clock.fraction_changed TO S.go
		 ROUTE Clock.fraction_changed TO Mover.set_scale",
	);
	let (clock, path, mover, s) =
		(named(&world, "Clock"), named(&world, "Path"), named(&world, "Mover"), named(&world, "S"));
	let field = |id, name: &str| world.find(id, name.as_bytes()).unwrap();
	let routes = world.routes();
	let expect = [
		Route {
			from: clock,
			out:  field(clock, "fraction_changed"),
			to:   path,
			into: field(path, "set_fraction"),
		},
		Route {
			from: path,
			out:  field(path, "value_changed"),
			to:   mover,
			into: field(mover, "translation"),
		},
	];
	for route in expect {
		assert_eq!(routes.iter().filter(|&&r| r == route).count(), 1, "{route:?}");
	}
	let to_proto = routes
		.iter()
		.find(|r| r.to == s)
		.expect("a route into the instance");
	assert_eq!(to_proto.into, field(s, "go"));
	// Inside the instance: its own route, and the link from `go` to the
	// interpolator's eventIn.
	let body = world.body(s).unwrap();
	let turn = body[0];
	assert!(routes.iter().any(|r| r.from == turn && r.to == body[1]));
	assert_eq!(world.links(), [Link {
		instance:  s,
		interface: field(s, "go"),
		node:      turn,
		field:     field(turn, "set_fraction"),
	}]);
	// SFFloat into SFVec3f: dropped and counted.
	assert_eq!(routes.len(), 4);
	assert_eq!(world.mesh().stats.skipped, 1);
	// The routed transform gets a rig node; the instance's too.
	assert_eq!(world.mesh().rig.len(), 2);
}

#[test]
fn static_scenes_have_no_rig() {
	let mesh = wrl(
		"Transform { translation 1 0 0 children Shape { geometry Box { } } }
		 DEF T TimeSensor { } DEF S Transform { }
		 ROUTE T.isActive TO S.set_bboxCenter",
	);
	assert!(mesh.rig.is_empty() && mesh.nodes.is_none());
	assert!(mesh.scopes.is_empty());
}

#[test]
fn only_dynamic_ancestors_become_rig_nodes() {
	let world = world(
		"DEF P PositionInterpolator { key [0 1] keyValue [0 0 0, 0 5 0] }
		 Transform { translation 10 0 0 children [
			Shape { geometry Box { } }
			DEF Moved Transform { children Transform { translation 0 0 3 children
				Shape { geometry Sphere { } } } }
		 ] }
		 ROUTE P.value_changed TO Moved.set_translation",
	);
	let mesh = world.mesh();
	assert_eq!(mesh.rig.len(), 2);
	assert_eq!(mesh.rig[1].matrix, Some(Mat4::from_translation(Vec3::new(10.0, 0.0, 0.0))));
	let nodes = mesh.nodes.as_ref().unwrap();
	for (p, &node) in mesh.positions.iter().zip(nodes) {
		if node == 0 {
			assert!(p[0] >= 9.0, "the box, baked into the model frame: {p:?}");
		} else {
			assert!(p[0].abs() <= 1.0 && p[2] >= 2.0, "the sphere, in the moved frame: {p:?}");
		}
	}
	assert!(nodes.contains(&0) && nodes.contains(&1));
}

#[test]
fn set_fields_move_the_pose() {
	let mut world = world(
		"DEF P PositionInterpolator { }
		 DEF C ColorInterpolator { }
		 DEF Moved Transform { children Shape {
			appearance Appearance { material DEF M Material { diffuseColor 1 0 0 } }
			geometry Box { } } }
		 Shape { appearance Appearance { material Material { diffuseColor 1 0 0 } } geometry Cone { } }
		 ROUTE P.value_changed TO Moved.set_translation
		 ROUTE C.value_changed TO M.set_diffuseColor",
	);
	assert_eq!(world.mesh().materials.len(), 2, "the dynamic material is not shared");
	assert!(world.mesh().materials[0].dynamic);
	let v = viewer(Vec3::new(0.0, 0.0, 10.0));
	let before = world.tick(0.0, &v).version;
	assert_eq!(world.tick(1.0, &v).version, before, "nothing changed");
	let moved = named(&world, "Moved");
	let translation = world.find(moved, b"translation").unwrap();
	world.set(moved, translation, Value::Nums(vec![0.0, 3.0, 0.0], true));
	let m = named(&world, "M");
	let diffuse = world.find(m, b"diffuseColor").unwrap();
	world.set(m, diffuse, Value::Nums(vec![0.0, 0.0, 1.0], true));
	assert!(world.animating());
	let pose = world.tick(2.0, &v);
	assert!(pose.version > before && !pose.rebuilt);
	assert_eq!(pose.nodes[1], Some(Mat4::from_translation(Vec3::new(0.0, 3.0, 0.0))));
	let [(index, material)] = &pose.materials[..] else {
		panic!("{:?}", pose.materials)
	};
	assert_eq!((*index, material.diffuse), (0, Some([0.0, 0.0, 1.0])));
	assert!(!world.animating());
}

#[test]
fn set_geometry_patches_or_rebuilds() {
	let mut world = world(
		"DEF I CoordinateInterpolator { }
		 Shape { geometry IndexedFaceSet { coord DEF C Coordinate { point [0 0 0, 1 0 0, 0 1 0] } \
		 coordIndex [0 1 2] } }
		 Shape { geometry Box { } }
		 ROUTE I.value_changed TO C.set_point",
	);
	let v = viewer(Vec3::new(0.0, 0.0, 10.0));
	world.tick(0.0, &v);
	let c = named(&world, "C");
	let point = world.find(c, b"point").unwrap();
	world.set(c, point, Value::Nums(vec![0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 2.0, 0.0], true));
	let pose = world.tick(1.0, &v).clone();
	assert!(!pose.rebuilt);
	let [patch] = &pose.patches[..] else {
		panic!("{:?}", pose.patches)
	};
	assert_eq!(patch.positions.len(), 3);
	assert!(patch.positions.contains(&Vec3::new(2.0, 0.0, 0.0)));
	let first = patch.first as usize;
	assert_eq!(world.mesh().positions[first..first + 3], patch.positions[..], "the mesh follows");
	// A fourth point and a second face: the counts change, the mesh is
	// derived again.
	let ifs = world.resolve(world.roots()[1]).unwrap();
	let geometry = world.node(ifs).child(b"geometry").unwrap().id();
	let index = world.find(geometry, b"coordIndex").unwrap();
	world.set(
		c,
		point,
		Value::Nums(vec![0.0, 0.0, 0.0, 2.0, 0.0, 0.0, 0.0, 2.0, 0.0, 2.0, 2.0, 0.0], true),
	);
	world.set(geometry, index, Value::Nums(vec![0.0, 1.0, 2.0, -1.0, 1.0, 3.0, 2.0], true));
	let pose = world.tick(2.0, &v);
	assert!(pose.rebuilt && pose.patches.is_empty());
	assert_eq!(world.mesh().stats.triangles, 2 + 12);
}

#[test]
fn lod_levels_follow_the_viewer_distance() {
	let mut world = world(
		"Transform { scale 2 2 2 children LOD { center 0 0 1 range [10, 20] level [
			Shape { geometry Box { } }
			Shape { geometry Sphere { } }
			Shape { geometry Cone { } }
			Shape { geometry Cylinder { } }
		 ] } }",
	);
	assert_eq!(world.mesh().rig.len(), 5, "the model frame and a node per level");
	assert!(world.animating(), "view-dependent");
	let visible =
		|pose: &Pose| -> Vec<bool> { pose.nodes[1..].iter().map(Option::is_some).collect() };
	// Distances in the LOD's frame (scaled by ½), to its center at z = 1.
	let near = world
		.tick(0.0, &viewer(Vec3::new(0.0, 0.0, 2.0 + 18.0)))
		.clone();
	assert_eq!(visible(&near), [true, false, false, false], "d = 9");
	let middle = world
		.tick(1.0, &viewer(Vec3::new(0.0, 0.0, 2.0 + 20.0)))
		.clone();
	assert_eq!(visible(&middle), [false, true, false, false], "d = 10: the second level");
	let far = world.tick(2.0, &viewer(Vec3::new(0.0, 0.0, 2.0 + 100.0)));
	assert_eq!(
		visible(far),
		[false, false, true, false],
		"past the last range; extra levels unused"
	);
	// Without ranges the first level draws, statically.
	let mesh =
		wrl("LOD { level [ Shape { geometry Box { } } Shape { geometry Sphere { radius 9 } } ] }");
	assert!(mesh.rig.is_empty());
	assert_bounds(&mesh, Vec3::splat(-1.0), Vec3::splat(1.0), 0.0);
}

#[test]
fn billboards_face_the_viewer() {
	let mut world = world(
		"Transform { translation 5 0 0 children [
			Billboard { children Shape { geometry Box { } } }
			Billboard { axisOfRotation 0 0 0 children Shape { geometry Box { } } }
		 ] }",
	);
	assert_eq!(world.mesh().rig.len(), 3);
	// From +X of the billboard (at x = 5): its Z turns to +X about Y.
	let pose = world.tick(0.0, &viewer(Vec3::new(15.0, 7.0, 0.0)));
	let turned = pose.nodes[1].unwrap();
	assert_near(turned.transform_vector3(Vec3::Z), Vec3::new(1.0, 0.0, 0.0));
	assert_near(turned.transform_point3(Vec3::ZERO), Vec3::new(5.0, 0.0, 0.0));
	// Screen-aligned: Z at the viewer, Y along the viewer's up.
	let rolled =
		Viewer { orientation: Quat::from_rotation_z(FRAC_PI_2), ..viewer(Vec3::new(5.0, 0.0, 10.0)) };
	let pose = world.tick(1.0, &rolled);
	let aligned = pose.nodes[2].unwrap();
	assert_near(aligned.transform_vector3(Vec3::Z), Vec3::new(0.0, 0.0, 1.0));
	assert_near(aligned.transform_vector3(Vec3::Y), Vec3::new(-1.0, 0.0, 0.0));
}

#[test]
fn inlines_attach_in_their_own_scope() {
	let mut main = world(
		"Transform { translation 0 10 0 children DEF In Inline { url \"parts/wheel.wrl\" } }
		 Shape { geometry Box { } }",
	);
	assert_eq!(main.mesh().inlines[0].urls, ["parts/wheel.wrl"]);
	let wheel = world(
		"Viewpoint { position 7 7 7 }
		 NavigationInfo { headlight FALSE }
		 DirectionalLight { }
		 Shape { appearance Appearance { material Material { } texture ImageTexture { url \"rim.png\" } \
		 } geometry Sphere { } }
		 Inline { url \"../bolt.wrl\" }",
	);
	main.attach(0, wheel, "parts");
	let mesh = main.mesh();
	assert_eq!(mesh.viewpoint, Some(Viewpoint::default()), "inlined bindables never bind");
	assert!(mesh.viewpoints.is_empty());
	assert!(mesh.navigation.as_ref().unwrap().headlight);
	let urls: Vec<&[String]> = mesh.inlines.iter().map(|i| i.urls.as_slice()).collect();
	assert_eq!(urls, [&["parts/wheel.wrl".to_owned()][..], &["bolt.wrl".to_owned()][..]]);
	assert_bounds(mesh, Vec3::new(-1.0, -1.0, -1.0), Vec3::new(1.0, 11.0, 1.0), 1e-4);
	let map = mesh
		.materials
		.iter()
		.find_map(|m| m.diffuse_map.as_ref())
		.unwrap();
	assert_eq!(map.source, MapSource::Files(vec!["parts/rim.png".to_owned()]));
	// The inlined file's top-level light lights only what it inlines.
	let light = &mesh.environment.lighting.as_ref().unwrap().lights[0];
	assert!(light.scoped);
	assert!(main.tick(0.0, &viewer(Vec3::Z)).rebuilt, "the next tick reports the new mesh");
}

#[test]
fn routed_switches_hide_choices_and_their_lights() {
	let scene = |sender: &str| {
		world(&format!(
			"DEF Pick {sender}
			 DEF S Switch {{ whichChoice 0 choice [
				Shape {{ geometry Box {{ }} }}
				Group {{ children [
					PointLight {{ location 0 5 0 }}
					Shape {{ geometry Sphere {{ }} }}
				] }}
			 ] }}
			 ROUTE Pick.choice TO S.set_whichChoice"
		))
	};
	// An X3D-only sender: the route does not resolve, the switch is static.
	assert!(scene("IntegerSequencer { }").mesh().rig.is_empty());
	let mut world = scene("Script { eventOut SFInt32 choice }");
	let v = viewer(Vec3::new(0.0, 0.0, 10.0));
	let pose = world.tick(0.0, &v).clone();
	assert_eq!(pose.nodes.iter().map(Option::is_some).collect::<Vec<_>>(), [true, true, false]);
	let lights = &pose.environment.lighting.as_ref().unwrap().lights;
	assert_eq!(lights.len(), 1, "listed while its choice is hidden");
	assert_eq!((lights[0].intensity, lights[0].ambient), (0.0, 0.0));
	let s = named(&world, "S");
	let which = world.find(s, b"whichChoice").unwrap();
	world.set(s, which, Value::Nums(vec![1.0], true));
	let pose = world.tick(1.0, &v);
	assert_eq!(pose.nodes.iter().map(Option::is_some).collect::<Vec<_>>(), [true, false, true]);
	assert_eq!(pose.environment.lighting.as_ref().unwrap().lights[0].intensity, 1.0);
}
