use std::{path::Path, sync::Arc};

use serde_json::json;
use stencil_color::Rgba8;
use stencil_math::DVec2;
use stencil_media::Svg;
use stencil_path::PathBuilder;
use stencil_text::FontSystem;

use super::*;
#[cfg(target_os = "macos")]
use crate::editor::svg_markup_draws_at_twice_its_size;
use crate::{
	geom,
	model::{
		Arrow, Asset, AssetId, BoldSpans, Color, Crop, Curve, Easing, FillStyle, Form, Geo, Heads,
		Ids, Image, Ink, InkPoint, Kind, Label, Line, Look, Meta, Pen, Polygon, Pressure, Route,
		Shape, Snapshot, Stroke, Styled, Swatch, Terminal, Text, TextStyle, ZIndex, stx,
	},
	test_gpu, text,
	theme::Theme,
};

test_gpu::batch!(shared_device_regressions:
	text_exports_as_glyph_outlines_any_viewer_draws,
	png_decodes_at_twice_the_view_size,
	png_draws_chinese_text,
	svg_markup_draws_at_twice_its_size,
);

/// `picture` drawn on the GPU as the screen draws it.
fn draw(picture: &stencil_ui::picture::Picture) -> stencil_image::PremulBitmap {
	let gpu = test_gpu::device().expect("GPU");
	let mut renderer = stencil_ui::gfx::Renderer::new(&gpu);
	stencil_ui::picture::render(&gpu, &mut renderer, &mut FontSystem::new(), picture).expect("drawn")
}

/// A font system with the repository's Geist, Ioskeley Mono and Excalifont.
fn fonts() -> FontSystem {
	let dir = Path::new("../text/tests/fixtures");
	let mut fonts = FontSystem::new();
	for (family, file, weight) in [
		("Geist", "GeistVariable.ttf", (100.0, 900.0)),
		("Ioskeley Mono Term", "IoskeleyMonoTerm-Regular.ttf", (400.0, 400.0)),
		("Ioskeley Mono Term", "IoskeleyMonoTerm-Medium.ttf", (500.0, 600.0)),
		("Excalifont", "Excalifont-Regular.ttf", (400.0, 400.0)),
	] {
		fonts
			.add_face(family, &dir.join(file), weight, false)
			.expect("font parses");
	}
	fonts
}

/// Shapes get ids and indexes in creation order.
struct Builder {
	ids:    Ids,
	index:  Option<ZIndex>,
	shapes: Vec<Shape>,
	assets: Vec<Asset>,
}

impl Builder {
	fn new() -> Self {
		Self { ids: Ids::new(5), index: None, shapes: Vec::new(), assets: Vec::new() }
	}

	fn add(&mut self, x: f64, y: f64, kind: Kind) -> Id {
		let index = ZIndex::between(self.index.as_ref(), None);
		self.index = Some(index.clone());
		let mut shape = Shape::new(self.ids.mint(), index, kind);
		shape.x = x;
		shape.y = y;
		let id = shape.id;
		self.shapes.push(shape);
		id
	}

	fn shape(&mut self, id: Id) -> &mut Shape {
		self.shapes.iter_mut().find(|s| s.id == id).unwrap()
	}

	fn doc(&self, look: Look) -> Doc {
		Doc::new(Snapshot {
			format: crate::model::FORMAT,
			meta:   Meta { look, ..Meta::default() },
			shapes: self.shapes.clone(),
			assets: self.assets.clone(),
		})
	}
}

fn rect(w: f64, h: f64, label: &str) -> Kind {
	Kind::Geo(Geo {
		form: Form::Rect,
		w,
		h,
		stroke: Stroke::default(),
		fill: None,
		label: Label::new(label.into(), TextStyle::default()),
		fill_style: Default::default(),
		grown: DVec2::ZERO,
	})
}

fn ink(pen: Pen) -> Kind {
	Kind::Ink(Ink {
		pen,
		color: Color::Swatch(Swatch::YELLOW),
		size: 8.0,
		points: Arc::from([(0.0, 0.0), (40.0, 10.0), (80.0, 0.0)].map(|(x, y)| InkPoint {
			x,
			y,
			pressure: 0.5,
		})),
		pressure: Pressure::Simulated,
		thinning: 0.5,
		smoothing: 0.5,
		streamline: 0.4,
		easing: Easing::Pen,
		nib: None,
		closed: false,
		fill: None,
		fill_style: Default::default(),
	})
}

fn text_box(text: &str, w: f64) -> Kind {
	Kind::Text(Text {
		text: text.into(),
		w,
		h: 40.0,
		style: TextStyle::default(),
		autosize: false,
		bold: BoldSpans::NONE,
	})
}

fn png_asset(width: u32, height: u32) -> Asset {
	let mut bytes = Vec::new();
	let pixels = vec![Rgba8([200, 20, 20, 255]); (width * height) as usize];
	stencil_image::encode_png(width, height, &pixels, &mut bytes).unwrap();
	Asset {
		id: AssetId::of(&bytes),
		mime: "image/png".into(),
		width,
		height,
		bytes: Arc::from(bytes),
	}
}

/// One shape of every kind, a group holding one, a highlighter.
fn every_kind() -> (Builder, Id) {
	let mut b = Builder::new();
	b.add(0.0, 0.0, rect(160.0, 90.0, "A label"));
	b.add(
		300.0,
		0.0,
		Kind::Line(Line {
			start:     DVec2::ZERO,
			end:       DVec2::new(100.0, 40.0),
			stroke:    Stroke { dash: crate::model::Dash::Dashed, ..Stroke::default() },
			heads:     Heads::default(),
			waypoints: Vec::new(),
			spline:    false,
		}),
	);
	b.add(
		0.0,
		200.0,
		Kind::Arrow(Arrow {
			start:     Terminal { point: DVec2::ZERO, bind: None },
			end:       Terminal { point: DVec2::new(200.0, 0.0), bind: None },
			route:     Route::Straight,
			bend:      None,
			waypoints: Vec::new(),
			stroke:    Stroke::default(),
			heads:     Heads::default(),
			label:     "calls".into(),
			label_at:  0.5,
		}),
	);
	b.add(
		300.0,
		200.0,
		Kind::Polygon(Polygon {
			points:     vec![DVec2::ZERO, DVec2::new(80.0, 0.0), DVec2::new(40.0, 60.0)],
			stroke:     Stroke::default(),
			fill:       Some(Color::Swatch(Swatch::SKY)),
			label:      Label::default(),
			fill_style: Default::default(),
			grown:      DVec2::ZERO,
		}),
	);
	b.add(
		500.0,
		200.0,
		Kind::Curve(Curve {
			points:     vec![DVec2::ZERO, DVec2::new(40.0, 40.0), DVec2::new(80.0, 0.0)],
			closed:     false,
			stroke:     Stroke::default(),
			fill:       None,
			fill_style: Default::default(),
		}),
	);
	b.add(0.0, 400.0, ink(Pen::Ink));
	b.add(200.0, 400.0, ink(Pen::Highlighter));
	b.add(400.0, 400.0, text_box("Some text", 200.0));
	let asset = png_asset(4, 3);
	b.add(
		0.0,
		600.0,
		Kind::Image(Image {
			asset: asset.id,
			w:     80.0,
			h:     60.0,
			crop:  Some(Crop { x: 1.0, y: 0.0, w: 2.0, h: 3.0 }),
		}),
	);
	b.assets.push(asset);
	let group = b.add(400.0, 600.0, Kind::Group);
	b.shape(group).opacity = 0.5;
	let child = b.add(10.0, 10.0, rect(40.0, 40.0, ""));
	b.shape(child).parent = Some(group);
	(b, group)
}

/// The numbers of the `viewBox` attribute.
fn view_box(svg: &str) -> DRect {
	let start = svg.find("viewBox=\"").unwrap() + "viewBox=\"".len();
	let end = start + svg[start..].find('"').unwrap();
	let v: Vec<f64> = svg[start..end]
		.split(' ')
		.map(|n| n.parse().unwrap())
		.collect();
	DRect::new(v[0], v[1], v[2], v[3])
}

fn hex(color: stencil_color::Rgba) -> String {
	let [r, g, b, _] = color.to_rgba8().0;
	format!("#{r:02x}{g:02x}{b:02x}")
}

#[test]
fn svg_draws_every_kind() {
	let (b, _) = every_kind();
	let doc = b.doc(Look::Clean);
	let svg = svg(&doc, None, false, &Options::default(), &mut fonts()).unwrap();
	assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\""));
	assert!(svg.ends_with("</svg>"));
	// Shapes, the ink outlines, the line's dash.
	assert!(svg.matches("<path ").count() >= 9, "{svg}");
	assert!(svg.contains("stroke-dasharray=\"8 4\""));
	// The label, the text box and the arrow label on its paper pill, as
	// glyph outlines titled with their text.
	for words in ["A label", "Some text", "calls"] {
		assert!(svg.contains(&format!("<title>{words}</title>")), "{words}");
	}
	assert!(!svg.contains("<text") && !svg.contains("font-family"), "{svg}");
	assert!(svg.contains("rx=\"6\""), "the arrow label's pill");
	// The cropped picture: a viewport on its natural pixels.
	assert!(svg.contains("viewBox=\"1 0 2 3\""));
	assert!(svg.contains("<image width=\"4\" height=\"3\""));
	assert!(svg.contains("xlink:href=\"data:image/png;base64,"));
	// The group's opacity on its element, the page under everything.
	assert!(svg.contains("opacity=\"0.5\">"));
	let page = hex(Theme::new(false).chrome.page);
	assert!(svg.contains(&format!("<rect x=\"{}\"", view_box(&svg).x)));
	assert!(svg.contains(&format!("fill=\"{page}\"")));
	// The native SVG parser accepts the export.
	Svg::parse(svg.as_bytes(), None).unwrap();
}

#[test]
fn svg_and_png_draw_every_form() {
	for form in Form::ALL {
		for look in [Look::Clean, Look::Sketch] {
			let mut b = Builder::new();
			let fill = Some(Color::Swatch(Swatch::BLUE));
			b.add(0.0, 0.0, Kind::Geo(Geo { form, fill, ..geo_of(form) }));
			let mirrored = b.add(300.0, 0.0, Kind::Geo(Geo { w: -160.0, ..geo_of(form) }));
			b.shape(mirrored).rotation = 0.5;
			let doc = b.doc(look);
			let svg = svg(&doc, None, false, &Options::default(), &mut fonts()).unwrap();
			Svg::parse(svg.as_bytes(), None).unwrap();
			// Only paths painted without `fill="none"` fill something: the
			// fill, flat in either look.
			let fills = svg
				.split("<path ")
				.skip(1)
				.filter(|p| {
					!p.split("/>")
						.next()
						.unwrap_or_default()
						.contains("fill=\"none\"")
				})
				.count();
			// A note is its paper in either look, filled or not (its shadows
			// are blurred rects).
			let expected = if form == Form::Note {
				2
			} else {
				usize::from(!form.is_open())
			};
			assert_eq!(fills, expected, "{form:?} in {look:?}: {svg}");
			let picture = picture(&doc, None, false, &Options::default(), &mut fonts(), 1.0).unwrap();
			assert!(picture.size.iter().all(|&side| side > 0), "{form:?}");
		}
	}
}

/// A labelless, unfilled `form` 160×100.
fn geo_of(form: Form) -> Geo {
	Geo {
		form,
		w: 160.0,
		h: 100.0,
		stroke: Stroke::default(),
		fill: None,
		label: Label::default(),
		fill_style: Default::default(),
		grown: DVec2::ZERO,
	}
}

#[test]
fn view_box_is_bounds_plus_padding() {
	let mut b = Builder::new();
	let a = b.add(-50.0, 20.0, rect(100.0, 60.0, ""));
	let c = b.add(400.0, 300.0, ink(Pen::Ink));
	b.add(5000.0, 5000.0, rect(10.0, 10.0, ""));
	let doc = b.doc(Look::Clean);
	let bounds = doc.bounds(a).union(&doc.bounds(c));
	let options = Options { padding: 10.0, background: false, frame: None };
	let svg = svg(&doc, Some(&[a, c]), false, &options, &mut fonts()).unwrap();
	let expected = bounds.outset(10.0);
	let got = view_box(&svg);
	for (g, e) in [got.x, got.y, got.w, got.h]
		.into_iter()
		.zip([expected.x, expected.y, expected.w, expected.h])
	{
		assert!((g - e).abs() < 1e-3, "{got:?} vs {expected:?}");
	}
	assert!(!svg.contains("<rect"), "no background asked for");
}

#[test]
fn a_frame_shows_what_meets_it_and_exports_even_when_empty() {
	let mut b = Builder::new();
	b.add(0.0, 0.0, rect(100.0, 60.0, "inside"));
	b.add(5000.0, 5000.0, rect(10.0, 10.0, "far"));
	let doc = b.doc(Look::Clean);
	let frame = DRect::new(-20.0, -20.0, 300.0, 200.0);
	let options = Options { frame: Some(frame), ..Options::default() };
	let svg = svg(&doc, None, false, &options, &mut fonts()).unwrap();
	assert_eq!(view_box(&svg), DRect::new(-20.0, -20.0, 300.0, 200.0));
	assert!(svg.contains("inside") && !svg.contains("far"), "{svg}");
	let empty = Options { frame: Some(DRect::new(-900.0, -900.0, 50.0, 50.0)), ..options };
	let blank = picture(&doc, None, false, &empty, &mut fonts(), 1.0).unwrap();
	assert_eq!(blank.size, [50, 50], "an empty area still exports its page");
}

#[test]
fn selection_takes_descendants_and_nothing_else() {
	let (b, group) = every_kind();
	let doc = b.doc(Look::Clean);
	let svg = svg(&doc, Some(&[group]), false, &Options::default(), &mut fonts()).unwrap();
	assert_eq!(svg.matches("<path ").count(), 1, "the group's one rectangle");
	assert!(!svg.contains("<text"));
	let view = view_box(&svg);
	let bounds = doc.bounds(group).outset(PADDING);
	assert!((view.x - bounds.x).abs() < 1e-3 && (view.w - bounds.w).abs() < 1e-3);
}

#[test]
fn nothing_to_export_is_an_error() {
	let doc = Builder::new().doc(Look::Clean);
	let mut fonts = fonts();
	assert!(matches!(
		svg(&doc, None, false, &Options::default(), &mut fonts),
		Err(ExportError::Empty)
	));
	let (b, _) = every_kind();
	let doc = b.doc(Look::Clean);
	assert!(matches!(
		picture(&doc, Some(&[]), false, &Options::default(), &mut fonts, SCALE),
		Err(ExportError::Empty)
	));
}

#[test]
fn sketch_look_draws_hand_drawn_strokes() {
	let mut b = Builder::new();
	// No label: its glyph outlines would add contours of their own.
	b.add(0.0, 0.0, rect(160.0, 90.0, ""));
	let mut fonts = fonts();
	let clean = svg(&b.doc(Look::Clean), None, false, &Options::default(), &mut fonts).unwrap();
	let sketch = svg(&b.doc(Look::Sketch), None, false, &Options::default(), &mut fonts).unwrap();
	// The clean rectangle is one closed contour of four corners; the sketch
	// one retraces each edge in wobbly passes of many points.
	let contours = |svg: &str| svg.matches('M').count();
	let segments = |svg: &str| svg.matches('L').count();
	assert_eq!(contours(&clean), 1, "{clean}");
	assert!(contours(&sketch) >= 4, "{sketch}");
	assert!(segments(&sketch) > 4 * segments(&clean));
}

/// The glyph paths of the (one) text block after its `<title>`.
fn glyph_paths(svg: &str) -> Vec<&str> {
	let at = svg.find("</title>").expect("a titled text block");
	svg[at..]
		.split("<path d=\"")
		.skip(1)
		.map(|path| path.split_once('"').unwrap().0)
		.collect()
}

/// Draws on the GPU.
#[cfg_attr(not(target_os = "macos"), test)]
fn text_exports_as_glyph_outlines_any_viewer_draws() {
	for look in [Look::Clean, Look::Mono, Look::Sketch] {
		let mut b = Builder::new();
		b.add(0.0, 0.0, text_box("Sketchy", 200.0));
		let options = Options { background: false, ..Options::default() };
		let svg = svg(&b.doc(look), None, false, &options, &mut fonts()).unwrap();
		assert!(!svg.contains("<text") && !svg.contains("font-family"), "{look:?}: {svg}");
		assert!(svg.contains("<title>Sketchy</title>"), "{look:?}: {svg}");
		assert_eq!(glyph_paths(&svg).len(), 1, "{look:?}: one line of glyphs: {svg}");
		// A viewer without any fonts draws it.
		let picture =
			stencil_ui::picture::Picture::at_scale(Svg::parse(svg.as_bytes(), None).unwrap(), 1.0)
				.unwrap();
		let bitmap = draw(&picture);
		assert!(bitmap.pixels.iter().any(|p| p.0[3] > 0), "{look:?}: the text draws");
	}
}

#[test]
fn exported_canvas_text_keeps_emoji_palette_layers() {
	let mut fonts = FontSystem::new();
	stencil_theme_geist::GEIST
		.register_fonts(&mut fonts)
		.unwrap();
	let mut b = Builder::new();
	b.add(0.0, 0.0, text_box("A😀B", 200.0));
	let options = Options { background: false, ..Options::default() };
	let exported = picture(&b.doc(Look::Clean), None, false, &options, &mut fonts, 2.0).unwrap();
	let bitmap = draw(&exported);
	for color in [Rgba8([255, 204, 77, 255]), Rgba8([102, 69, 0, 255])] {
		assert!(bitmap.pixels.contains(&color.premultiply()), "missing Twemoji layer {color:?}");
	}
}

#[test]
fn dark_and_light_colors_differ() {
	let mut b = Builder::new();
	b.add(0.0, 0.0, rect(100.0, 50.0, "ink"));
	let doc = b.doc(Look::Clean);
	let mut fonts = fonts();
	let light = svg(&doc, None, false, &Options::default(), &mut fonts).unwrap();
	let dark = svg(&doc, None, true, &Options::default(), &mut fonts).unwrap();
	for (svg, theme) in [(&light, Theme::new(false)), (&dark, Theme::new(true))] {
		let ink = hex(theme.ink(Color::default()));
		assert!(svg.contains(&format!("stroke=\"{ink}\"")), "{svg}");
		assert!(svg.contains(&format!("fill=\"{}\"", hex(theme.chrome.page))));
	}
	assert_ne!(
		hex(Theme::new(false).ink(Color::default())),
		hex(Theme::new(true).ink(Color::default()))
	);
}

#[test]
fn highlighter_multiplies_at_its_group_opacity() {
	let mut b = Builder::new();
	b.add(0.0, 0.0, ink(Pen::Highlighter));
	let doc = b.doc(Look::Clean);
	let svg = svg(&doc, None, false, &Options::default(), &mut fonts()).unwrap();
	assert!(svg.contains(&format!(
		"opacity=\"{}\" style=\"mix-blend-mode:multiply\"",
		geom::HIGHLIGHTER_ALPHA
	)));
	// The ink pen composites normally.
	let mut b = Builder::new();
	b.add(0.0, 0.0, ink(Pen::Ink));
	let svg =
		super::svg(&b.doc(Look::Clean), None, false, &Options::default(), &mut fonts()).unwrap();
	assert!(!svg.contains("mix-blend-mode"));
}

#[test]
fn wrapped_text_writes_one_glyph_path_per_layout_line() {
	let words = "the quick brown fox jumps over the lazy dog again and again";
	let mut b = Builder::new();
	let boxed = b.add(0.0, 0.0, text_box(words, 120.0));
	let labelled = b.add(0.0, 300.0, rect(120.0, 200.0, words));
	let doc = b.doc(Look::Clean);
	let mut fonts = fonts();
	let style = TextStyle::default();

	let area = geom::text_box(doc.shape(boxed).unwrap()).unwrap();
	let laid = text::layout(&mut fonts, Styled::plain(words, &style), Look::Clean, Some(area.w));
	assert!(laid.lines.len() > 1, "the text wraps");
	let svg = svg(&doc, Some(&[boxed]), false, &Options::default(), &mut fonts).unwrap();
	assert_eq!(glyph_paths(&svg).len(), laid.lines.len());

	let area = geom::text_box(doc.shape(labelled).unwrap()).unwrap();
	let fit = text::fit(&mut fonts, Styled::plain(words, &style), Look::Clean, area.w, area.h);
	assert!(fit.lines.len() > 1);
	let svg = super::svg(&doc, Some(&[labelled]), false, &Options::default(), &mut fonts).unwrap();
	assert_eq!(glyph_paths(&svg).len(), fit.lines.len());
}

#[test]
fn a_bold_word_is_drawn_heavier_and_the_words_before_it_as_they_were() {
	let mut b = Builder::new();
	let boxed = b.add(0.0, 0.0, text_box("by\nFriday", 200.0));
	let svg = |b: &Builder| {
		let doc = b.doc(Look::Clean);
		super::svg(&doc, None, false, &Options::default(), &mut fonts()).unwrap()
	};
	let plain = svg(&b);
	if let Kind::Text(t) = &mut b.shape(boxed).kind {
		t.bold = BoldSpans::from(vec![[3, 9]]);
	}
	let mixed = svg(&b);
	let (plain, mixed) = (glyph_paths(&plain), glyph_paths(&mixed));
	assert_eq!((plain.len(), mixed.len()), (2, 2), "a path per line");
	assert_eq!(plain[0], mixed[0]);
	assert_ne!(plain[1], mixed[1]);
}

#[test]
fn text_after_a_tab_starts_at_the_layout_tab_stop() {
	let mut b = Builder::new();
	let style = TextStyle { align: crate::model::Align::Start, ..TextStyle::default() };
	let boxed = b.add(0.0, 0.0, text_box("a\tb", 400.0));
	if let Kind::Text(t) = &mut b.shape(boxed).kind {
		t.style = style;
	}
	let doc = b.doc(Look::Clean);
	let mut fonts = fonts();
	let area = geom::text_box(doc.shape(boxed).unwrap()).unwrap();
	let laid = text::layout(&mut fonts, Styled::plain("a\tb", &style), Look::Clean, Some(area.w));
	let tab_stop = laid.pen_x(0, 2).expect("b is drawn");
	let space = text::layout(&mut fonts, Styled::plain("a b", &style), Look::Clean, None)
		.pen_x(0, 2)
		.unwrap();
	assert!(tab_stop > space * 2.0, "the tab advances to a stop: {tab_stop} vs {space}");

	let svg = svg(&doc, Some(&[boxed]), false, &Options::default(), &mut fonts).unwrap();
	let paths = glyph_paths(&svg);
	assert_eq!(paths.len(), 1, "both glyphs share the same line path: {svg}");
	let between = area.x + f64::midpoint(tab_stop, space);
	let mut contour = PathBuilder::default();
	let (mut a, mut x) = (f64::INFINITY, f64::INFINITY);
	for d in paths[0].split_inclusive('Z') {
		contour.clear();
		contour.parse(d);
		let [min, _] = contour.hull().expect("a closed glyph contour");
		let left = f64::from(min.x);
		if left < between {
			a = a.min(left);
		} else {
			x = x.min(left);
		}
	}
	assert!(a < between, "a draws before the tab stop");
	// b's ink starts at its pen plus its left side bearing.
	let pen = area.x + tab_stop;
	let bearing = f64::from(laid.size) * 0.2;
	assert!((pen..pen + bearing).contains(&x), "b's ink at {x}, the layout puts its pen at {pen}");
}

#[test]
fn deeply_nested_groups_export_on_a_small_stack() {
	const DEPTH: usize = 5_000;
	let svg = crate::testing::within_stack(60, 256 << 10, || {
		let mut b = Builder::new();
		let mut parent = None;
		for _ in 0..DEPTH {
			let group = b.add(1.0, 0.0, Kind::Group);
			b.shape(group).parent = parent;
			parent = Some(group);
		}
		let leaf = b.add(0.0, 0.0, rect(10.0, 10.0, ""));
		b.shape(leaf).parent = parent;
		let doc = b.doc(Look::Clean);
		svg(&doc, None, false, &Options::default(), &mut FontSystem::new()).unwrap()
	});
	assert!(svg.contains("<path "), "the leaf is drawn");
	assert!(svg.matches("<g").count() <= 66, "group elements nest boundedly");
	// The groups' offsets still add up: the leaf sits DEPTH units right.
	let x = view_box(&svg).x;
	let want = DEPTH as f64 - Options::default().padding;
	// Less the outline's margin for strokes and sketching.
	assert!((want - 16.0..=want).contains(&x), "{x} vs {want}");
	Svg::parse(svg.as_bytes(), None).unwrap();
}

/// Draws on the GPU.
#[cfg_attr(not(target_os = "macos"), test)]
fn png_decodes_at_twice_the_view_size() {
	let (b, _) = every_kind();
	let doc = b.doc(Look::Clean);
	let mut fonts = fonts();
	let written = svg::write(&doc, None, false, &Options::default(), &mut fonts).unwrap();
	let picture = picture(&doc, None, false, &Options::default(), &mut fonts, SCALE).unwrap();
	let size = picture.size;
	let bytes = png(size, Some(draw(&picture))).unwrap();
	let info = stencil_image::info(&bytes).unwrap();
	assert_eq!(info.width, (written.view.w * 2.0).ceil() as u32);
	assert_eq!(info.height, (written.view.h * 2.0).ceil() as u32);
	assert!(
		matches!(png(size, None), Err(ExportError::Raster { width, height }) if [width, height] == size),
		"a picture that did not draw says its size"
	);
}

/// Chinese text draws using an installed CJK face, including platform
/// fallback. Draws on the GPU.
#[cfg_attr(not(target_os = "macos"), test)]
fn png_draws_chinese_text() {
	let style = stencil_text::TextStyle {
		families: vec![stencil_text::Family::Named(text::family(Look::Clean).to_owned())],
		..stencil_text::TextStyle::default()
	};
	if fonts().drawable_face_for_char(&style, '浏').is_none() {
		return;
	}
	let png_of = |label: &str| {
		let mut b = Builder::new();
		b.add(0.0, 0.0, rect(300.0, 80.0, label));
		let picture =
			picture(&b.doc(Look::Clean), None, false, &Options::default(), &mut fonts(), SCALE)
				.unwrap();
		draw(&picture).pixels
	};
	assert!(png_of("浏览器") != png_of(""), "Chinese text draws");
}

#[test]
fn png_of_a_huge_document_is_clamped() {
	let mut b = Builder::new();
	b.add(0.0, 0.0, rect(100_000.0, 10.0, ""));
	let doc = b.doc(Look::Clean);
	let mut fonts = fonts();
	let view = svg::write(&doc, None, false, &Options::default(), &mut fonts)
		.unwrap()
		.view;
	let picture = picture(&doc, None, false, &Options::default(), &mut fonts, SCALE).unwrap();
	let [width, height] = picture.size;
	assert_eq!(width, MAX_PNG_SIDE);
	let scale = f64::from(MAX_PNG_SIDE) / view.w;
	assert_eq!(height, (view.h * scale).ceil() as u32);
}

#[test]
fn file_round_trips() {
	let (b, _) = every_kind();
	let doc = b.doc(Look::Sketch);
	let bytes = file(&doc);
	let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
	assert_eq!(value["stencil"], 3);
	let opened = open(&bytes, &mut Ids::new(1)).unwrap();
	assert_eq!(opened, doc.snapshot());
	assert!(!opened.assets.is_empty());
}

#[test]
fn opens_old_files_through_the_importer() {
	let v2 = serde_json::to_vec(&json!({
		"stencil": 2,
		"snapshot": {"version": 1, "shapes": [
			{"id": "000000000000000a", "parent": "page", "index": "a1", "x": 10.0, "y": 20.0,
			 "rotation": 0.0, "opacity": 1.0, "locked": false, "type": "rect",
			 "props": {"w": 100.0, "h": 50.0, "seed": 1, "color": "@fg", "fill": "transparent",
				"strokeWidth": 2.0, "dash": "solid", "text": "old", "textColor": "@fg",
				"fontSize": 18.0, "textAlign": "center", "textVerticalAlign": "middle",
				"textBold": false, "textItalic": false, "textUnderline": false}}
		], "bindings": []},
		"assets": {}
	}))
	.unwrap();
	let opened = open(&v2, &mut Ids::new(11)).unwrap();
	assert_eq!(opened, stx::import(&v2, &mut Ids::new(11)).unwrap());
	assert_eq!(opened.shapes.len(), 1);

	let newer = br#"{"stencil": 4, "snapshot": {}}"#;
	assert!(matches!(open(newer, &mut Ids::new(1)), Err(ExportError::Version(4))));
	assert!(matches!(open(b"not json", &mut Ids::new(1)), Err(ExportError::Import(_))));
}

#[test]
fn opens_a_bare_snapshot() {
	let (b, _) = every_kind();
	let doc = b.doc(Look::Mono);
	let snapshot = doc.snapshot();
	assert_eq!(open(&snapshot.to_json(), &mut Ids::new(1)).unwrap(), snapshot);
}

#[test]
fn a_pattern_fill_exports_as_one_hatching_pattern_per_color() {
	let mut b = Builder::new();
	let red = Some(Color::Swatch(Swatch::RED));
	for x in [0.0, 200.0] {
		let geo = Geo { fill: red, fill_style: FillStyle::Pattern, ..geo_of(Form::Ellipse) };
		b.add(x, 0.0, Kind::Geo(geo));
	}
	b.add(400.0, 0.0, Kind::Geo(Geo { fill: red, ..geo_of(Form::Rect) }));
	let doc = b.doc(Look::Clean);
	let svg = svg(&doc, None, false, &Options::default(), &mut fonts()).unwrap();
	assert_eq!(svg.matches("<pattern ").count(), 1, "{svg}");
	assert_eq!(svg.matches("fill=\"url(#hatch0)\"").count(), 2, "{svg}");
	assert!(svg.contains("patternUnits=\"userSpaceOnUse\""), "anchored in the shape's space");
}
