use std::{
	io::Write as _,
	sync::atomic::{AtomicUsize, Ordering},
};

use flate2::{Compression, write::GzEncoder};
use stencil_color::PremulRgba8;
use stencil_css::FontLengthMetrics;
use stencil_encoding::base64::{Engine as _, STANDARD};
use stencil_math::Vec2;
use stencil_path::{PathSink, Seg};

use super::*;
use crate::{
	Codec, FilterImageKind, FilterKind, Font, FontFamily, MaskType, Pixels, RasterImage, TextFlow,
	TypesetGlyph, TypesetMetrics, TypesetSpan, Typesetter, WriteOptions,
	eval::{BoundsSink, HitTestSink, walk::MAX_DEPTH},
	probe,
	text::tests::TestTypesetter,
};

#[test]
fn paint_order_appends_missing_phases_without_moving_explicit_phases() {
	use crate::eval::{PaintPart, paint_sequence};

	let doc = Document::parse(r#"<path paint-order="stroke markers"/>"#).unwrap();
	let options = Options::default();
	let host = XmlHost::new(&doc, &options).unwrap();
	let units = geometry::css_units(Size::new(100.0, 100.0), 16.0);
	let computed = host.style(doc.root_element().id(), None, &units, false);
	assert_eq!(paint_sequence(&computed), [PaintPart::Stroke, PaintPart::Markers, PaintPart::Fill]);
}

fn parse(source: &str) -> Tree {
	Tree::from_str(source, &Options::default()).unwrap()
}

fn path<'a>(tree: &'a Tree, id: &str) -> &'a PathNode {
	match tree.node_by_id(id).unwrap() {
		Node::Path(path) => path,
		node => panic!("expected path {id}: {node:?}"),
	}
}

fn group<'a>(tree: &'a Tree, id: &str) -> &'a Group {
	match tree.node_by_id(id).unwrap() {
		Node::Group(group) => group,
		node => panic!("expected group {id}: {node:?}"),
	}
}

fn fill_color(path: &PathNode) -> Color {
	match &path.fill.as_ref().unwrap().paint {
		Paint::Color(color) => *color,
		paint => panic!("expected a solid color: {paint:?}"),
	}
}

fn image<'a>(tree: &'a Tree, id: &str) -> &'a ImageNode {
	let mut node = tree.node_by_id(id).expect("an element with the image ID");
	loop {
		match node {
			Node::Image(image) => return image,
			Node::Group(group) => {
				let [child] = group.children.as_slice() else {
					panic!("expected image {id}")
				};
				node = child;
			},
			_ => panic!("expected image {id}"),
		}
	}
}

fn raster_image<'a>(tree: &'a Tree, id: &str) -> &'a Arc<RasterImage> {
	let image = image(tree, id);
	let ImageKind::Raster(raster) = &image.kind else {
		panic!("expected a raster image {id}");
	};
	raster
}

/// A BMP file header plus the start of a 2×1 `BITMAPINFOHEADER`: enough for
/// the signature sniff, which needs a known DIB header size at offset 14.
const BMP: &[u8] = b"BM\x3e\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x02\0\0\0\x01\0\0\0";
const OVERSIZED_BMP: &[u8] = b"BM\xff";
const CORRUPT_PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Default)]
struct TestCodec {
	decodes: AtomicUsize,
}

impl Codec for TestCodec {
	fn probe(&self, bytes: &[u8]) -> Option<[u32; 2]> {
		match bytes {
			BMP => Some([2, 1]),
			CORRUPT_PNG => Some([1, 1]),
			_ => None,
		}
	}

	fn decode(&self, bytes: &[u8]) -> Option<Pixels> {
		self.decodes.fetch_add(1, Ordering::Relaxed);
		(bytes == BMP).then(|| Pixels {
			width:  2,
			height: 1,
			data:   vec![PremulRgba8([128, 0, 0, 128]); 2],
		})
	}
}

fn gzip(source: &[u8]) -> Vec<u8> {
	let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
	encoder.write_all(source).unwrap();
	encoder.finish().unwrap()
}

#[test]
fn basic_clip_view_box_includes_its_user_space_origin() {
	let options = Options::default();
	let doc = Document::parse(
		r#"<svg width="100" height="80" viewBox="10 20 100 80">
			<rect id="under" x="10" y="20" width="100" height="80"/>
			<rect id="top" x="10" y="20" width="100" height="80"
				style="clip-path: ellipse(25% 25% at 75% 50%) view-box"/>
		</svg>"#,
	)
	.unwrap();
	let host = XmlHost::new(&doc, &options).unwrap();
	let svg = Evaluator::new(
		&host,
		doc.root_element().id(),
		geometry::css_units(Size::new(100.0, 80.0), 12.0),
	)
	.unwrap();
	let root = RootViewport::new(Rect::new(0.0, 0.0, 100.0, 80.0));
	let hit = |x, y| {
		svg.evaluate(&mut HitTestSink::new(Vec2::new(x, y)), root, None)
			.unwrap()
			.node()
	};
	assert_eq!(hit(75.0, 50.0), host.lookup("top"));
	assert_eq!(hit(32.0, 40.0), host.lookup("under"));
}

#[test]
fn queries_share_viewports_clips_and_shadow_tree_paint() {
	let options = Options::default();
	let doc = Document::parse(
		r##"<svg width="40" height="20">
		<defs><rect id="tile" width="12" height="10" fill="none"/></defs>
		<rect id="under" width="40" height="20"/>
		<g id="clipped" clip-path="inset(0 6px 0 0)">
			<svg x="4" y="2" width="12" height="10" viewBox="0 0 12 10">
				<use id="instance" href="#tile" pointer-events="fill"/>
			</svg>
		</g>
	</svg>"##,
	)
	.unwrap();
	let host = XmlHost::new(&doc, &options).unwrap();
	let svg = Evaluator::new(
		&host,
		doc.root_element().id(),
		geometry::css_units(Size::new(40.0, 20.0), 12.0),
	)
	.unwrap();
	let root = RootViewport::new(Rect::new(0.0, 0.0, 40.0, 20.0));
	let hit = |x| {
		svg.evaluate(&mut HitTestSink::new(Vec2::new(x, 7.0)), root, None)
			.unwrap()
			.node()
	};
	assert_eq!(hit(7.0), host.lookup("instance"));
	assert_eq!(hit(13.0), host.lookup("under"));

	let mut bounds = BoundsSink::for_node(host.lookup("clipped").unwrap());
	svg.evaluate(&mut bounds, root, None).unwrap();
	assert_eq!(bounds.measured().object, Some(Rect::new(4.0, 2.0, 12.0, 10.0)));
	assert_eq!(bounds.measured().ink, None);

	let mut definition = BoundsSink::for_node(host.lookup("tile").unwrap());
	svg.evaluate(&mut definition, root, None).unwrap();
	assert_eq!(definition.measured().object, None);
}

#[test]
fn hit_test_respects_dashes_and_stroke_caps() {
	let options = Options::default();
	let doc = Document::parse(
		r#"<svg width="40" height="20">
		<path id="dash" d="M5 10H35" stroke="red" stroke-width="2"
			stroke-dasharray="4 4" stroke-linecap="butt"/>
	</svg>"#,
	)
	.unwrap();
	let host = XmlHost::new(&doc, &options).unwrap();
	let svg = Evaluator::new(
		&host,
		doc.root_element().id(),
		geometry::css_units(Size::new(40.0, 20.0), 12.0),
	)
	.unwrap();
	let root = RootViewport::new(Rect::new(0.0, 0.0, 40.0, 20.0));
	let hit = |x| {
		svg.evaluate(&mut HitTestSink::new(Vec2::new(x, 10.0)), root, None)
			.unwrap()
			.node()
	};
	assert_eq!(hit(7.0), host.lookup("dash"));
	assert_eq!(hit(11.0), None);
	assert_eq!(hit(4.5), None);
}

#[test]
fn identical_resource_uses_share_the_resolved_tree_definition() {
	let tree = parse(
		r#"<svg width="8" height="8">
		<defs><pattern id="p" patternUnits="userSpaceOnUse" width="4" height="4">
			<rect width="2" height="2"/>
		</pattern></defs>
		<rect id="a" width="5" height="5" fill="url(#p)"/>
		<rect id="b" width="5" height="5" fill="url(#p)"/>
	</svg>"#,
	);
	let pattern = |id| {
		let Paint::Pattern(pattern) = &path(&tree, id).fill.as_ref().unwrap().paint else {
			panic!("expected resolved pattern");
		};
		pattern
	};
	assert!(Arc::ptr_eq(pattern("a"), pattern("b")));
}

#[test]
fn positioned_sink_glyphs_match_nested_span_outlines_and_queries() {
	let options = Options::default();
	let doc = Document::parse(concat!(
		r#"<svg width="80" height="50"><text id="text" x="10" y="20">A"#,
		r#"<tspan id="outer" dx="3" dy="4" font-family="Outer" font-size="14">B"#,
		r#"<tspan id="inner" dx="-2" dy="5" font-family="Inner" font-size="16">C</tspan>D</tspan>E"#,
		r#"</text></svg>"#,
	))
	.unwrap();
	let host = XmlHost::new(&doc, &options).unwrap();
	let svg = Evaluator::new(
		&host,
		doc.root_element().id(),
		geometry::css_units(Size::new(80.0, 50.0), 12.0),
	)
	.unwrap();
	let root = RootViewport::new(Rect::new(0.0, 0.0, 80.0, 50.0));
	let mut shaping = SharedShaper::new(&TestTypesetter, &options.font_family);
	let mut sink = TreeBuilder { glyphs: Some(Vec::new()), ..TreeBuilder::default() };
	let output = svg.evaluate(&mut sink, root, Some(&mut shaping)).unwrap();
	let text = host.lookup("text").unwrap();
	let outer = host.lookup("outer").unwrap();
	let inner = host.lookup("inner").unwrap();
	assert_eq!(sink.glyphs.unwrap(), [
		(text, 0, 12.0, Vec2::new(10.0, 20.0)),
		(outer, 3, 14.0, Vec2::new(23.0, 24.0)),
		(inner, 7, 16.0, Vec2::new(31.0, 29.0)),
		(outer, 3, 14.0, Vec2::new(41.0, 29.0)),
		(text, 0, 12.0, Vec2::new(51.0, 29.0)),
	]);
	let Node::Group(root_group) = &output[0] else {
		panic!("expected evaluator root")
	};
	let Node::Text(text) = root_group.node_by_id("text").unwrap() else {
		panic!("expected text")
	};
	let [Node::Path(outline)] = text.flattened.children.as_slice() else {
		panic!("expected a combined outline")
	};
	let starts: Vec<_> = outline
		.data
		.segs()
		.iter()
		.filter_map(|segment| {
			if let Seg::Move(p) = segment {
				Some(*p)
			} else {
				None
			}
		})
		.collect();
	assert_eq!(starts, [
		Vec2::new(10.0, 16.0),
		Vec2::new(23.0, 19.0),
		Vec2::new(31.0, 23.0),
		Vec2::new(41.0, 24.0),
		Vec2::new(51.0, 25.0),
	]);

	// Text object bounds union the glyph cells, not the outlines. The inner
	// cell spans its advance and the shaped face's ascent (11) and descent (3).
	assert_eq!(text.bounding_box, Rect::new(10.0, 12.0, 51.0, 20.0));
	let mut bounds = BoundsSink::for_node(inner);
	svg.evaluate(&mut bounds, root, Some(&mut shaping)).unwrap();
	assert_eq!(bounds.measured().object, Some(Rect::new(31.0, 18.0, 10.0, 14.0)));
	// Hit testing uses that same cell, including the area outside the outline.
	for point in [Vec2::new(34.0, 25.0), Vec2::new(39.0, 19.0)] {
		let hit = svg
			.evaluate(&mut HitTestSink::new(point), root, Some(&mut shaping))
			.unwrap();
		assert_eq!(hit.node(), Some(inner));
	}
}

#[test]
fn svg_text_span_client_rect_projects_the_local_cell_union() {
	let options = Options::default();
	let doc = Document::parse(
		r#"<svg width="120" height="100">
			<text><tspan id="plain" x="10 42" y="18 38">AB</tspan></text>
			<g transform="matrix(1 -.5 .5 1 12 30)">
				<text><tspan id="transformed" x="10 42" y="18 38">AB</tspan></text>
			</g>
		</svg>"#,
	)
	.unwrap();
	let host = XmlHost::new(&doc, &options).unwrap();
	let size = Size::new(120.0, 100.0);
	let svg =
		Evaluator::new(&host, doc.root_element().id(), geometry::css_units(size, 12.0)).unwrap();
	let root = RootViewport::new(Rect::from_origin_size(Vec2::ZERO, size));
	let mut shaping = SharedShaper::new(&TestTypesetter, &options.font_family);
	let mut measure = |mut sink: BoundsSink<_>| {
		svg.evaluate(&mut sink, root, Some(&mut shaping)).unwrap();
		sink.measured()
	};
	let plain = host.lookup("plain").unwrap();
	let transformed = host.lookup("transformed").unwrap();
	let local = measure(BoundsSink::for_node(plain)).object.unwrap();
	let tight = measure(BoundsSink::for_node(transformed));
	let client = measure(BoundsSink::client_rect(transformed));
	let map = Affine2::from_cols_array(&[1.0, -0.5, 0.5, 1.0, 12.0, 30.0]);
	assert_eq!(client.object, Some(local.transform(&map)));
	assert!(client.object.unwrap().h > tight.object.unwrap().h);
	assert_eq!(client.ink, tight.ink);
}

#[test]
fn root_view_box_and_authored_transform_own_the_content_directly() {
	let tree = parse(
		r#"<svg id="root" width="16" height="16" viewBox="0 0 64 64" transform="translate(2 3)">
		<path id="icon" d="M0 0 H64 V64 H0 Z"/>
	</svg>"#,
	);
	let root = tree.root();
	assert_eq!(root.id, "root");
	assert_eq!(
		root.transform,
		Affine2::from_translation(Vec2::new(2.0, 3.0)) * Affine2::from_scale(Vec2::splat(0.25))
	);
	assert_eq!(root.abs_transform, root.transform);
	let [Node::Path(icon)] = root.children.as_slice() else {
		panic!("expected the path directly under the SVG root")
	};
	assert_eq!(icon.id, "icon");
	assert_eq!(icon.abs_transform, root.transform);
	assert_eq!(icon.bounding_box.transform(&icon.abs_transform), Rect::new(2.0, 3.0, 16.0, 16.0));
}

#[test]
fn css_reference_boxes_affect_geometry_and_percentage_translations() {
	let tree = parse(
		r#"<svg width="200" height="100" viewBox="10 20 100 50">
			<style>rect { transform-origin:center; transform:scale(2) translateX(50%) }</style>
			<rect id="fill" x="20" y="25" width="10" height="6" transform-box="content-box"/>
			<rect id="stroke" x="20" y="25" width="10" height="6" stroke="red" stroke-width="4"
				style="transform-box:border-box"/>
			<rect id="viewport" x="20" y="25" width="10" height="6" style="transform-box:view-box;
				transform:scale(2); transform-origin:0 0"/>
			<g style="transform-box:fill-box; transform-origin:0 0; transform:scale(2)">
				<rect id="contained" x="20" y="40" width="5" height="5" style="transform:translateX(10px)"/>
			</g>
		</svg>"#,
	);
	let bounds = |id| tree.node_by_id(id).unwrap().abs_bounding_box();
	assert_eq!(bounds("fill"), Rect::new(30.0, 4.0, 40.0, 24.0));
	assert_eq!(bounds("stroke"), Rect::new(38.0, 4.0, 40.0, 24.0));
	assert_eq!(bounds("viewport"), Rect::new(60.0, 60.0, 40.0, 24.0));
	assert_eq!(bounds("contained"), Rect::new(40.0, 40.0, 20.0, 20.0));
}

#[test]
fn shapes_share_root_view_box_and_aspect_alignment() {
	let tree = parse(
		r#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="50"
		viewBox="10 20 20 20" preserveAspectRatio="xMaxYMid meet">
		<rect id="r" x="10" y="20" width="4" height="4"/>
		<circle id="c" cx="20" cy="30" r="2"/><ellipse id="e" cx="20" cy="30" rx="3" ry="2"/>
		<line id="l" x1="10" x2="12" y1="20" y2="23" stroke="red"/>
		<polyline id="pl" points="10,20 12,20 12,23"/><polygon id="pg" points="10,20 12,20 12,23"/>
		<path id="p" d="M10 20 H12 V23 Z"/>
	</svg>"#,
	);
	assert_eq!(tree.size(), Size::new(100.0, 50.0));
	assert_eq!(tree.node_by_id("r").unwrap().abs_bounding_box(), Rect::new(50.0, 0.0, 10.0, 10.0));
	assert_eq!(path(&tree, "c").bounding_box, Rect::new(18.0, 28.0, 4.0, 4.0));
	assert_eq!(path(&tree, "e").bounding_box, Rect::new(17.0, 28.0, 6.0, 4.0));
	for id in ["l", "pl", "pg", "p"] {
		assert_eq!(path(&tree, id).bounding_box, Rect::new(10.0, 20.0, 2.0, 3.0));
	}
	assert_eq!(
		parse(r#"<svg width="2em" viewBox="0 0 4 2" font-size="10"/>"#).size(),
		Size::new(20.0, 10.0)
	);
	assert_eq!(
		parse(r#"<svg width="50%" height="25%" viewBox="0 0 40 20"/>"#).size(),
		Size::new(20.0, 5.0)
	);
}

#[test]
fn root_transform_origin_is_measured_in_the_outer_viewport() {
	for (origin, expected) in [
		("", Rect::new(30.0, 20.0, 10.0, 10.0)),
		(r#"transform-origin="25% 75%""#, Rect::new(15.0, 30.0, 10.0, 10.0)),
	] {
		let tree = parse(&format!(
			r#"<svg width="120" height="80" viewBox="20 10 60 40" transform="scale(.5)" {origin}>
				<rect id="rect" x="20" y="10" width="10" height="10"/>
			</svg>"#,
		));
		assert_eq!(tree.node_by_id("rect").unwrap().abs_bounding_box(), expected);
	}
}

#[test]
fn standalone_background_covers_the_viewport_not_just_the_viewbox() {
	let tree = parse(
		r#"<svg width="100" height="50" viewBox="-10 -10 25 25" style="background-color:#0000ff80">
			<rect id="art" width="15" height="15"/>
		</svg>"#,
	);
	let [backdrop, art] = tree.root().children.as_slice() else {
		panic!("expected a viewport backdrop underneath the artwork");
	};
	let Node::Path(path) = backdrop else {
		panic!("expected a painted backdrop")
	};
	assert_eq!(art.id(), "art");
	assert_eq!(backdrop.abs_bounding_box(), Rect::new(0.0, 0.0, 100.0, 50.0));
	assert_eq!(fill_color(path), Color::Rgb(Rgb8::new(0, 0, 255)));
	assert!((path.fill.as_ref().unwrap().opacity - 128.0 / 255.0).abs() < 1e-6);
}

#[test]
fn system_language_matches_user_tags_and_only_extends_them_at_subtag_boundaries() {
	let options = Options { languages: vec!["en-US".into()], ..Options::default() };
	let rejected = Tree::from_str(
		r#"<svg systemLanguage="en"><rect id="hidden" width="20" height="20"/></svg>"#,
		&options,
	)
	.unwrap();
	assert!(rejected.node_by_id("hidden").is_none());
	let accepted = Tree::from_str(
		r#"<svg systemLanguage="en-us">
			<rect id="british" systemLanguage="en-GB" width="20" height="20"/>
			<rect id="american" systemLanguage="fr, EN-us" width="20" height="20"/>
			<rect id="extended" systemLanguage="en-US-x-example" width="20" height="20"/>
		</svg>"#,
		&options,
	)
	.unwrap();
	assert!(accepted.node_by_id("british").is_none());
	assert!(accepted.node_by_id("american").is_some());
	assert!(accepted.node_by_id("extended").is_some());

	let tree = parse(
		r#"<svg>
			<rect id="british" systemLanguage="en-GB" width="20" height="20"/>
			<rect id="american" systemLanguage="EN-us" width="20" height="20"/>
			<rect id="empty" systemLanguage="" width="20" height="20"/>
			<switch>
				<rect id="whitespace" systemLanguage="  " width="20" height="20"/>
				<rect id="no-boundary" systemLanguage="eng" width="20" height="20"/>
				<rect id="selected" systemLanguage="en-US" width="20" height="20"/>
				<rect id="fallback" width="20" height="20"/>
			</switch>
		</svg>"#,
	);
	for id in ["british", "american", "selected"] {
		assert!(tree.node_by_id(id).is_some(), "{id}");
	}
	for id in ["empty", "whitespace", "no-boundary", "fallback"] {
		assert!(tree.node_by_id(id).is_none(), "{id}");
	}
}

#[test]
fn use_ignores_symbol_transforms_but_keeps_viewbox_and_instance_placement() {
	let tree = parse(
		r##"<svg width="100" height="60">
			<symbol id="attribute" transform="skewX(30)" viewBox="0 0 10 10">
				<rect id="left" y="2" width="4" height="4"/>
			</symbol>
			<symbol id="property" style="transform:skewX(30deg)" viewBox="0 0 10 10">
				<rect id="right" y="2" width="4" height="4"/>
			</symbol>
			<use href="#attribute" x="10" width="20" height="20" transform="translate(5)"/>
			<use href="#property" x="45" width="20" height="20"/>
		</svg>"##,
	);
	let left = path(&tree, "left");
	assert_eq!(left.bounding_box.transform(&left.abs_transform), Rect::new(15.0, 4.0, 8.0, 8.0));
	let right = path(&tree, "right");
	assert_eq!(right.bounding_box.transform(&right.abs_transform), Rect::new(45.0, 4.0, 8.0, 8.0));
}

#[test]
fn rectangle_coordinates_and_css_dimensions_agree_on_length_units() {
	for (length, expected) in [
		("1cM", 96.0 / 2.54),
		("1Mm", 96.0 / 25.4),
		("1Q", 96.0 / 101.6),
		("1IN", 96.0),
		("1pT", 96.0 / 72.0),
		("1Pc", 16.0),
		("1PX", 1.0),
		("1eM", 20.0),
		("1Ex", 10.0),
		("1CH", 10.0),
		// With no font backend, cap height falls back to the default 0.8em
		// ascent.
		("1CaP", 16.0),
		("1iC", 20.0),
		("1lH", 24.0),
		("1ReM", 16.0),
		("1rLh", 19.2),
		("1vW", 2.0),
		("1Vh", 1.0),
		("1Vi", 2.0),
		("1vB", 1.0),
		("1vMiN", 1.0),
		("1VmAx", 2.0),
	] {
		let tree = parse(&format!(
			r#"<svg width="200" height="100" font-size="16"><rect id="rect"
				font-size="20" x="{length}" y="{length}" width="{length}" height="{length}"/></svg>"#
		));
		let rect = path(&tree, "rect").bounding_box;
		for value in [rect.x, rect.y, rect.w, rect.h] {
			assert!((value - expected).abs() < 0.001, "{length}: {rect:?}");
		}
	}
}

#[derive(Default)]
struct UnitFonts(AtomicUsize);

impl Typesetter for UnitFonts {
	fn typeset(&self, _: &str, _: &[TypesetSpan<'_>], _: TextFlow, _: &mut Vec<TypesetGlyph>) {
		panic!("a length must not shape text");
	}

	fn metrics(&self, _: Option<u32>, _: &Font, _: f32) -> TypesetMetrics {
		panic!("lengths must not query the text layout metrics");
	}

	fn length_metrics(&self, font: &Font, size: f32) -> FontLengthMetrics {
		self.0.fetch_add(1, Ordering::Relaxed);
		for family in &font.families {
			match family {
				// Noto Sans metrics, divided by its 1000 units per em.
				FontFamily::Named(name) if name == "Noto Sans" => {
					return FontLengthMetrics {
						x_height: Some(0.536),
						zero_advance: Some(0.572),
						cap_height: Some(0.714),
						line_height: Some(1.362),
						..FontLengthMetrics::default()
					};
				},
				FontFamily::Named(name) if name == "Optical Face" => {
					return FontLengthMetrics {
						zero_advance: Some(if size < 24.0 { 0.625 } else { 0.5 }),
						uses_optical_size: true,
						..FontLengthMetrics::default()
					};
				},
				FontFamily::Named(name) if name == "Fixture CJK" => {
					return FontLengthMetrics {
						water_advance: Some(0.875),
						line_height: Some(1.5),
						..FontLengthMetrics::default()
					};
				},
				_ => {},
			}
		}
		FontLengthMetrics::default()
	}

	fn outline(&self, _: u32, _: u16, _: f32, _: Affine2, _: &mut dyn PathSink) {
		panic!("a length must not outline glyphs");
	}
}

#[test]
fn rectangle_lengths_use_first_available_font_and_document_root() {
	let fonts = Arc::new(UnitFonts::default());
	let options = Options { typesetter: Some(fonts.clone()), ..Options::default() };
	let tree = Tree::from_str(
		r#"<svg width="200" height="100" font-size="16" font-family="Missing, 'Noto Sans'" line-height="50">
			<rect id="ch" font-size="32" x="1ch" width="9ch" height="2"/>
			<rect id="css-ch" font-size="32" x="1ch" style="width:calc(9ch + 2px)" height="2"/>
			<rect id="translated" font-size="32" style="transform:translateY(1ch)" width="2" height="2"/>
			<rect id="ex" font-size="40" x="1ex" width="8ex" height="2"/>
			<rect id="cap" font-size="40" x="1cap" width="2cap" height="2"/>
			<rect id="ic-fallback" font-size="32" x="1ic" width="2ic" height="2"/>
			<rect id="lh" font-size="32" line-height="50" x="1lh" width="2lh" height="2"/>
			<rect id="root" font-size="32" font-family="Fixture CJK" x="1rlh" width="1rem" height="2"/>
			<rect id="ic" font-size="32" font-family="Fixture CJK" x="1ic" width="1lh" height="2"/>
			<rect id="font-size" font-size="2ch" font-family="Fixture CJK" x="1em" width="2" height="2"/>
		</svg>"#,
		&options,
	)
	.unwrap();
	for (id, x, width) in [
		("ch", 18.304, 164.736),
		("css-ch", 18.304, 166.736),
		("ex", 21.44, 171.52),
		("cap", 28.56, 57.12),
		("ic-fallback", 32.0, 64.0),
		("lh", 43.584, 87.168),
		("root", 21.792, 16.0),
		("ic", 28.0, 48.0),
		("font-size", 18.304, 2.0),
	] {
		let bounds = path(&tree, id).bounding_box;
		assert!((bounds.x - x).abs() < 0.001 && (bounds.w - width).abs() < 0.001, "{id}: {bounds:?}");
	}
	let translated = group(&tree, "translated");
	assert!((translated.abs_transform.translation.y - 18.304).abs() < 0.001);
	assert_eq!(fonts.0.load(Ordering::Relaxed), 2);
}

#[test]
fn relative_lengths_use_the_document_default_after_authored_families() {
	let options = Options {
		font_family: "Noto Sans".into(),
		typesetter: Some(Arc::new(UnitFonts::default())),
		..Options::default()
	};
	let tree = Tree::from_str(
		r#"<svg width="200" height="100">
			<rect id="bounds" font-family="Missing" font-size="40" x="1ex" width="1cap" height="2"/>
		</svg>"#,
		&options,
	)
	.unwrap();
	let bounds = path(&tree, "bounds").bounding_box;
	assert!((bounds.x - 21.44).abs() < 0.001 && (bounds.w - 28.56).abs() < 0.001);
}

#[test]
fn optical_font_metrics_are_reused_only_at_the_same_size() {
	let fonts = Arc::new(UnitFonts::default());
	let options = Options { typesetter: Some(fonts.clone()), ..Options::default() };
	let tree = Tree::from_str(
		r#"<svg width="200" height="100" font-family="Optical Face">
			<rect id="small" font-size="16" x="1ch" width="1ch" height="2"/>
			<rect id="large" font-size="32" x="1ch" width="1ch" height="2"/>
			<rect id="small-again" font-size="16" x="1ch" width="1ch" height="2"/>
		</svg>"#,
		&options,
	)
	.unwrap();
	assert_eq!(path(&tree, "small").bounding_box, Rect::new(10.0, 0.0, 10.0, 2.0));
	assert_eq!(path(&tree, "large").bounding_box, Rect::new(16.0, 0.0, 16.0, 2.0));
	assert_eq!(path(&tree, "small-again").bounding_box, Rect::new(10.0, 0.0, 10.0, 2.0));
	assert_eq!(fonts.0.load(Ordering::Relaxed), 2);
}

#[test]
fn svg_attribute_math_respects_dpi_while_css_uses_standard_pixels() {
	let tree = Tree::from_str(
		r#"<svg width="200" height="100" font-size="20" style="line-height:30px">
			<rect id="attribute" x="calc(1rem + 1px)" width="calc(1in + 1rlh)" height="10"/>
			<rect id="css" x="calc(1rem + 1px)" style="width:calc(1in + 1rlh)" height="10"/>
		</svg>"#,
		&Options { dpi: 120.0, ..Options::default() },
	)
	.unwrap();
	assert_eq!(path(&tree, "attribute").bounding_box, Rect::new(21.0, 0.0, 150.0, 10.0));
	assert_eq!(path(&tree, "css").bounding_box, Rect::new(21.0, 0.0, 126.0, 10.0));
}

#[test]
fn logical_viewport_lengths_follow_the_writing_axes() {
	let tree = parse(
		r#"<svg width="200" height="100" writing-mode="vertical-rl">
			<rect id="axes" writing-mode="horizontal-tb" x="5vi" y="5vb" width="30vi" height="30vb"/>
		</svg>"#,
	);
	assert_eq!(path(&tree, "axes").bounding_box, Rect::new(5.0, 10.0, 30.0, 60.0));
	assert_eq!(
		probe(
			br#"<svg viewBox="0 0 200 100" writing-mode="vertical-rl" width="50vi" height="25vb"/>"#
		),
		Some(Size::new(50.0, 50.0)),
	);
}

#[test]
fn font_metrics_are_not_queried_when_lengths_do_not_need_them() {
	let fonts = Arc::new(UnitFonts::default());
	let options = Options { typesetter: Some(fonts.clone()), ..Options::default() };
	let tree = Tree::from_str(
		r#"<svg width="200" height="100" font-size="20" style="line-height:150%">
			<rect id="unchanged" font-family="Noto Sans" x="1em" width="20vw" height="50%"/>
			<rect id="explicit" font-size="10" x="1lh" y="1rlh" width="10" height="10"/>
		</svg>"#,
		&options,
	)
	.unwrap();
	assert_eq!(path(&tree, "unchanged").bounding_box, Rect::new(20.0, 0.0, 40.0, 50.0));
	assert_eq!(path(&tree, "explicit").bounding_box, Rect::new(30.0, 30.0, 10.0, 10.0));
	assert_eq!(fonts.0.load(Ordering::Relaxed), 0);
}

#[test]
fn system_language_does_not_disable_referenced_definitions() {
	let options = Options { languages: vec!["en-US".into()], ..Options::default() };
	let tree = Tree::from_str(
		r##"<svg width="100" height="100">
			<defs>
				<clipPath id="clip" systemLanguage="ru-RU">
					<rect id="clip-outline" width="20" height="20"/>
					<rect id="excluded-outline" width="40" height="40" systemLanguage="ru-RU"/>
				</clipPath>
				<symbol id="symbol" systemLanguage="ru-RU">
					<rect id="symbol-outline" width="10" height="10"/>
				</symbol>
			</defs>
			<rect id="clipped" width="50" height="50" clip-path="url(#clip)"/>
			<use id="instance" href="#symbol"/>
		</svg>"##,
		&options,
	)
	.unwrap();
	let clip = group(&tree, "clipped").clip_path.as_ref().unwrap();
	assert_eq!(shape(&clip.root, "clip-outline").bounding_box, Rect::new(0.0, 0.0, 20.0, 20.0));
	assert!(clip.root.node_by_id("excluded-outline").is_none());
	assert_eq!(
		shape(group(&tree, "instance"), "symbol-outline")
			.bounding_box
			.size(),
		Size::splat(10.0)
	);
}

#[test]
fn switch_skips_unknown_or_foreign_elements_but_not_hidden_selected_children() {
	let tree = parse(
		r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:foreign="urn:test">
			<switch>
				<foreign:rect id="foreign" width="10" height="10"/>
				<rect xmlns="" id="unnamespaced" width="10" height="10"/>
				<unknown/>
				<rect id="chosen" width="20" height="20"/>
				<rect id="alternate" width="30" height="30"/>
			</switch>
			<switch>
				<rect display="none" width="10" height="10"/>
				<rect id="not-selected" width="20" height="20"/>
			</switch>
		</svg>"#,
	);
	assert!(tree.node_by_id("chosen").is_some());
	assert!(tree.node_by_id("alternate").is_none());
	assert!(tree.node_by_id("not-selected").is_none());
}

#[test]
fn overflow_auto_does_not_clip_svg_or_marker_content() {
	let tree = parse(
		r#"<svg width="50" height="50">
			<marker id="m" overflow="auto"><rect id="head" width="10" height="10"/></marker>
			<path id="marked" d="M10 10 H20" marker-start="url(#m)"/>
			<svg id="nested" width="10" height="10" overflow="auto"><rect width="20" height="20"/></svg>
		</svg>"#,
	);
	assert!(group(&tree, "nested").clip_path.is_none());
	let marked = group(&tree, "marked");
	let [_, Node::Group(marker)] = marked.children.as_slice() else {
		panic!("expected a marker painted after the shape");
	};
	assert!(marker.clip_path.is_none());
	assert_eq!(shape(marker, "head").bounding_box, Rect::new(0.0, 0.0, 10.0, 10.0));
}

#[test]
fn image_auto_dimensions_use_the_intrinsic_ratio_and_size() {
	let tree = parse(concat!(
		r#"<svg width="100" height="100">"#,
		r#"<image id="wide" width="50" href="data:image/svg+xml,%3Csvg%20width='20'%20height='10'/%3E"/>"#,
		r#"<image id="tall" height="25" href="data:image/svg+xml,%3Csvg%20width='20'%20height='10'/%3E"/>"#,
		r#"<image id="auto" href="data:image/svg+xml,%3Csvg%20width='20'%20height='10'/%3E"/>"#,
		"</svg>",
	));
	for (id, size) in [
		("wide", Size::new(50.0, 25.0)),
		("tall", Size::new(50.0, 25.0)),
		("auto", Size::new(20.0, 10.0)),
	] {
		assert_eq!(image(&tree, id).size, size);
	}
}

#[test]
fn rect_ch_offsets_and_dimensions_use_the_same_font_relative_length() {
	let tree = parse(
		r#"<svg width="100" height="100" font-size="20">
			<rect id="letter" x="1ch" y="2ch" width="3ch" height="4ch"/>
		</svg>"#,
	);
	assert_eq!(path(&tree, "letter").bounding_box, Rect::new(10.0, 20.0, 30.0, 40.0));
}

#[test]
fn plus_lighter_survives_tree_building_and_serialization() {
	let tree = parse(
		r#"<svg><rect id="highlight" width="10" height="10" style="mix-blend-mode:plus-lighter"/></svg>"#,
	);
	assert_eq!(group(&tree, "highlight").blend_mode, crate::BlendMode::PlusLighter);
	let xml = tree.to_svg_string(&WriteOptions::default());
	assert_eq!(group(&parse(&xml), "highlight").blend_mode, crate::BlendMode::PlusLighter);
}

#[test]
fn blend_and_isolation_apply_as_css_only() {
	let tree = parse(
		r#"<svg>
			<g id="attributes" isolation="isolate" mix-blend-mode="multiply"><rect width="10" height="10"/></g>
			<g id="styles" style="isolation:isolate;mix-blend-mode:multiply"><rect width="10" height="10"/></g>
		</svg>"#,
	);
	assert!(!group(&tree, "attributes").isolate);
	assert_eq!(group(&tree, "attributes").blend_mode, crate::BlendMode::Normal);
	assert!(group(&tree, "styles").isolate);
	assert_eq!(group(&tree, "styles").blend_mode, crate::BlendMode::Multiply);
}

#[test]
fn svg_stylesheets_handle_xml_comments_mime_and_geometry_declarations() {
	let tree = parse(
		r#"<svg xmlns="http://www.w3.org/2000/svg" version="1.1">
			<style>.comment { fill: red }<!-- XML comment -->.comment { fill: green }</style>
			<style type="">.empty { fill: blue }</style>
			<style type="TEXT/CSS">.upper { fill: lime; height: 10px }</style>
			<style xmlns="">rect { fill: yellow !important }</style>
			<rect id="comment" class="comment" width="10" style="height:10px"/>
			<rect id="empty" class="empty" width="10" height="10"/>
			<rect id="upper" class="upper" width="10"/>
		</svg>"#,
	);
	for (id, color) in [
		("comment", Rgb8::new(0, 128, 0)),
		("empty", Rgb8::new(0, 0, 255)),
		("upper", Rgb8::new(0, 255, 0)),
	] {
		let element = path(&tree, id);
		assert_eq!(fill_color(element), Color::Rgb(color));
		assert_eq!(element.bounding_box.size(), Size::splat(10.0));
	}
}

#[test]
fn svg_geometry_cascades_and_resolves_percentages_in_local_user_space() {
	let tree = parse(
		r#"
		<svg width="200" height="100" viewBox="0 0 200 100">
			<style>
				.track { d: path("M20 5 H30 V15 H20 Z") }
				.square { y: 50%; x: 25% }
			</style>
			<g style="cx: 50%">
				<circle id="circle" cx="4" cy="25%" r="3" style="cx:inherit; r:10%; r:-9px"/>
			</g>
			<path id="track" class="track" d="M1 1 H3 V3 H1 Z"/>
			<path id="removed" class="track" d="M1 1 H3 V3 H1 Z" style="d:initial"/>
			<rect id="square" class="square" x="90" y="2" width="10" height="10" style="x:initial"/>
		</svg>
	"#,
	);
	let circle = path(&tree, "circle").bounding_box;
	assert!(circle.center().abs_diff_eq(Vec2::new(100.0, 25.0), 0.001));
	assert!((circle.w - 200.0_f32.hypot(100.0) / std::f32::consts::SQRT_2 * 0.2).abs() < 0.001);
	assert_eq!(path(&tree, "track").bounding_box, Rect::new(20.0, 5.0, 10.0, 10.0));
	assert!(tree.node_by_id("removed").is_none());
	assert_eq!(path(&tree, "square").bounding_box, Rect::new(0.0, 50.0, 10.0, 10.0));
}

#[test]
fn oversized_custom_options_leave_room_for_local_overrides() {
	let options = Options {
		properties: vec![("--unused".into(), "x".repeat(4 << 20)), ("--paint".into(), "red".into())],
		..Options::default()
	};
	let tree = Tree::from_str(
		r#"<svg><rect id="inherited" width="1" height="1" style="fill:var(--unused, var(--paint))"/>
<rect id="local" width="1" height="1" style="--paint:blue;fill:var(--paint)"/></svg>"#,
		&options,
	)
	.unwrap();
	assert_eq!(fill_color(path(&tree, "inherited")), Color::Rgb(Rgb8([255, 0, 0])));
	assert_eq!(fill_color(path(&tree, "local")), Color::Rgb(Rgb8([0, 0, 255])));
}

#[test]
fn computed_css_paint_respects_source_order_and_custom_properties() {
	let options = Options {
		style_sheet: Some("#override, #inline { color: blue }".into()),
		..Options::default()
	};
	let tree = Tree::from_str(
		r#"<svg>
		<style>g { --paint: #00ff00 } .paint { fill: currentColor; color: var(--paint) }</style>
		<g><rect id="sheet" class="paint" fill="red" width="2" height="2"/>
		<rect id="override" class="paint" width="2" height="2"/>
		<rect id="inline" class="paint" style="color: red" width="2" height="2"/></g>
	</svg>"#,
		&options,
	)
	.unwrap();
	for (id, rgb) in [("sheet", [0, 255, 0]), ("override", [0, 0, 255]), ("inline", [255, 0, 0])] {
		assert_eq!(fill_color(path(&tree, id)), Color::Rgb(Rgb8(rgb)));
	}
}

#[test]
fn gradient_templates_preserve_units_and_inherit_stops() {
	let tree = parse(
		r##"<svg xmlns:xlink="http://www.w3.org/1999/xlink">
		<defs>
			<linearGradient id="base"><stop offset="0" stop-color="red"/><stop offset="1" stop-color="blue"/></linearGradient>
			<linearGradient id="linear" xlink:href="#base" x2="50%"/>
			<radialGradient id="radialBase" gradientUnits="userSpaceOnUse" cx="8" cy="4" r="5">
				<stop offset="0" stop-color="yellow"/><stop offset="1" stop-color="green"/>
			</radialGradient>
			<radialGradient id="radial" xlink:href="#radialBase" cx="9"/>
		</defs>
		<rect id="l" x="2" y="3" width="10" height="6" fill="url(#linear)"/>
		<rect id="r" width="20" height="10" fill="url(#radial)"/>
	</svg>"##,
	);
	let Paint::LinearGradient(linear) = &path(&tree, "l").fill.as_ref().unwrap().paint else {
		panic!("missing linear gradient")
	};
	assert_eq!(linear.stops[1].color, Color::Rgb(Rgb8::new(0, 0, 255)));
	assert_eq!(
		linear
			.transform
			.transform_point2(Vec2::new(linear.x2, linear.y2)),
		Vec2::new(7.0, 3.0)
	);
	let Paint::RadialGradient(radial) = &path(&tree, "r").fill.as_ref().unwrap().paint else {
		panic!("missing radial gradient")
	};
	assert_eq!((radial.cx, radial.cy, radial.r), (9.0, 4.0, 5.0));
	assert_eq!(radial.transform, Affine2::IDENTITY);
	assert_eq!(radial.stops[0].color, Color::Rgb(Rgb8::new(255, 255, 0)));
}

#[test]
fn paint_url_uses_fallback_alpha_only_when_the_server_is_missing() {
	let tree = parse(
		r#"<svg width="8" height="4">
		<defs><linearGradient id="g">
			<stop offset="0" stop-color="blue"/><stop offset="1" stop-color="lime"/>
		</linearGradient></defs>
		<rect id="gradient" width="4" height="4" fill="url(#g) rgba(255,0,0,0.2)"/>
		<rect id="fallback" x="4" width="4" height="4" fill="url(#missing) rgba(255,0,0,0.5)"/>
	</svg>"#,
	);
	let gradient = path(&tree, "gradient").fill.as_ref().unwrap();
	assert!(matches!(gradient.paint, Paint::LinearGradient(_)));
	assert_eq!(gradient.opacity, 1.0);
	let fallback = path(&tree, "fallback");
	assert_eq!(fill_color(fallback), Color::Rgb(Rgb8::new(255, 0, 0)));
	let fallback = fallback.fill.as_ref().unwrap();
	assert_eq!(fallback.opacity, 0.5);
}

#[test]
fn use_supplies_nested_context_paint_with_its_intrinsic_alpha() {
	let tree = parse(
		r##"<svg>
			<defs>
				<rect id="target" width="20" height="20" fill="context-stroke" stroke="context-fill"/>
				<use id="inner" href="#target" fill="context-fill" stroke="context-stroke"/>
			</defs>
			<use id="outer" href="#inner" fill="rgba(255,0,0,0.5)" stroke="blue"/>
		</svg>"##,
	);
	let target = shape(group(&tree, "outer"), "target");
	assert_eq!(fill_color(target), Color::Rgb(Rgb8::new(0, 0, 255)));
	let stroke = target.stroke.as_ref().unwrap();
	assert!(
		matches!(&stroke.paint, Paint::Color(Color::Rgb(color)) if *color == Rgb8::new(255, 0, 0))
	);
	assert_eq!(stroke.opacity, 0.5);
}

#[test]
fn use_context_gradient_is_continuous_across_transformed_child_outlines() {
	let tree = parse(
		r##"<svg width="60" height="40">
			<linearGradient id="gradient"><stop stop-color="red"/><stop offset="1" stop-color="blue"/></linearGradient>
			<use id="painted" x="10" href="#visible" fill="url(#gradient)"/>
			<defs><g id="visible">
				<rect id="one" width="10" height="10" fill="context-fill"/>
				<rect id="two" width="10" height="10" transform="translate(20)" fill="context-fill"/>
			</g></defs>
		</svg>"##,
	);
	let instance = group(&tree, "painted");
	let one = shape(instance, "one");
	let two = effect_group(instance, "two");
	let [Node::Path(two)] = two.children.as_slice() else {
		panic!("expected one path in the transformed rectangle");
	};
	assert_eq!(two.abs_transform.translation, Vec2::new(30.0, 0.0));
	for part in [one, two.as_ref()] {
		let Paint::LinearGradient(brush) = &part.fill.as_ref().unwrap().paint else {
			panic!("expected the instance gradient");
		};
		let to_root = part.abs_transform * brush.transform;
		assert_eq!(to_root.transform_point2(Vec2::ZERO), Vec2::new(10.0, 0.0));
		assert_eq!(to_root.transform_point2(Vec2::X), Vec2::new(40.0, 0.0));
	}
}

#[test]
fn use_context_pattern_is_shared_across_child_shapes_and_text() {
	let options = Options { typesetter: Some(Arc::new(TestTypesetter)), ..Options::default() };
	let tree = Tree::from_str(
		r##"<svg width="100" height="50">
			<pattern id="tile" patternUnits="userSpaceOnUse" width="10" height="10">
				<rect width="5" height="5"/>
			</pattern>
			<defs><g id="target">
				<rect id="block" width="10" height="10" fill="context-fill"/>
				<g transform="translate(5)"><text id="word" x="30" y="20" fill="context-fill">A</text></g>
			</g></defs>
			<use id="painted" x="10" href="#target" fill="url(#tile)"/>
		</svg>"##,
		&options,
	)
	.unwrap();
	let instance = group(&tree, "painted");
	let block = shape(instance, "block");
	let Node::Text(word) = instance.node_by_id("word").unwrap() else {
		panic!("expected instanced text");
	};
	let [Node::Path(glyph)] = word.flattened.children.as_slice() else {
		panic!("expected a painted outline");
	};
	for part in [block, glyph] {
		let tile = pattern(part.fill.as_ref().map(|fill| &fill.paint));
		let to_root = part.abs_transform * tile.transform;
		assert_eq!(to_root.transform_point2(Vec2::ZERO), Vec2::new(10.0, 0.0));
	}
}

#[test]
fn context_pattern_resolves_both_boxes_in_use_group_coordinates() {
	let tree = parse(
		r##"<svg width="100" height="100">
			<pattern id="tile" patternUnits="objectBoundingBox" patternContentUnits="objectBoundingBox"
				width=".2" height=".1">
				<rect width=".1" height=".05"/>
			</pattern>
			<defs><g id="target" transform="rotate(-45)">
				<rect id="one" width="10" height="10" fill="context-fill" stroke="context-stroke"/>
				<rect id="two" x="20" y="20" width="10" height="10" fill="context-fill"/>
			</g></defs>
			<use id="instance" href="#target" x="10" fill="url(#tile)" stroke="url(#tile)"/>
		</svg>"##,
	);
	let instance = group(&tree, "instance");
	let one = shape(instance, "one");
	let two = shape(instance, "two");
	// The referenced group's local box is 30×30; its rotation yields
	// a 30√2-by-30√2 box in the use, not the tight 30√2-by-10√2 outline.
	let diagonal = std::f32::consts::SQRT_2;
	for (part, brush) in [
		(one, &one.fill.as_ref().unwrap().paint),
		(one, &one.stroke.as_ref().unwrap().paint),
		(two, &two.fill.as_ref().unwrap().paint),
	] {
		let tile = pattern(Some(brush));
		assert!((tile.rect.w - 6.0 * diagonal).abs() < 0.001);
		assert!((tile.rect.h - 3.0 * diagonal).abs() < 0.001);
		let cell = tile.root.transform.transform_vector2(Vec2::new(0.1, 0.05));
		assert!(cell.abs_diff_eq(Vec2::new(3.0, 1.5) * diagonal, 0.001));
		let to_document = part.abs_transform * tile.transform;
		assert!(
			to_document
				.translation
				.abs_diff_eq(Vec2::new(10.0, 0.0), 0.001)
		);
	}
}

#[test]
fn marker_instances_on_basic_shapes_use_the_equivalent_path_and_context_paint() {
	let tree = parse(
		r#"<svg width="50" height="50">
			<marker id="m" markerUnits="userSpaceOnUse" overflow="visible">
				<rect id="tip" width="4" height="4" fill="context-stroke"/>
			</marker>
			<rect id="round" x="10" y="10" width="20" height="20" rx="4"
				stroke="rgba(255,0,0,0.5)" marker-start="url(#m)"/>
			<circle id="circle" cx="30" cy="30" r="10" stroke="blue" marker-start="url(#m)"/>
		</svg>"#,
	);
	for (id, translate, color, alpha) in [
		("round", Vec2::new(14.0, 10.0), Rgb8::new(255, 0, 0), 0.5),
		("circle", Vec2::new(40.0, 30.0), Rgb8::new(0, 0, 255), 1.0),
	] {
		let tip = shape(group(&tree, id), "tip");
		assert_eq!(tip.abs_transform.translation, translate);
		assert_eq!(fill_color(tip), Color::Rgb(color));
		assert_eq!(tip.fill.as_ref().unwrap().opacity, alpha);
	}
}

#[test]
fn a_recursive_pattern_drops_the_markers_fill_but_not_its_stroke() {
	let tree = parse(
		r#"<svg width="50" height="50">
			<marker id="marker" markerUnits="userSpaceOnUse">
				<rect id="head" width="3" height="3" fill="url(#tile)" stroke="blue"/>
			</marker>
			<pattern id="tile" patternUnits="userSpaceOnUse" width="8" height="8">
				<path d="M2 2 H6" marker-start="url(#marker)"/>
			</pattern>
			<rect id="painted" width="50" height="50" fill="url(#tile)"/>
		</svg>"#,
	);
	let tile = pattern(path(&tree, "painted").fill.as_ref().map(|fill| &fill.paint));
	let head = shape(&tile.root, "head");
	assert!(head.fill.is_none() && head.stroke.is_some());
}

#[test]
fn a_pattern_leading_back_to_the_marker_it_fills_is_dropped() {
	let tree = parse(
		r#"<svg width="50" height="50">
			<marker id="marker" markerUnits="userSpaceOnUse">
				<rect id="head" width="3" height="3" fill="url(#tile)" stroke="blue"/>
			</marker>
			<pattern id="tile" patternUnits="userSpaceOnUse" width="8" height="8">
				<path d="M2 2 H6" stroke="green" marker-start="url(#marker)"/>
			</pattern>
			<path d="M10 10 H40" stroke="black" marker-start="url(#marker)"/>
		</svg>"#,
	);
	let head = path(&tree, "head");
	assert!(head.fill.is_none() && head.stroke.is_some());
}

#[test]
fn clip_content_uses_only_direct_shapes_text_or_uses_of_those() {
	let tree = parse(
		r##"<svg width="100" height="100">
			<defs>
				<g id="invalid-target"><rect id="not-through-use" width="100" height="100"/></g>
				<rect id="valid-target" width="20" height="20"/>
				<clipPath id="clip" display="none">
					<g><rect id="not-in-group" width="100" height="100"/></g>
					<switch><rect id="not-in-switch" width="100" height="100"/></switch>
					<use href="#invalid-target"/><use href="#valid-target"/>
				</clipPath>
			</defs>
			<rect id="painted" width="100" height="100" clip-path="url(#clip)"/>
		</svg>"##,
	);
	let clip = group(&tree, "painted").clip_path.as_ref().unwrap();
	for id in ["not-through-use", "not-in-group", "not-in-switch"] {
		assert!(clip.root.node_by_id(id).is_none());
	}
	assert_eq!(shape(&clip.root, "valid-target").bounding_box, Rect::new(0.0, 0.0, 20.0, 20.0));
}

#[test]
fn transformed_clip_children_and_their_intersections_survive_serialization() {
	let source = r##"<svg width="50" height="50">
		<defs>
			<clipPath id="inner"><rect width="6" height="6"/></clipPath>
			<clipPath id="outer"><rect x="10" y="6" width="6" height="6"/></clipPath>
			<rect id="stamp" width="12" height="12" transform="translate(8 6)" clip-path="url(#inner)"/>
			<clipPath id="clip" transform="translate(2 3)">
				<use href="#stamp" transform="translate(10 10)" clip-path="url(#outer)"/>
			</clipPath>
		</defs>
		<rect id="painted" width="50" height="50" clip-path="url(#clip)"/>
	</svg>"##;
	let exported = parse(source).to_svg_string(&WriteOptions::default());
	let options = Options::default();
	for source in [source, &exported] {
		let doc = Document::parse(source).unwrap();
		let host = XmlHost::new(&doc, &options).unwrap();
		let size = Size::splat(50.0);
		let svg =
			Evaluator::new(&host, doc.root_element().id(), geometry::css_units(size, 12.0)).unwrap();
		let root = RootViewport::new(Rect::from_origin_size(Vec2::ZERO, size));
		for (point, inside) in [
			(Vec2::new(23.0, 20.0), true),
			(Vec2::new(21.0, 20.0), false),
			(Vec2::new(27.0, 20.0), false),
			(Vec2::new(23.0, 26.0), false),
		] {
			let hit = svg
				.evaluate(&mut HitTestSink::new(point), root, None)
				.unwrap();
			assert_eq!(hit.node().is_some(), inside, "{point:?}");
		}
	}
}

#[test]
fn object_bbox_clip_transform_is_in_target_space_with_a_bbox_origin() {
	let tree = parse(
		r#"<svg width="200" height="200">
			<clipPath id="clip" clipPathUnits="objectBoundingBox"
				transform="translate(10 5) scale(2)" transform-origin="center">
				<rect width=".5" height=".5"/>
			</clipPath>
			<rect id="painted" x="20" y="40" width="100" height="80" clip-path="url(#clip)"/>
		</svg>"#,
	);
	let clip = group(&tree, "painted").clip_path.as_ref().unwrap();
	assert_eq!(clip.transform.transform_point2(Vec2::ZERO), Vec2::new(-20.0, 5.0));
	assert_eq!(clip.transform.transform_point2(Vec2::ONE), Vec2::new(180.0, 165.0));
}

#[test]
fn paint_server_transform_origins_use_the_server_coordinate_space() {
	let tree = parse(
		r#"<svg width="100" height="100">
			<linearGradient id="gradient" gradientTransform="scale(2)" transform-origin="center">
				<stop stop-color="red"/><stop offset="1" stop-color="blue"/>
			</linearGradient>
			<pattern id="tile" width="1" height="1" patternTransform="scale(2)" transform-origin="center">
				<rect width="5" height="5"/>
			</pattern>
			<rect id="painted" x="20" y="30" width="40" height="60" fill="url(#gradient)" stroke="url(#tile)"/>
		</svg>"#,
	);
	let painted = path(&tree, "painted");
	let Paint::LinearGradient(gradient) = &painted.fill.as_ref().unwrap().paint else {
		panic!("expected gradient");
	};
	assert_eq!(gradient.transform.transform_point2(Vec2::splat(0.5)), Vec2::new(40.0, 60.0));
	let tile = pattern(painted.stroke.as_ref().map(|stroke| &stroke.paint));
	assert!(tile.transform.transform_point2(tile.rect.origin()).length() < 0.001);
}

#[test]
fn user_space_server_origins_use_the_current_viewport() {
	let tree = parse(
		r#"<svg width="100" height="80">
			<linearGradient id="gradient" gradientUnits="userSpaceOnUse"
				gradientTransform="scale(2)" transform-origin="center">
				<stop stop-color="red"/><stop offset="1" stop-color="blue"/>
			</linearGradient>
			<pattern id="tile" patternUnits="userSpaceOnUse" width="20" height="20"
				patternTransform="scale(2)" transform-origin="center">
				<rect width="5" height="5"/>
			</pattern>
			<rect id="painted" width="40" height="60" fill="url(#gradient)" stroke="url(#tile)"/>
		</svg>"#,
	);
	let painted = path(&tree, "painted");
	let Paint::LinearGradient(gradient) = &painted.fill.as_ref().unwrap().paint else {
		panic!("expected gradient");
	};
	let tile = pattern(painted.stroke.as_ref().map(|stroke| &stroke.paint));
	for transform in [gradient.transform, tile.transform] {
		assert_eq!(transform.transform_point2(Vec2::ZERO), Vec2::new(-50.0, -40.0));
		assert_eq!(transform.transform_point2(Vec2::new(50.0, 40.0)), Vec2::new(50.0, 40.0));
	}
}

#[test]
fn invalid_gradient_coordinates_use_initial_values_not_template_coordinates() {
	let tree = parse(
		r##"<svg width="80" height="80">
			<linearGradient id="base" x2="0" y2="100%">
				<stop stop-color="red"/><stop offset="1" stop-color="blue"/>
			</linearGradient>
			<linearGradient id="derived" href="#base" x2="invalid" y2="invalid"/>
			<rect id="painted" width="30" height="40" fill="url(#derived)"/>
		</svg>"##,
	);
	let Paint::LinearGradient(gradient) = &path(&tree, "painted").fill.as_ref().unwrap().paint
	else {
		panic!("expected gradient");
	};
	assert_eq!((gradient.x2, gradient.y2), (1.0, 0.0));
	assert_eq!(gradient.base.stops.len(), 2);
}

#[test]
fn use_falls_back_to_symbol_dimensions_per_axis() {
	let tree = parse(
		r##"<svg viewBox="0 0 200 200">
		<symbol id="tile" width="100" height="100" x="30" y="40"
			viewBox="0 0 50 50" preserveAspectRatio="none">
			<rect id="square" width="50" height="50"/>
		</symbol>
		<use id="own-size" href="#tile"/>
		<use id="override-width" href="#tile" x="110" width="50"/>
	</svg>"##,
	);
	for (id, x, width) in [("own-size", 0.0, 100.0), ("override-width", 110.0, 50.0)] {
		let used = group(&tree, id);
		let [Node::Group(symbol)] = used.children.as_slice() else {
			panic!("expected a symbol viewport")
		};
		assert_eq!(symbol.id, "tile");
		let expected = Rect::new(x, 0.0, width, 100.0);
		let square = shape(symbol, "square");
		assert_eq!(square.bounding_box.transform(&square.abs_transform), expected);
		let clip = symbol.clip_path.as_ref().unwrap();
		assert_eq!(clip.root.bounding_box.transform(&symbol.abs_transform), expected);
	}
}

#[test]
fn nested_svg_slice_uses_the_instance_rectangle_not_the_view_box_as_its_clip() {
	let tree = parse(
		r##"<svg width="200" height="200">
		<defs><svg id="inner" x="3" y="5" width="100" height="150" viewBox="10 20 40 20"
			preserveAspectRatio="xMaxYMin slice"><rect id="contents" x="10" y="20" width="100%" height="100%"/></svg></defs>
		<use id="test" href="#inner" x="7" y="11" width="20" height="40"/>
	</svg>"##,
	);
	let inner = effect_group(group(&tree, "test"), "inner");
	let contents = shape(inner, "contents");
	assert_eq!(
		contents.bounding_box.transform(&contents.abs_transform),
		Rect::new(-50.0, 16.0, 80.0, 40.0)
	);
	let clip = inner.clip_path.as_ref().unwrap();
	assert_eq!(
		clip.root.bounding_box.transform(&inner.abs_transform),
		Rect::new(10.0, 16.0, 20.0, 40.0)
	);
}

#[test]
fn use_and_nested_svg_establish_viewports_and_stop_reference_cycles() {
	let tree = parse(
		r##"<svg width="100" height="30">
		<defs>
			<symbol id="symbol" viewBox="0 0 10 10"><rect id="tile" x="50%" width="50%" height="50%"/></symbol>
			<g id="cycle"><use href="#cycle"/></g>
			<rect id="duplicate" width="3" height="2"/><rect id="duplicate" width="9" height="2"/>
			<svg id="instance"><rect width="100%" height="100%"/></svg>
		</defs>
		<use id="symbol-use" href="#symbol" x="10" width="20" height="20" fill="red"/>
		<use id="cycle-use" href="#cycle"/><use id="first" href="#duplicate"/>
		<use id="sized" href="#instance" width="7" height="4"/>
		<svg id="nested" x="50" width="20" height="10" viewBox="0 0 10 5">
			<rect id="nested-rect" x="25%" width="15" height="5"/>
		</svg>
		<svg id="unclipped" style="overflow:visible" width="4" height="4"><rect width="6" height="6"/></svg>
		<switch><rect id="not-supported" requiredExtensions="unknown" width="3" height="3"/>
			<rect id="not-spoken" systemLanguage="fr" width="3" height="3"/>
			<rect id="spoken" systemLanguage="en" width="3" height="3"/>
			<rect id="not-first" width="3" height="3"/></switch>
	</svg>"##,
	);
	assert_eq!(
		tree.node_by_id("tile").unwrap().abs_bounding_box(),
		Rect::new(20.0, 0.0, 10.0, 10.0)
	);
	assert_eq!(fill_color(path(&tree, "tile")), Color::Rgb(Rgb8::new(255, 0, 0)));
	assert!(tree.node_by_id("cycle-use").is_none());
	assert_eq!(group(&tree, "first").bounding_box.w, 3.0);
	assert_eq!(group(&tree, "sized").bounding_box.size(), Size::new(7.0, 4.0));
	assert_eq!(tree.node_by_id("nested-rect").unwrap().abs_bounding_box().x, 55.0);
	assert!(group(&tree, "nested").clip_path.is_some());
	assert!(group(&tree, "unclipped").clip_path.is_none());
	assert!(tree.node_by_id("spoken").is_some());
	assert!(tree.node_by_id("not-supported").is_none());
	assert!(tree.node_by_id("not-spoken").is_none());
	assert!(tree.node_by_id("not-first").is_none());
}

#[test]
fn paint_server_content_and_marker_context_reach_the_scene() {
	let tree = parse(
		r#"<svg width="40" height="30">
		<defs>
			<clipPath id="clip"><circle cx="7" cy="7" r="6"/></clipPath>
			<mask id="luminance"><rect width="14" height="14" fill="white"/></mask>
			<mask id="alpha" mask-type="alpha"><rect x="18" width="14" height="14" fill="black"/></mask>
			<pattern id="tiles" patternUnits="userSpaceOnUse" width="4" height="4"><rect width="2" height="4" fill="lime"/></pattern>
			<marker id="marker" markerUnits="userSpaceOnUse" orient="auto" markerWidth="5" markerHeight="5">
				<rect id="mark" width="4" height="2" fill="context-fill"/>
			</marker>
		</defs>
		<rect id="clipped" width="14" height="14" fill="url(#tiles)" clip-path="url(#clip)" mask="url(#luminance)"/>
		<rect id="alpha-shape" x="18" width="14" height="14" mask="url(#alpha)"/>
		<path id="marked" d="M24 18 V22" fill="red" marker-end="url(#marker)"/>
	</svg>"#,
	);
	let clipped = group(&tree, "clipped");
	let clip = clipped.clip_path.as_ref().unwrap();
	assert_eq!(clip.root.bounding_box, Rect::new(1.0, 1.0, 12.0, 12.0));
	let mask = clipped.mask.as_ref().unwrap();
	assert_eq!(mask.kind, MaskType::Luminance);
	let Node::Path(mask_path) = &mask.root.children[0] else {
		panic!("expected luminance mask geometry");
	};
	assert_eq!(fill_color(mask_path), Color::Rgb(Rgb8::WHITE));
	let Node::Path(interior) = &clipped.children[0] else {
		panic!("missing painted geometry")
	};
	let Paint::Pattern(tile) = &interior.fill.as_ref().unwrap().paint else {
		panic!("expected a tiled fill");
	};
	assert_eq!(tile.rect, Rect::new(0.0, 0.0, 4.0, 4.0));
	let Node::Path(tile_path) = &tile.root.children[0] else {
		panic!("expected tile geometry");
	};
	assert_eq!(fill_color(tile_path), Color::Rgb(Rgb8::new(0, 255, 0)));
	let alpha = group(&tree, "alpha-shape").mask.as_ref().unwrap();
	assert_eq!(alpha.kind, MaskType::Alpha);
	let Node::Path(alpha_path) = &alpha.root.children[0] else {
		panic!("expected alpha mask geometry");
	};
	assert_eq!(fill_color(alpha_path), Color::Rgb(Rgb8::BLACK));
	assert_eq!(alpha_path.fill.as_ref().unwrap().opacity, 1.0);
	assert_eq!(fill_color(path(&tree, "mark")), Color::Rgb(Rgb8::new(255, 0, 0)));
	assert!((tree.node_by_id("mark").unwrap().abs_bounding_box().h - 4.0).abs() < 0.001);
}

#[test]
fn filter_subregions_use_object_units_and_prior_named_regions() {
	let tree = parse(
		r#"<svg width="80" height="60">
		<filter id="f" filterUnits="userSpaceOnUse" primitiveUnits="objectBoundingBox" x="0" y="0" width="30" height="30">
			<feFlood x=".25" y=".5" width="1" height="1" result="first"/>
			<feOffset in="first" x=".5"/>
		</filter>
		<rect id="target" x="10" y="16" width="20" height="12" filter="url(#f)"/>
	</svg>"#,
	);
	let filter = &group(&tree, "target").filters[0];
	assert_eq!(filter.rect, Rect::new(0.0, 0.0, 30.0, 30.0));
	assert_eq!(filter.primitives[0].rect, Rect::new(15.0, 22.0, 15.0, 8.0));
	assert_eq!(filter.primitives[1].rect, Rect::new(20.0, 22.0, 10.0, 8.0));
}

#[test]
fn xml_and_css_filters_keep_primitive_order_and_geometry() {
	let tree = parse(
		r#"<svg>
		<defs><filter id="f" x="-25%" y="-25%" width="150%" height="150%">
			<feGaussianBlur stdDeviation="1"/>
			<feTurbulence baseFrequency="0.05" result="noise"/>
			<feColorMatrix in="noise" type="saturate" values="0"/>
			<feDropShadow dx="1" dy="2" stdDeviation="1"/>
		</filter></defs>
		<rect id="xml" x="10" y="10" width="20" height="20" filter="url(#f)"/>
		<circle id="css" cx="50" cy="50" r="5" style="filter:blur(2px)"/>
		<rect id="chain" x="10" y="10" width="20" height="20" style="filter:url(#f) blur(2px)"/>
	</svg>"#,
	);
	let xml = &group(&tree, "xml").filters[0];
	assert_eq!(xml.rect, Rect::new(5.0, 5.0, 30.0, 30.0));
	assert!(matches!(xml.primitives[0].kind, FilterKind::GaussianBlur { .. }));
	assert!(matches!(xml.primitives[1].kind, FilterKind::Turbulence { .. }));
	assert!(matches!(xml.primitives[2].kind, FilterKind::ColorMatrix { .. }));
	assert!(matches!(xml.primitives[3].kind, FilterKind::DropShadow { .. }));
	assert!(matches!(
		group(&tree, "css").filters[0].primitives[0].kind,
		FilterKind::GaussianBlur { .. }
	));
	assert!(group(&tree, "chain").filters[1].rect.w > xml.rect.w);
}

#[test]
fn text_positions_and_text_path_serialize_to_visible_outlines() {
	let options = Options { typesetter: Some(Arc::new(TestTypesetter)), ..Options::default() };
	let source = r##"<svg width="100" height="60">
		<defs><path id="baseline" d="M5 0 H90" transform="translate(0 46)"/>
			<linearGradient id="ink"><stop stop-color="red"/><stop offset="1" stop-color="blue"/></linearGradient>
		</defs>
		<text id="line" x="4" y="16" fill="url(#ink)"> A
			<tspan x="30" dy="5" rotate="0"> B </tspan>
			<textPath href="#baseline" startOffset="30%"><tspan y="500">C</tspan></textPath>
		</text>
	</svg>"##;
	let tree = Tree::from_str(source, &options).unwrap();
	let text = tree.node_by_id("line").unwrap();
	assert!(matches!(text, Node::Text(_)));
	assert!(text.bounding_box().w > 25.0 && text.bounding_box().h > 30.0);
	fn starts(node: &Node, out: &mut Vec<Vec2>) {
		match node {
			Node::Path(path) => out.extend(path.data.segs().iter().filter_map(|segment| {
				let Seg::Move(point) = *segment else {
					return None;
				};
				Some(path.abs_transform.transform_point2(point))
			})),
			Node::Group(group) => group.children.iter().for_each(|node| starts(node, out)),
			Node::Text(text) => text
				.flattened
				.children
				.iter()
				.for_each(|node| starts(node, out)),
			Node::Image(_) => panic!("expected paths rather than an image"),
		}
	}
	let mut first = Vec::new();
	starts(text, &mut first);
	assert_eq!(first.len(), 3);
	for (point, rows) in first.iter().zip([7.0..17.0, 15.0..22.0, 36.0..47.0]) {
		assert!(rows.contains(&point.y), "{point:?}");
	}
	let serialized = tree.to_svg_string(&WriteOptions::default());
	let roundtrip = parse(&serialized);
	let mut second = Vec::new();
	starts(roundtrip.node_by_id("line").unwrap(), &mut second);
	assert_eq!(second.len(), first.len());
	for (first, second) in first.into_iter().zip(second) {
		assert!((first - second).length() < 1e-4);
	}
}

#[test]
fn without_a_typesetter_only_text_is_omitted() {
	let tree = parse(
		r#"<svg width="8" height="8">
		<text id="line" y="6">Text</text><rect id="square" width="3" height="3"/>
	</svg>"#,
	);
	assert!(tree.node_by_id("line").is_none());
	assert_eq!(path(&tree, "square").bounding_box, Rect::new(0.0, 0.0, 3.0, 3.0));
}

#[test]
fn external_images_fit_and_slice_in_their_viewport() {
	let mut options = Options::default();
	options.image_href_resolver.resolve_string = Box::new(|href, _| {
		(href == "tile.png").then(|| {
			ImageKind::Raster(Arc::new(RasterImage::from_pixels(Pixels {
				width:  2,
				height: 1,
				data:   vec![PremulRgba8([255, 0, 0, 255]); 2],
			})))
		})
	});
	let tree = Tree::from_str(
		r#"<svg width="20" height="10">
		<image id="meet" href="tile.png" width="6" height="6" y="2"/>
		<image id="slice" href="tile.png" width="6" height="6" x="10" y="2" preserveAspectRatio="xMidYMid slice"/>
	</svg>"#,
		&options,
	)
	.unwrap();
	let meet = tree.node_by_id("meet").unwrap();
	assert_eq!(meet.abs_bounding_box(), Rect::new(0.0, 3.5, 6.0, 3.0));
	let slice = group(&tree, "slice");
	assert_eq!(slice.children[0].abs_bounding_box(), Rect::new(7.0, 2.0, 12.0, 6.0));
	assert_eq!(slice.clip_path.as_ref().unwrap().root.bounding_box, Rect::new(10.0, 2.0, 6.0, 6.0));
	assert_eq!(slice.abs_layer_bounding_box, Some(Rect::new(10.0, 2.0, 6.0, 6.0)));
}

#[test]
fn conversion_rejects_excessive_scene_depth() {
	let mut source = String::from("<svg>");
	for _ in 0..MAX_DEPTH {
		source.push_str("<g>");
	}
	for _ in 0..MAX_DEPTH {
		source.push_str("</g>");
	}
	source.push_str("</svg>");
	assert!(matches!(
		Tree::from_str(&source, &Options::default()),
		Err(Error::ElementsLimitReached)
	));
}

#[test]
fn internal_dtd_entities_supply_paint() {
	let source = r##"<!DOCTYPE svg [<!ENTITY accent "#ff0000">]>
		<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4">
			<rect id="accent" width="4" height="4" fill="&accent;"/>
		</svg>"##;
	let options = Options::default();
	for tree in [Tree::from_str(source, &options), Tree::from_data(source.as_bytes(), &options)] {
		let tree = tree.unwrap();
		assert_eq!(fill_color(path(&tree, "accent")), Color::Rgb(Rgb8::new(255, 0, 0)));
	}
}

#[test]
fn recursive_dtd_entities_hit_the_xml_expansion_limit() {
	let source = r#"<!DOCTYPE svg [<!ENTITY loop "&loop;&loop;">]>
		<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4">
			<rect width="4" height="4" fill="&loop;"/>
		</svg>"#;
	let options = Options::default();
	for result in [Tree::from_str(source, &options), Tree::from_data(source.as_bytes(), &options)] {
		assert!(matches!(
			result,
			Err(Error::Xml(stencil_xml::Error::EntityExpansionLimitExceeded(_)))
		));
	}
}

#[test]
fn embedded_rasters_use_the_host_codec_to_probe_and_decode_once() {
	let small = STANDARD.encode(BMP);
	let large = STANDARD.encode(OVERSIZED_BMP);
	let source = format!(
		r#"<svg width="2" height="1">
		<image id="small" width="1" height="1" href="data:image/bmp;base64,{small}"/>
		<image id="large" x="1" width="1" height="1" href="data:image/bmp;base64,{large}"/>
	</svg>"#
	);
	assert!(parse(&source).root.children.is_empty());
	let codec = Arc::new(TestCodec::default());
	let options = Options { codec: Some(codec.clone()), ..Options::default() };
	let tree = Tree::from_str(&source, &options).unwrap();
	assert!(tree.node_by_id("large").is_none());
	let image = raster_image(&tree, "small");
	assert_eq!(image.bytes(), BMP);
	assert_eq!(image.size(), [2, 1]);
	assert_eq!(codec.decodes.load(Ordering::Relaxed), 0);
	let clone = tree.clone();
	let pixels = image.pixels().unwrap();
	assert_eq!(pixels.data, [PremulRgba8([128, 0, 0, 128]); 2]);
	assert!(std::ptr::eq(pixels, raster_image(&clone, "small").pixels().unwrap()));
	assert_eq!(codec.decodes.load(Ordering::Relaxed), 1);
}

#[test]
fn corrupt_raster_pixels_do_not_drop_the_image_during_parse() {
	let data = STANDARD.encode(CORRUPT_PNG);
	let source = format!(
		r#"<svg width="2" height="1">
		<image id="corrupt" width="1" height="1" href="data:image/png;base64,{data}"/>
		<rect id="valid" x="1" width="1" height="1"/>
	</svg>"#
	);
	let codec = Arc::new(TestCodec::default());
	let options = Options { codec: Some(codec.clone()), ..Options::default() };
	let tree = Tree::from_str(&source, &options).unwrap();
	let raster = raster_image(&tree, "corrupt");
	assert_eq!(raster.size(), [1, 1]);
	assert_eq!(codec.decodes.load(Ordering::Relaxed), 0);
	assert!(raster.pixels().is_none());
	assert!(raster.pixels().is_none());
	assert_eq!(codec.decodes.load(Ordering::Relaxed), 1);
	assert_eq!(path(&tree, "valid").bounding_box, Rect::new(1.0, 0.0, 1.0, 1.0));
}

#[test]
fn writer_preserves_the_original_raster_format_and_bytes() {
	let data = STANDARD.encode(BMP);
	let options = Options { codec: Some(Arc::new(TestCodec::default())), ..Options::default() };
	let tree = Tree::from_str(
		&format!(
			r#"<svg width="1" height="1">
		<image width="1" height="1" href="data:image/png;base64,{data}"/>
	</svg>"#
		),
		&options,
	)
	.unwrap();
	let source = tree.to_svg_string(&WriteOptions::default());
	assert!(source.contains(&format!(r#"xlink:href="data:image/bmp;base64,{data}""#)));
}

#[test]
fn data_image_without_a_recognized_mime_uses_its_contents() {
	let png = STANDARD.encode(CORRUPT_PNG);
	let svg =
		b"\xef\xbb\xbf<?xml version='1.0'?><svg viewBox='0 0 7 3'><rect width='7' height='3'/></svg>";
	let svgz = STANDARD.encode(gzip(svg));
	let svg = STANDARD.encode(svg);
	let source = format!(
		r#"<svg width="20" height="10">
		<image id="png" href="data:;base64,{png}"/>
		<image id="wrong" href="data:image/unknown;base64,{png}"/>
		<image id="svg" href="data:;base64,{svg}"/>
		<image id="svgz" href="data:;base64,{svgz}"/>
		<image id="explicit" href="data:image/png;base64,{svg}"/>
	</svg>"#
	);
	let options = Options { codec: Some(Arc::new(TestCodec::default())), ..Options::default() };
	let tree = Tree::from_str(&source, &options).unwrap();
	for id in ["png", "wrong"] {
		let raster = raster_image(&tree, id);
		assert_eq!(raster.size(), [1, 1]);
		assert_eq!(raster.bytes(), CORRUPT_PNG);
	}
	for id in ["svg", "svgz"] {
		let ImageKind::Svg(embedded) = &image(&tree, id).kind else {
			panic!("expected embedded SVG {id}");
		};
		assert_eq!(embedded.size(), Size::new(7.0, 3.0));
	}
	assert!(tree.node_by_id("explicit").is_none());
}

#[test]
fn embedded_svg_depth_limit_is_per_branch() {
	fn embedded<'a>(tree: &'a Tree, id: &str) -> &'a Tree {
		let ImageKind::Svg(tree) = &image(tree, id).kind else {
			panic!("{id} should resolve as an SVG");
		};
		tree
	}

	let leaf = "<svg width='7' height='3'/>";
	let mut chain = leaf.to_owned();
	for _ in 0..crate::MAX_EMBEDDED_SVG_DEPTH {
		chain = format!(
			r#"<svg width="7" height="3"><image id="next" href="data:image/svg+xml;base64,{}"/></svg>"#,
			STANDARD.encode(chain)
		);
	}
	let tree = parse(&format!(
		r#"<svg width="14" height="3">
			<image id="chain" href="data:image/svg+xml;base64,{}"/>
			<image id="sibling" x="7" href="data:image/svg+xml;base64,{}"/>
		</svg>"#,
		STANDARD.encode(chain),
		STANDARD.encode(leaf),
	));
	let mut deepest = embedded(&tree, "chain");
	for _ in 1..crate::MAX_EMBEDDED_SVG_DEPTH {
		deepest = embedded(deepest, "next");
	}
	assert!(deepest.node_by_id("next").is_none());
	assert_eq!(embedded(&tree, "sibling").size(), Size::new(7.0, 3.0));
}

#[test]
fn custom_resolvers_can_still_return_rasters_at_the_svg_depth_limit() {
	const SOURCE: &str = r#"<svg width="4" height="4">
		<image id="next" href="next.svg"/>
		<image id="tile" href="DaTa:;charset=utf-8,x%2By%"/>
	</svg>"#;

	let rejected = AtomicUsize::new(0);
	let mut options = Options::default();
	options.image_href_resolver.resolve_string = Box::new(|href, options| {
		assert_eq!(href, "next.svg");
		match Tree::from_xml(&Document::parse(SOURCE).unwrap(), options) {
			Ok(tree) => Some(ImageKind::Svg(Box::new(tree))),
			Err(Error::EmbeddedImageDepthLimit) => {
				rejected.fetch_add(1, Ordering::Relaxed);
				None
			},
			Err(error) => panic!("unexpected embedded SVG error: {error}"),
		}
	});
	let tile = Arc::new(RasterImage::from_pixels(Pixels {
		width:  1,
		height: 1,
		data:   vec![PremulRgba8([0, 0, 0, 255])],
	}));
	options.image_href_resolver.resolve_data = Box::new(move |mime, bytes, _| {
		assert_eq!(mime, "text/plain;charset=utf-8");
		assert_eq!(bytes.as_ref(), b"x+y%");
		Some(ImageKind::Raster(Arc::clone(&tile)))
	});

	let tree = Tree::from_str(SOURCE, &options).unwrap();
	let mut current = &tree;
	for _ in 0..crate::MAX_EMBEDDED_SVG_DEPTH {
		let ImageKind::Svg(next) = &image(current, "next").kind else {
			panic!("custom resolver should return an SVG before the depth limit");
		};
		current = next;
	}
	assert!(current.node_by_id("next").is_none());
	assert_eq!(raster_image(current, "tile").size(), [1, 1]);
	assert_eq!(rejected.load(Ordering::Relaxed), 1);
}

#[test]
fn svgz_and_both_svg_image_data_url_encodings_load() {
	let source = r#"<svg width="20" height="10">
		<image id="percent" width="10" height="10" href="data:IMAGE/SVG+XML;charset=utf-8,%3Csvg%20viewBox%3D%270%200%201%201%27%3E%3Crect%20width%3D%271%27%20height%3D%271%27%2F%3E%3C%2Fsvg%3E"/>
		<image id="base64" x="10" width="10" height="10"
			href="DaTa:IMAGE/SVG+XML;charset=utf-8;BaSe64,PHN2ZyB2aWV3Qm94PScwIDAgMSAxJz48cmVjdCB3aWR0aD0nMScgaGVp
			Z2h0PScxJy8%2BPC9zdmc%2b"/>
	</svg>"#;
	let tree = Tree::from_data(&gzip(source.as_bytes()), &Options::default()).unwrap();
	assert_eq!(
		tree.node_by_id("percent").unwrap().abs_bounding_box(),
		Rect::new(0.0, 0.0, 10.0, 10.0)
	);
	assert_eq!(
		tree.node_by_id("base64").unwrap().abs_bounding_box(),
		Rect::new(10.0, 0.0, 10.0, 10.0)
	);
	for id in ["percent", "base64"] {
		let ImageKind::Svg(embedded) = &image(&tree, id).kind else {
			panic!("expected embedded SVG {id}");
		};
		let Node::Path(path) = &embedded.root.children[0] else {
			panic!("expected embedded path {id}");
		};
		assert_eq!(path.bounding_box, Rect::new(0.0, 0.0, 1.0, 1.0));
		assert_eq!(path.fill.as_ref().unwrap().opacity, 1.0);
	}

	let wrong_root = Document::parse(r#"<svg xmlns="urn:other"/>"#).unwrap();
	assert!(matches!(Tree::from_xml(&wrong_root, &Options::default()), Err(Error::NotAnSvg)));
	assert!(matches!(
		Tree::from_str(r#"<svg width="-1"/>"#, &Options::default()),
		Err(Error::InvalidSize)
	));
}

#[test]
fn a_root_without_dimensions_or_view_box_uses_its_geometric_far_edges() {
	let options = Options { default_size: Size::new(80.0, 120.0), ..Options::default() };
	for (attributes, expected) in [
		("", Size::new(199.0, 159.0)),
		("width='50%' height='24'", Size::new(40.0, 24.0)),
		("viewBox='0 0 30 20'", Size::new(30.0, 20.0)),
		("style='width: 36px; height: 24px'", Size::new(36.0, 24.0)),
	] {
		let svg = format!(
			"<svg {attributes}><g transform='translate(9 9)'>
				<rect x='10' y='10' width='225%' height='140' stroke='black' stroke-width='4'/>
			</g></svg>"
		);
		let tree = Tree::from_str(&svg, &options).unwrap();
		assert_eq!(tree.size(), expected, "{attributes}");
	}
	let tree = Tree::from_str("<svg/>", &options).unwrap();
	assert_eq!(tree.size(), options.default_size);
}

#[test]
fn probe_uses_root_sizing_without_reading_the_body() {
	for source in [
		r#"<svg width="24" height="16"/>"#,
		r#"<svg viewBox="-5 10 40 20"/>"#,
		r#"<svg width="50%" height="25%" viewBox="0 0 40 20"/>"#,
		r#"<svg width="50%" height="25%"/>"#,
		r#"<svg width="2em" style="font-size: 15px; height: 1em"/>"#,
		r#"<svg width="2em" height="1in"/>"#,
		r#"<!DOCTYPE svg [<!ENTITY size '30'>]><svg width="&size;"/>"#,
	] {
		let expected = parse(source).size();
		assert_eq!(probe(source.as_bytes()), Some(expected));
		let compressed = gzip(source.as_bytes());
		assert_eq!(
			probe(&compressed),
			Some(
				Tree::from_data(&compressed, &Options::default())
					.unwrap()
					.size()
			)
		);
	}
	let opening_tag = b"<svg width='10' height='20'>";
	let source = [opening_tag.as_slice(), b"\xff"].concat();
	assert_eq!(probe(&source), Some(Size::new(10.0, 20.0)));
	assert_eq!(probe(&gzip(&source)), Some(Size::new(10.0, 20.0)));
	let long_prologue = format!("<!--{}--><svg width='10' height='20'/>", "x".repeat(1024));
	assert_eq!(probe(&gzip(long_prologue.as_bytes())), Some(Size::new(10.0, 20.0)));
	for source in ["hello", "<not-svg/>", "<svg xmlns='urn:other'/>", "<svg", "<svg width='0'/>"] {
		assert_eq!(probe(source.as_bytes()), None, "{source}");
	}
}

#[test]
fn current_color_is_ambient_until_the_document_supplies_it() {
	let tree = parse(
		r#"<svg fill="currentColor" stroke="url(#missing) currentColor">
		<defs>
			<linearGradient id="g"><stop stop-color="currentColor"/><stop offset="1" stop-color="blue"/></linearGradient>
			<filter id="f"><feFlood flood-color="currentColor"/><feDropShadow flood-color="currentColor"/>
			<feDiffuseLighting lighting-color="currentColor"><feDistantLight/></feDiffuseLighting></filter>
		</defs>
		<rect id="ambient" width="10" height="10"/>
		<g color="rgba(17,34,51,.5)"><rect id="authored" width="10" height="10"/></g>
		<rect id="gradient" width="10" height="10" fill="url(#g)"/>
		<rect id="filters" width="10" height="10" filter="url(#f)"/>
		<rect id="shadow" width="10" height="10" style="filter:drop-shadow(1px 2px 3px currentColor)"/>
	</svg>"#,
	);
	for (id, expected, alpha) in
		[("ambient", Color::Current, 1.0), ("authored", Color::Rgb(Rgb8::new(17, 34, 51)), 0.5)]
	{
		let shape = path(&tree, id);
		assert_eq!(fill_color(shape), expected);
		assert_eq!(shape.fill.as_ref().unwrap().opacity, alpha);
		let stroke = shape.stroke.as_ref().unwrap();
		assert!(matches!(stroke.paint, Paint::Color(color) if color == expected));
		assert_eq!(stroke.opacity, alpha);
	}
	let Paint::LinearGradient(gradient) = &path(&tree, "gradient").fill.as_ref().unwrap().paint
	else {
		panic!("expected gradient paint");
	};
	assert_eq!(gradient.stops[0].color, Color::Current);
	let filter = &group(&tree, "filters").filters[0];
	assert!(matches!(filter.primitives[0].kind, FilterKind::Flood { color: Color::Current, .. }));
	assert!(matches!(filter.primitives[1].kind, FilterKind::DropShadow {
		color: Color::Current,
		..
	}));
	assert!(matches!(filter.primitives[2].kind, FilterKind::DiffuseLighting {
		lighting_color: Color::Current,
		..
	}));
	assert!(matches!(
		group(&tree, "shadow").filters[0].primitives[0].kind,
		FilterKind::DropShadow { color: Color::Current, .. }
	));
	let source = tree.to_svg_string(&WriteOptions::default());
	for attr in ["fill", "stroke", "stop-color", "flood-color", "lighting-color"] {
		assert!(source.contains(&format!(r#"{attr}="currentColor""#)), "{attr}");
	}
}

#[test]
fn environment_custom_properties_are_inherited_but_document_declarations_win() {
	let options = Options {
		properties: vec![("--paint".into(), "#fedcba".into()), ("--width".into(), "42px".into())],
		..Options::default()
	};
	let tree = Tree::from_str(
		r#"<svg style="width: var(--width); --width: 12px">
		<rect id="env" width="10" height="10" fill="var(--paint)"/>
		<g style="--paint: red"><rect id="local" width="10" height="10" fill="var(--paint)"/></g>
	</svg>"#,
		&options,
	)
	.unwrap();
	assert_eq!(tree.size().w, 12.0);
	assert_eq!(fill_color(path(&tree, "env")), Color::Rgb(Rgb8::new(254, 220, 186)));
	assert_eq!(fill_color(path(&tree, "local")), Color::Rgb(Rgb8::new(255, 0, 0)));
}

fn shape<'a>(group: &'a Group, id: &str) -> &'a PathNode {
	match group.node_by_id(id) {
		Some(Node::Path(path)) => path,
		node => panic!("expected path {id}: {node:?}"),
	}
}

fn pattern(paint: Option<&Paint>) -> &crate::Pattern {
	match paint {
		Some(Paint::Pattern(pattern)) => pattern,
		paint => panic!("expected a pattern: {paint:?}"),
	}
}

fn effect_group<'a>(group: &'a Group, id: &str) -> &'a Group {
	match group.node_by_id(id) {
		Some(Node::Group(group)) => group,
		node => panic!("expected group {id}: {node:?}"),
	}
}

#[test]
fn gradient_href_loops_end_the_template_chain() {
	for chain in [
		r##"<linearGradient id="a" href="#b"/>
			<linearGradient id="b" href="#a" spreadMethod="reflect"/>
			<linearGradient id="start" href="#a" x2="0.25"><stop stop-color="white"/><stop offset="1"/></linearGradient>"##,
		r##"<linearGradient id="start" href="#b" x2="0.25"><stop stop-color="white"/><stop offset="1"/></linearGradient>
			<linearGradient id="b" href="#c"/><linearGradient id="c" href="#d"/>
			<linearGradient id="d" href="#e"/><linearGradient id="e" href="#c" spreadMethod="reflect"/>"##,
	] {
		let tree = parse(&format!(
			r#"<svg width="20" height="20">{chain}<rect id="r" width="20" height="20" fill="url(#start)"/></svg>"#
		));
		let Some(Paint::LinearGradient(gradient)) =
			path(&tree, "r").fill.as_ref().map(|fill| &fill.paint)
		else {
			panic!("expected a linear gradient");
		};
		assert_eq!(gradient.base.spread_method, crate::SpreadMethod::Reflect);
		assert_eq!(gradient.base.stops.len(), 2);
	}
}

#[test]
fn object_bbox_paint_falls_back_when_the_outline_has_zero_height() {
	let tree = parse(
		r#"<svg width="40" height="40">
		<linearGradient id="box"><stop stop-color="red"/></linearGradient>
		<linearGradient id="user" gradientUnits="userSpaceOnUse"><stop stop-color="red"/></linearGradient>
		<pattern id="tiles" width=".5" height=".5"><rect width="1" height="1"/></pattern>
		<line id="bbox-gradient" x1="5" x2="25" y1="5" y2="5" stroke="url(#box) blue"/>
		<line id="user-gradient" x1="5" x2="25" y1="10" y2="10" stroke="url(#user) blue"/>
		<line id="bbox-pattern" x1="5" x2="25" y1="15" y2="15" stroke="url(#tiles) blue"/>
	</svg>"#,
	);
	for id in ["bbox-gradient", "bbox-pattern"] {
		let stroke = path(&tree, id).stroke.as_ref().unwrap();
		assert!(
			matches!(stroke.paint, Paint::Color(Color::Rgb(color)) if color == Rgb8::new(0, 0, 255))
		);
	}
	let stroke = path(&tree, "user-gradient").stroke.as_ref().unwrap();
	assert!(
		matches!(stroke.paint, Paint::Color(Color::Rgb(color)) if color == Rgb8::new(255, 0, 0))
	);
}

#[test]
fn paint_with_a_non_server_url_uses_its_fallback_inside_a_use() {
	let tree = parse(
		r##"<svg width="40" height="40">
		<defs><g id="shape"><rect id="painted" width="10" height="10" fill="url(#shape) red"/></g></defs>
		<use href="#shape"/>
	</svg>"##,
	);
	assert_eq!(fill_color(path(&tree, "painted")), Color::Rgb(Rgb8::new(255, 0, 0)));
}

#[test]
fn bbox_regions_scale_unitless_values_but_not_explicit_lengths() {
	let tree = parse(
		r#"<svg width="80" height="60">
		<pattern id="tiles" x="2px" y="50%" width="4px" height=".5"><rect width="4" height="4"/></pattern>
		<mask id="fade" x="2px" y="50%" width="4px" height=".5"><rect width="80" height="60" fill="white"/></mask>
		<rect id="tile-user" x="10" y="16" width="20" height="12" fill="url(#tiles)"/>
		<rect id="mask-user" x="10" y="16" width="20" height="12" mask="url(#fade)"/>
	</svg>"#,
	);
	let expected = Rect::new(12.0, 22.0, 4.0, 6.0);
	assert_eq!(
		pattern(
			path(&tree, "tile-user")
				.fill
				.as_ref()
				.map(|fill| &fill.paint)
		)
		.rect,
		expected
	);
	assert_eq!(group(&tree, "mask-user").mask.as_ref().unwrap().rect, expected);
}

#[test]
fn marker_reference_keywords_use_the_view_box_extent() {
	let tree = parse(
		r#"<svg width="60" height="60">
		<marker id="arrow" markerUnits="userSpaceOnUse" markerWidth="20" markerHeight="20"
			viewBox="4 6 20 20" refX="center" refY="top">
			<rect id="head" x="4" y="6" width="4" height="4"/>
		</marker>
		<line id="line" x1="20" y1="20" x2="40" y2="20" stroke="black" marker-start="url(#arrow)"/>
	</svg>"#,
	);
	let head = shape(group(&tree, "line"), "head");
	// `center`/`top` name the point (14, 6) of the viewBox, which lands on the
	// vertex.
	assert_eq!(head.bounding_box.transform(&head.abs_transform), Rect::new(10.0, 20.0, 4.0, 4.0));
}

#[test]
fn pattern_paint_reaching_its_own_pattern_becomes_none() {
	let tile = r#"patternUnits="userSpaceOnUse" width="10" height="10""#;
	let tree = parse(&format!(
		r#"<svg width="40" height="40">
		<pattern id="self" {tile}><rect id="self-tile" width="5" height="5" fill="url(#self) red" stroke="black"/></pattern>
		<pattern id="p1" {tile}><rect id="t1" width="5" height="5" fill="url(#p2)"/></pattern>
		<pattern id="p2" {tile}><rect id="t2" width="5" height="5" fill="url(#p3)"/></pattern>
		<pattern id="p3" {tile}><rect id="t3" width="5" height="5" fill="url(#p1)" stroke="green"/></pattern>
		<g fill="url(#fp)">
			<pattern id="fp" {tile}><rect id="fp-tile" width="5" height="5" stroke="blue"/></pattern>
			<rect id="fill-user" width="10" height="10"/>
		</g>
		<g stroke="url(#sp)">
			<pattern id="sp" {tile}><rect id="sp-tile" width="5" height="5" fill="green"/></pattern>
			<rect id="stroke-user" width="10" height="10" fill="none"/>
		</g>
		<rect id="direct" width="10" height="10" fill="url(#self)"/>
		<rect id="indirect" width="10" height="10" fill="url(#p1)"/>
		<rect id="entered-later" width="10" height="10" fill="url(#p2)"/>
	</svg>"#
	));
	fn fill(path: &PathNode) -> Option<&Paint> {
		path.fill.as_ref().map(|fill| &fill.paint)
	}

	let tile = shape(&pattern(fill(path(&tree, "direct"))).root, "self-tile");
	assert!(tile.fill.is_none() && tile.stroke.is_some());

	let t1 = shape(&pattern(fill(path(&tree, "indirect"))).root, "t1");
	let t2 = shape(&pattern(fill(t1)).root, "t2");
	let t3 = shape(&pattern(fill(t2)).root, "t3");
	assert!(t3.fill.is_none() && t3.stroke.is_some());

	// The link into the first pattern is cut regardless of the cycle's entry
	// point.
	let t2 = shape(&pattern(fill(path(&tree, "entered-later"))).root, "t2");
	let t3 = shape(&pattern(fill(t2)).root, "t3");
	assert!(t3.fill.is_none() && t3.stroke.is_some());

	let tile = shape(&pattern(fill(path(&tree, "fill-user"))).root, "fp-tile");
	assert!(tile.fill.is_none() && tile.stroke.is_some());
	let user = path(&tree, "stroke-user");
	let tile = shape(&pattern(user.stroke.as_ref().map(|stroke| &stroke.paint)).root, "sp-tile");
	assert!(tile.stroke.is_none() && tile.fill.is_some());
}

#[test]
fn clip_and_mask_cycles_lose_the_link_into_their_first_definition() {
	let tree = parse(
		r#"<svg width="200" height="200">
		<clipPath id="c1"><rect id="c1-rect" width="10" height="10" clip-path="url(#c2)"/></clipPath>
		<clipPath id="c2"><rect id="c2-rect" width="10" height="10" clip-path="url(#c1)"/></clipPath>
		<clipPath id="s1" clip-path="url(#s2)"><rect width="10" height="10"/></clipPath>
		<clipPath id="s2" clip-path="url(#s3)"><rect width="10" height="10"/></clipPath>
		<clipPath id="s3" clip-path="url(#s1)"><rect width="10" height="10"/></clipPath>
		<mask id="m1"><rect id="m1-rect" width="10" height="10" fill="white" mask="url(#m2)"/></mask>
		<mask id="m2"><rect id="m2-rect" width="10" height="10" fill="white" mask="url(#m1)"/></mask>
		<mask id="ms" mask="url(#ms)"><rect width="10" height="10" fill="white"/></mask>
		<rect id="child-first" width="200" height="200" clip-path="url(#c1)"/>
		<rect id="child-later" width="200" height="200" clip-path="url(#c2)"/>
		<rect id="self-first" width="200" height="200" clip-path="url(#s1)"/>
		<rect id="self-later" width="200" height="200" clip-path="url(#s2)"/>
		<rect id="mask-later" width="200" height="200" mask="url(#m2)"/>
		<rect id="mask-self" width="200" height="200" mask="url(#ms)"/>
	</svg>"#,
	);
	fn clip_ids(clip: &ClipPath) -> Vec<&str> {
		std::iter::successors(Some(clip), |clip| clip.clip_path.as_deref())
			.map(|clip| clip.id.as_str())
			.collect()
	}
	let clip = |id| group(&tree, id).clip_path.as_deref().unwrap();

	let c1 = clip("child-first");
	let c2 = effect_group(&c1.root, "c1-rect")
		.clip_path
		.as_deref()
		.unwrap();
	assert_eq!(c2.id, "c2");
	assert!(effect_group(&c2.root, "c2-rect").clip_path.is_none());
	let c2 = clip("child-later");
	assert!(effect_group(&c2.root, "c2-rect").clip_path.is_none());

	assert_eq!(clip_ids(clip("self-first")), ["s1", "s2", "s3"]);
	assert_eq!(clip_ids(clip("self-later")), ["s2", "s3"]);

	let m2 = group(&tree, "mask-later").mask.as_deref().unwrap();
	assert!(effect_group(&m2.root, "m2-rect").mask.is_none());
	let ms = group(&tree, "mask-self").mask.as_deref().unwrap();
	assert_eq!(ms.id, "ms");
	assert!(ms.mask.is_none());
}

#[test]
fn fe_image_cycles_drop_the_filter_link_that_closes_them() {
	let tree = parse(
		r##"<svg width="200" height="200"><defs>
		<filter id="f2"><feImage href="#g2"/></filter>
		<filter id="f1"><feImage href="#g1"/></filter>
		<g id="g1" filter="url(#f2)"><rect width="10" height="10"/></g>
		<g id="g2" filter="url(#f1)"><rect width="10" height="10"/></g>
	</defs><rect id="target" width="20" height="20" filter="url(#f1)"/></svg>"##,
	);
	fn image(filter: &crate::Filter) -> &Group {
		match &filter.primitives[0].kind {
			FilterKind::Image { data: FilterImageKind::Use(group), .. } => group,
			kind => panic!("expected an feImage of an element: {kind:?}"),
		}
	}
	let g1 = effect_group(image(&group(&tree, "target").filters[0]), "g1");
	assert_eq!(g1.filters.len(), 1);
	let g2 = effect_group(image(&g1.filters[0]), "g2");
	assert!(g2.filters.is_empty());
}

#[test]
fn fe_image_cannot_reenter_an_active_use_target() {
	let tree = parse(
		r##"<svg width="40" height="40"><defs>
		<filter id="f"><feImage href="#content"/><feFlood flood-color="green"/></filter>
		<g id="content"><rect id="painted" width="10" height="10" filter="url(#f)"/></g>
	</defs><use id="shown" href="#content"/></svg>"##,
	);
	let filter = &effect_group(group(&tree, "shown"), "painted").filters[0];
	// The recursive image cannot render, but still occupies its result slot.
	let [image, flood] = filter.primitives.as_slice() else {
		panic!("expected a transparent image result followed by the flood")
	};
	assert!(matches!(image.kind, FilterKind::Flood { opacity: 0.0, .. }));
	assert!(matches!(flood.kind, FilterKind::Flood { .. }));
}

#[test]
fn inherited_filter_body_cannot_call_its_own_filter() {
	let tree = parse(
		r##"<svg width="40" height="40"><defs>
		<filter id="source"><feImage href="#content"/></filter>
		<filter id="alias" href="#source"/>
		<g id="content" filter="url(#source)"><rect id="image-rect" width="10" height="10"/></g>
	</defs><rect id="painted" width="20" height="20" filter="url(#alias)"/></svg>"##,
	);
	let filter = &group(&tree, "painted").filters[0];
	let FilterKind::Image { data: FilterImageKind::Use(image), .. } = &filter.primitives[0].kind
	else {
		panic!("expected the acyclic feImage to survive");
	};
	let content = effect_group(image, "content");
	assert!(content.filters.is_empty());
	assert!(content.node_by_id("image-rect").is_some());
}

#[test]
fn mask_marker_cycles_discard_the_recursive_marker_from_the_mask() {
	for (parent, marker) in
		[(r#"marker-start="url(#arrow)""#, ""), ("", r#"marker-start="url(#arrow)""#)]
	{
		let tree = parse(&format!(
			r#"<svg width="200" height="200">
			<g {parent}>
				<mask id="m" maskUnits="userSpaceOnUse" x="0" y="0" width="200" height="200">
					<path id="mask-line" d="M40 160 H160" stroke="white" stroke-width="20" {marker}/>
				</mask>
				<path id="shown-line" d="M40 40 H160" stroke="green" stroke-width="4" marker-start="url(#arrow)"/>
			</g>
			<marker id="arrow" markerUnits="userSpaceOnUse" markerWidth="40" markerHeight="40" refX="20" refY="20">
				<rect id="marker-box" x="2" y="2" width="36" height="36" fill="white" mask="url(#m)"/>
			</marker>
			<rect id="masked" x="20" y="100" width="160" height="80" fill="green" mask="url(#m)"/>
		</svg>"#
		));

		let masked = group(&tree, "masked").mask.as_ref().unwrap();
		let marked = effect_group(group(&tree, "shown-line"), "marker-box")
			.mask
			.as_ref()
			.unwrap();
		for mask in [masked, marked] {
			let line = shape(&mask.root, "mask-line");
			assert!(line.stroke.is_some());
			assert!(mask.root.node_by_id("marker-box").is_none());
		}
	}
}

#[test]
fn use_cycles_render_only_their_acyclic_part() {
	let tree = parse(
		r##"<svg width="20" height="20">
		<use id="self" href="#self"/>
		<use id="a" href="#b"/><use id="b" href="#a"/>
		<g id="parent"><use id="back" href="#parent"/><rect id="kept" width="4" height="4"/></g>
		<g id="outer"><use id="loop1" href="#inner"/></g>
		<defs><g id="inner"><use id="loop2" href="#outer"/><rect id="leaf" width="2" height="2"/></g></defs>
	</svg>"##,
	);
	for id in ["self", "a", "b", "back"] {
		assert!(tree.node_by_id(id).is_none(), "{id}");
	}
	assert!(tree.node_by_id("kept").is_some());
	let inner = effect_group(effect_group(&tree.root, "loop1"), "inner");
	assert!(inner.node_by_id("leaf").is_some());
	let outer = effect_group(effect_group(inner, "loop2"), "outer");
	assert!(outer.children.is_empty());
}
