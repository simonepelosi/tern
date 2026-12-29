use std::{path::PathBuf, sync::Arc};

use stencil_math::Affine2;
use stencil_path::PathBuilder;
use stencil_svg::{Font, FontFamily, FontStretch, TextFlow, TypesetSpan};
use stencil_text::FontSystem;

use crate::{Svg, SvgFonts};

fn fixtures() -> PathBuf {
	stencil_checkout::crate_dir!().join("../text/tests/fixtures")
}

fn fixture_fonts() -> FontSystem {
	let mut fonts = FontSystem::new();
	fonts.load_dir(&fixtures());
	fonts
}

#[test]
fn font_detection_finds_text_and_font_relative_units() {
	assert!(SvgFonts::needs_fonts(b"<svg><text>a</text></svg>"));
	assert!(SvgFonts::needs_fonts(b"<svg:text>"), "prefixed elements count");
	assert!(SvgFonts::needs_fonts(&[0x1f, 0x8b, 8]), "SVGZ is not inflated to look");
	for markup in [
		&b"<rect width='12CH'/>"[..],
		b"<rect x='1ex'/>",
		b"<rect width='1.cap'/>",
		b"<rect height='1ic'/>",
		b"<rect y='1lh'/>",
		b"<rect height='1rlh'/>",
		b"<rect style='width:calc(1.2e+2ch);'/>",
		b"<rect x='-.5ex'/>",
	] {
		assert!(SvgFonts::needs_fonts(markup), "{markup:?}");
	}
	assert!(!SvgFonts::needs_fonts(b"<svg><rect class='text' width='12px'/></svg>"));
	assert!(!SvgFonts::needs_fonts(b"<svg><texture id='prefix:text'/></svg>"));
	assert!(!SvgFonts::needs_fonts(b"<rect id='12chairs' width='2em' height='1vi'/>"));
	assert!(!SvgFonts::needs_fonts(b"<image href='data:image/png;base64,QU1ch'/>"));
	assert!(!SvgFonts::needs_fonts(b"<image href='data:image/png;base64,12345ch'/>"));
}

#[test]
fn a_shape_only_svg_uses_the_registered_font_for_glyph_heights() {
	const GEIST: &[u8] = include_bytes!("../../text/tests/fixtures/GeistVariable.ttf");
	let table = |tag: &[u8; 4]| {
		let count = u16::from_be_bytes([GEIST[4], GEIST[5]]);
		let record = GEIST[12..]
			.as_chunks::<16>()
			.0
			.iter()
			.take(usize::from(count))
			.find(|record| &record[..4] == tag)
			.unwrap();
		let at = u32::from_be_bytes(*record[8..].first_chunk().unwrap()) as usize;
		&GEIST[at..]
	};
	let head = table(b"head");
	let os2 = table(b"OS/2");
	let units_per_em = f32::from(u16::from_be_bytes([head[18], head[19]]));
	let x_height = f32::from(i16::from_be_bytes([os2[86], os2[87]]));
	let cap_height = f32::from(i16::from_be_bytes([os2[88], os2[89]]));
	let fonts = SvgFonts::from_system(fixture_fonts());
	let svg = Svg::parse(
		br#"<svg width="200" height="100" font-family="Geist" font-size="40"
			style="font-optical-sizing:none"><rect id="bounds" x="1ex" width="1cap" height="2"/></svg>"#,
		Some(&fonts),
	)
	.unwrap();
	let Some(stencil_svg::Node::Path(path)) = svg.tree().node_by_id("bounds") else {
		panic!("expected the font-relative rectangle");
	};
	assert!((path.bounding_box.x - x_height * 40.0 / units_per_em).abs() < 0.001);
	assert!((path.bounding_box.w - cap_height * 40.0 / units_per_em).abs() < 0.001);
}

#[test]
fn typesetting_uses_host_fallback_and_outlines() {
	let typesetter = SvgFonts::from_system(fixture_fonts()).typesetter();
	let text = "A\u{F121}B";
	let font = Font { families: vec![FontFamily::Named("Geist".to_owned())], ..Font::default() };
	let span = TypesetSpan {
		range:          0..text.len(),
		font:           &font,
		size:           16.0,
		letter_spacing: 0.0,
		word_spacing:   0.0,
		small_caps:     false,
	};
	let mut glyphs = Vec::new();
	typesetter.typeset(text, &[span], TextFlow::default(), &mut glyphs);
	let [a, icon, b] = glyphs.as_slice() else {
		panic!("expected one glyph per cluster");
	};
	assert_eq!([a.cluster, icon.cluster, b.cluster], [0, 1, 4]);
	assert_eq!(a.face, b.face);
	assert_ne!(a.face, icon.face);
	assert_ne!(icon.glyph, 0);

	let mut path = PathBuilder::default();
	typesetter.outline(a.face, a.glyph, 16.0, Affine2::IDENTITY, &mut path);
	let path = path.finish().expect("the letter A has an outline");
	assert!(path.bounds().y < 0.0);
}

#[test]
fn fallback_family_keeps_requested_families_first() {
	let typesetter = SvgFonts::from_system(fixture_fonts())
		.with_generic("monospace", "Ioskeley Mono Term")
		.with_fallback("Geist")
		.typesetter();
	let face = |families| {
		let font = Font { families, ..Font::default() };
		let span = TypesetSpan {
			range:          0..1,
			font:           &font,
			size:           16.0,
			letter_spacing: 0.0,
			word_spacing:   0.0,
			small_caps:     false,
		};
		let mut glyphs = Vec::new();
		typesetter.typeset("A", &[span], TextFlow::default(), &mut glyphs);
		glyphs[0].face
	};
	let missing = FontFamily::Named("Stencil Missing Test Family".to_owned());
	let geist = face(vec![FontFamily::Named("Geist".to_owned())]);
	let mono = face(vec![FontFamily::Monospace]);
	assert_ne!(geist, mono);
	assert_eq!(face(vec![missing.clone()]), geist);
	assert_eq!(face(vec![missing, FontFamily::Monospace]), mono);
}

#[test]
fn stretch_does_not_scale_a_face_without_width_variants() {
	let typesetter = SvgFonts::from_system(fixture_fonts()).typesetter();
	let probe = |stretch| {
		let mut glyphs = Vec::new();
		let font =
			Font { families: vec![FontFamily::Named("Geist".into())], stretch, ..Font::default() };
		typesetter.typeset(
			"Text",
			&[TypesetSpan {
				range:          0..4,
				font:           &font,
				size:           40.0,
				letter_spacing: 0.0,
				word_spacing:   0.0,
				small_caps:     false,
			}],
			TextFlow::default(),
			&mut glyphs,
		);
		glyphs
			.into_iter()
			.map(|glyph| (glyph.face, glyph.advance))
			.collect::<Vec<_>>()
	};
	let normal = probe(FontStretch::Normal);
	assert!(normal.iter().any(|&(_, advance)| advance > 0.0));
	assert_eq!(probe(FontStretch::ExtraCondensed), normal);
}

#[cfg(feature = "gfx")]
#[test]
fn parse_draws_text_and_an_embedded_png() {
	use stencil_color::Rgba;
	use stencil_gfx::{Gpu, Rect, Renderer, Scene};

	use crate::{Look, probe};
	let markup = br#"<svg xmlns="http://www.w3.org/2000/svg" width="80" height="32">
		<text x="4" y="25" font-family="Geist" font-size="20">SVG</text>
		<image x="64" y="4" width="8" height="8" href="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgYPj/HwADAgH/5ncLrgAAAABJRU5ErkJggg=="/>
	</svg>"#;
	let mut fonts = fixture_fonts();
	let svg = Svg::parse(markup, Some(&SvgFonts::of(&mut fonts))).unwrap();
	assert_eq!(probe(markup), Some(svg.size()));

	let gpu = Gpu::new().expect("GPU");
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	svg.drawing()
		.draw(&mut scene, Rect::new(0.0, 0.0, 80.0, 32.0), &Look::default());
	let image =
		Renderer::new(&gpu).render_to_image(&gpu, &scene, &mut fonts, 80, 32, 1.0, Rgba::TRANSPARENT);
	assert!(
		image
			.pixels
			.as_chunks::<80>()
			.0
			.iter()
			.any(|row| row[..64].iter().any(|p| p.0[3] != 0)),
		"text must draw ink"
	);
	assert_eq!(image.pixel(68, 8).0, [0, 0, 255, 255]);
}

#[test]
fn svg_fonts_are_shared_until_a_face_is_registered() {
	let mut fonts = fixture_fonts();
	let before = SvgFonts::of(&mut fonts).typesetter();
	let same = SvgFonts::of(&mut fonts).typesetter();
	assert!(Arc::ptr_eq(&before, &same));

	fonts
		.add_face("Another family", &fixtures().join("GeistVariable.ttf"), (100.0, 900.0), false)
		.unwrap();
	let after = SvgFonts::of(&mut fonts).typesetter();
	assert!(!Arc::ptr_eq(&before, &after));
}
