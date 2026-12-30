use std::sync::Arc;

use stencil_math::{DAffine2, DVec2};

use super::*;
use crate::model::{
	Arrow, AssetId, BoldSpans, Curve, Easing, FillStyle, Form, Geo, Head, Heads, Id, Image, Ink,
	InkPoint, Kind, Label, Line, Pen, Polygon, Pressure, Route, Stroke, Terminal, Text, TextStyle,
	ZIndex,
};

fn shape(kind: Kind) -> Shape {
	Shape::new(Id(7), ZIndex::first(), kind)
}

fn hit(shape: &Shape, p: DVec2, tolerance: f64) -> Option<Hit> {
	Skeleton::new(shape).hit(p, tolerance)
}

fn touches(shape: &Shape, area: &[DVec2]) -> bool {
	Skeleton::new(shape).touches(&flatten::Region::new(area.to_vec()))
}

fn enclosed(shape: &Shape, area: &[DVec2]) -> bool {
	Skeleton::new(shape).enclosed(&flatten::Region::new(area.to_vec()))
}

fn crossed(shape: &Shape, a: DVec2, b: DVec2, radius: f64) -> bool {
	Skeleton::new(shape).crossed(a, b, radius)
}

fn geo(form: Form, w: f64, h: f64) -> Geo {
	Geo {
		form,
		w,
		h,
		stroke: Stroke::default(),
		fill: None,
		label: Label::default(),
		fill_style: Default::default(),
		grown: DVec2::ZERO,
	}
}

fn arrow(route: Route, end: DVec2) -> Arrow {
	Arrow {
		start: Terminal { point: DVec2::ZERO, bind: None },
		end: Terminal { point: end, bind: None },
		route,
		bend: None,
		waypoints: Vec::new(),
		stroke: Stroke::default(),
		heads: Heads { end: Head::Filled, ..Heads::default() },
		label: String::new(),
		label_at: 0.5,
	}
}

fn ink(pen: Pen) -> Ink {
	Ink {
		pen,
		color: Color::default(),
		size: 8.0,
		points: Arc::from([
			InkPoint { x: 0.0, y: 0.0, pressure: 0.5 },
			InkPoint { x: 50.0, y: 0.0, pressure: 0.5 },
			InkPoint { x: 100.0, y: 0.0, pressure: 0.5 },
		]),
		pressure: Pressure::Simulated,
		thinning: 0.5,
		smoothing: 0.5,
		streamline: 0.4,
		easing: Easing::Pen,
		nib: None,
		closed: false,
		fill: None,
		fill_style: Default::default(),
	}
}

fn text() -> Text {
	Text {
		text:     "hi".into(),
		w:        100.0,
		h:        40.0,
		style:    TextStyle::default(),
		autosize: false,
		bold:     BoldSpans::NONE,
	}
}

fn image() -> Image {
	Image { asset: AssetId(1), w: 80.0, h: 60.0, crop: None }
}

#[test]
fn frames_per_kind() {
	assert_eq!(
		frame(&shape(Kind::Geo(geo(Form::Rect, 160.0, 100.0)))),
		DRect::new(0.0, 0.0, 160.0, 100.0)
	);
	// flipped boxes normalize
	assert_eq!(
		frame(&shape(Kind::Geo(geo(Form::Ellipse, -40.0, -20.0)))),
		DRect::new(-40.0, -20.0, 40.0, 20.0)
	);
	assert_eq!(frame(&shape(Kind::Text(text()))), DRect::new(0.0, 0.0, 100.0, 40.0));
	assert_eq!(frame(&shape(Kind::Image(image()))), DRect::new(0.0, 0.0, 80.0, 60.0));
	let line = Line {
		start:     DVec2::new(10.0, 50.0),
		end:       DVec2::new(-10.0, 0.0),
		stroke:    Stroke::default(),
		heads:     Heads::default(),
		waypoints: Vec::new(),
		spline:    false,
	};
	assert_eq!(frame(&shape(Kind::Line(line))), DRect::new(-10.0, 0.0, 20.0, 50.0));
	let poly = Polygon {
		points:     vec![DVec2::ZERO, DVec2::new(30.0, -10.0), DVec2::new(20.0, 40.0)],
		stroke:     Stroke::default(),
		fill:       None,
		label:      Label::default(),
		fill_style: Default::default(),
		grown:      DVec2::ZERO,
	};
	assert_eq!(frame(&shape(Kind::Polygon(poly))), DRect::new(0.0, -10.0, 30.0, 50.0));
	assert_eq!(frame(&shape(Kind::Group)), DRect::default());
	// a curved arrow's frame is the curve's real extent, not its control
	let curved = frame(&shape(Kind::Arrow(arrow(Route::Curve, DVec2::new(200.0, 0.0)))));
	assert!((curved.h - 28.0).abs() < 0.2, "quadratic peaks halfway to its control: {curved:?}");
	// waypoints extend straight routes
	let mut a = arrow(Route::Straight, DVec2::new(100.0, 0.0));
	a.waypoints = vec![DVec2::new(50.0, -30.0)];
	assert_eq!(frame(&shape(Kind::Arrow(a))), DRect::new(0.0, -30.0, 100.0, 30.0));
	// an open curve through three anchors
	let c = Curve {
		points:     vec![DVec2::ZERO, DVec2::new(50.0, 100.0), DVec2::new(100.0, 0.0)],
		closed:     false,
		stroke:     Stroke::default(),
		fill:       None,
		fill_style: Default::default(),
	};
	assert!((frame(&shape(Kind::Curve(c))).h - 50.0).abs() < 0.2);
}

#[test]
fn bounds_cover_strokes_heads_and_labels() {
	let rect = shape(Kind::Geo(Geo {
		stroke: Stroke { width: 4.0, ..Stroke::default() },
		..geo(Form::Rect, 100.0, 50.0)
	}));
	assert!(bounds(&rect).contains_rect(&frame(&rect).outset(2.0)));
	let mut a = arrow(Route::Straight, DVec2::new(100.0, 0.0));
	a.stroke.width = 10.0;
	let b = bounds(&shape(Kind::Arrow(a.clone())));
	// head size 40 → wings ±18 across the shaft
	assert!(b.y <= -18.0 && b.max().y >= 18.0);
	a.label = "a fairly long label".into();
	let with_label = bounds(&shape(Kind::Arrow(a.clone())));
	assert!(with_label.contains_rect(&label_box(&a).unwrap()));
	assert_eq!(bounds(&shape(Kind::Text(text()))), frame(&shape(Kind::Text(text()))));
	assert_eq!(bounds(&shape(Kind::Group)), DRect::default());
}

#[test]
fn sketch_never_escapes_bounds() {
	for form in Form::ALL {
		for (w, h) in [(3.0, 200.0), (160.0, 100.0), (-120.0, 90.0)] {
			let s = shape(Kind::Geo(Geo { fill: Some(Color::default()), ..geo(form, w, h) }));
			let b = bounds(&s);
			for part in outline(&s, Look::Sketch).parts {
				let pb = part.path.bounds().unwrap();
				assert!(b.contains_rect(&pb), "{form:?} {w}×{h}: {pb:?} outside {b:?}");
			}
		}
	}
}

#[test]
fn open_forms_are_strokes_only() {
	for form in [Form::Bracket, Form::Brace] {
		let s = shape(Kind::Geo(Geo {
			fill: Some(Color::default()),
			label: Label { text: "x".into(), ..Label::default() },
			..geo(form, 40.0, 200.0)
		}));
		for look in [Look::Clean, Look::Sketch] {
			let o = outline(&s, look);
			assert!(
				o.parts
					.iter()
					.all(|p| matches!(p.paint, Paint::Stroke { .. })),
				"{form:?} paints no fill"
			);
			assert!(!o.parts[0].path.els.contains(&El::Close), "{form:?} stays open");
		}
		assert_eq!(hit(&s, DVec2::new(30.0, 100.0), 2.0), None, "{form:?}: no inside");
		assert_eq!(hit(&s, DVec2::new(40.0, 0.0), 2.0), Some(Hit::Edge), "{form:?}: its tip");
		assert!(!touches(&s, &DRect::new(25.0, 90.0, 10.0, 20.0).corners()));
		assert!(crossed(&s, DVec2::new(-10.0, 100.0), DVec2::new(50.0, 100.0), 1.0));
		assert_eq!((text_box(&s), can_bind(&s), s.kind.text()), (None, false, None));
	}
	// The bracket's bar runs down its left edge; the brace's point is at
	// the middle of it.
	let bracket = shape(Kind::Geo(geo(Form::Bracket, 40.0, 200.0)));
	assert_eq!(hit(&bracket, DVec2::new(0.0, 40.0), 1.0), Some(Hit::Edge));
	let brace = shape(Kind::Geo(geo(Form::Brace, 40.0, 200.0)));
	assert_eq!(hit(&brace, DVec2::new(0.0, 100.0), 1.0), Some(Hit::Edge));
	assert_eq!(hit(&brace, DVec2::new(20.0, 60.0), 1.0), Some(Hit::Edge), "the spine");
	assert_eq!(hit(&brace, DVec2::new(0.0, 40.0), 1.0), None);
}

#[test]
fn diagram_forms_fill_label_and_bind() {
	let filled =
		|form, w, h| shape(Kind::Geo(Geo { fill: Some(Color::default()), ..geo(form, w, h) }));
	// A cylinder: its silhouette filled, the cap's front rim stroked too.
	let cylinder = filled(Form::Cylinder, 120.0, 160.0);
	let o = outline(&cylinder, Look::Clean);
	assert_eq!(o.parts.len(), 3, "fill, outline, rim");
	assert_eq!(hit(&cylinder, DVec2::new(60.0, 100.0), 1.0), Some(Hit::Inside));
	assert_eq!(hit(&cylinder, DVec2::new(1.0, 1.0), 0.5), None, "outside the cap");
	// The rim: the cap's front, 2 × 18 below the top in the middle.
	let hollow = shape(Kind::Geo(geo(Form::Cylinder, 120.0, 160.0)));
	assert_eq!(hit(&hollow, DVec2::new(60.0, 36.0), 1.0), Some(Hit::Edge));
	let near = |a: DRect, b: DRect| {
		a.origin().distance(b.origin()) < 1e-9 && a.max().distance(b.max()) < 1e-9
	};
	// Below the cap and above the bottom's front, padded 8.48 (106 × 0.08).
	let label = text_box(&cylinder).unwrap();
	assert!(near(label, DRect::new(8.48, 44.48, 103.04, 89.04)), "{label:?}");

	let star = filled(Form::Star, 200.0, 190.0);
	assert_eq!(hit(&star, DVec2::new(100.0, 105.0), 1.0), Some(Hit::Inside));
	assert_eq!(hit(&star, DVec2::new(5.0, 180.0), 1.0), None, "between two points");

	let imprecise = Bind { target: Id(1), anchor: DVec2::splat(0.5), precise: false };
	let at = |form, w| {
		let target = shape(Kind::Geo(geo(form, w, 100.0)));
		bind_point(&target, &imprecise, DVec2::new(1000.0, 50.0), 0.0)
	};
	let close = |a: DVec2, b: DVec2| (a - b).length() < 0.2;
	// The hexagon's points reach the box's sides; its label keeps clear of
	// them (half their 29 reach, then the 8 padding).
	assert!(close(at(Form::Hexagon, 200.0), DVec2::new(200.0, 50.0)));
	let label = text_box(&shape(Kind::Geo(geo(Form::Hexagon, 200.0, 100.0)))).unwrap();
	assert!(near(label, DRect::new(22.5, 8.0, 155.0, 84.0)), "{label:?}");
	// A parallelogram leaning right, then mirrored to lean left.
	assert!(close(at(Form::Parallelogram, 200.0), DVec2::new(182.5, 50.0)));
	assert!(close(at(Form::Parallelogram, -200.0), DVec2::new(-17.5, 50.0)));
	assert!(can_bind(&shape(Kind::Geo(geo(Form::Cylinder, 1.0, 1.0)))));

	// A pill's ends are half circles: its box's corners are outside it.
	let pill = filled(Form::Pill, 200.0, 80.0);
	assert_eq!(hit(&pill, DVec2::new(100.0, 40.0), 1.0), Some(Hit::Inside));
	assert_eq!(hit(&pill, DVec2::new(4.0, 4.0), 1.0), None);
	assert!(close(at(Form::Pill, 200.0), DVec2::new(200.0, 50.0)), "the round end's tip");
	let label = text_box(&pill).unwrap();
	assert!(label.x > 11.0 && label.max().x < 189.0, "clear of the round ends: {label:?}");
}

#[test]
fn outline_parts_clean_and_sketch() {
	let hollow = shape(Kind::Geo(geo(Form::Rect, 100.0, 50.0)));
	let o = outline(&hollow, Look::Clean);
	assert_eq!(o.parts.len(), 1);
	assert!(
		matches!(o.parts[0].paint, Paint::Stroke { width, dash: Dash::Solid, .. } if width == 2.0)
	);
	assert_eq!((o.alpha, o.blend), (1.0, Blend::Normal));
	assert_eq!(outline(&hollow, Look::Mono), o);

	let mut g = geo(Form::Ellipse, 100.0, 50.0);
	g.fill = Some(Color::default());
	g.stroke.dash = Dash::Dashed;
	let filled = shape(Kind::Geo(g));
	let o = outline(&filled, Look::Clean);
	assert_eq!(o.parts.len(), 2);
	assert!(matches!(o.parts[0].paint, Paint::Fill(_)));
	assert!(matches!(o.parts[1].paint, Paint::Stroke { dash: Dash::Dashed, .. }));
	assert!(
		o.parts[0]
			.path
			.els
			.iter()
			.any(|e| matches!(e, El::Cubic(..))),
		"clean ellipse is exact"
	);

	// sketch: the same flat fill (tldraw, Excalidraw) under the hand passes
	let s = outline(&filled, Look::Sketch);
	assert_eq!(s.parts.len(), 2);
	assert!(matches!(s.parts[0].paint, Paint::Fill(_)), "a solid fill fills the whole shape");
	assert!(matches!(s.parts[1].paint, Paint::Stroke { dash: Dash::Dashed, .. }));
	// a pattern lays hand hachure over its faint tint instead of crisp lines
	let Kind::Geo(mut g) = filled.kind else {
		unreachable!()
	};
	g.fill_style = FillStyle::Pattern;
	let p = outline(&shape(Kind::Geo(g)), Look::Sketch);
	assert_eq!(p.parts.len(), 3);
	assert!(matches!(p.parts[0].paint, Paint::Tint(_)));
	assert!(
		matches!(p.parts[1].paint, Paint::Stroke { width, dash: Dash::Solid, .. } if (width - 1.2).abs() < 1e-6)
	);
	let rect = outline(&hollow, Look::Sketch);
	let moves = rect.parts[0]
		.path
		.els
		.iter()
		.filter(|e| matches!(e, El::Move(_)))
		.count();
	assert_eq!(moves, 8, "four edges, two passes each");

	// text, images and groups paint nothing here
	for kind in [Kind::Text(text()), Kind::Image(image()), Kind::Group] {
		assert!(outline(&shape(kind), Look::Sketch).parts.is_empty());
	}

	// arrows: route stroke + one fill per filled head; open heads stroke
	let mut a = arrow(Route::Elbow, DVec2::new(100.0, 80.0));
	a.heads = Heads { start: Head::Open, end: Head::Dot, size: None };
	let o = outline(&shape(Kind::Arrow(a.clone())), Look::Clean);
	assert_eq!(o.parts.len(), 3);
	assert!(matches!(o.parts[1].paint, Paint::Stroke { .. }));
	assert!(matches!(o.parts[2].paint, Paint::Fill(_)));
	assert_eq!(outline(&shape(Kind::Arrow(a)), Look::Sketch).parts.len(), 3);
}

#[test]
fn sketch_is_deterministic_and_local() {
	let a = shape(Kind::Geo(geo(Form::Diamond, 120.0, 80.0)));
	let mut moved = a.clone();
	moved.x = 5000.0;
	moved.y = -3.0;
	moved.rotation = 1.0;
	assert_eq!(outline(&a, Look::Sketch), outline(&a, Look::Sketch));
	assert_eq!(outline(&a, Look::Sketch), outline(&moved, Look::Sketch));
	let mut other = a.clone();
	other.id = Id(8);
	assert_ne!(outline(&a, Look::Sketch), outline(&other, Look::Sketch));
	let resized = shape(Kind::Geo(geo(Form::Diamond, 121.0, 80.0)));
	assert_ne!(
		outline(&a, Look::Sketch).parts[0].path,
		outline(&resized, Look::Sketch).parts[0].path
	);
}

#[test]
fn hit_rules() {
	let hollow = shape(Kind::Geo(geo(Form::Rect, 100.0, 100.0)));
	assert_eq!(hit(&hollow, DVec2::new(50.0, 50.0), 4.0), None, "hollow: edge only");
	// stroke 2 → half 1, tolerance 4: within 5 of the edge
	assert_eq!(hit(&hollow, DVec2::new(50.0, -5.0), 4.0), Some(Hit::Edge));
	assert_eq!(hit(&hollow, DVec2::new(50.0, -5.01), 4.0), None);
	let filled =
		shape(Kind::Geo(Geo { fill: Some(Color::default()), ..geo(Form::Rect, 100.0, 100.0) }));
	assert_eq!(hit(&filled, DVec2::new(50.0, 50.0), 4.0), Some(Hit::Inside));
	let labelled = shape(Kind::Geo(Geo {
		label: Label { text: "x".into(), ..Label::default() },
		..geo(Form::Ellipse, 100.0, 100.0)
	}));
	assert_eq!(hit(&labelled, DVec2::new(50.0, 50.0), 4.0), Some(Hit::Inside));
	// the ellipse's corner is outside it
	assert_eq!(hit(&labelled, DVec2::new(8.0, 8.0), 1.0), None);
	assert_eq!(hit(&shape(Kind::Text(text())), DVec2::new(50.0, 20.0), 1.0), Some(Hit::Inside));
	assert_eq!(hit(&shape(Kind::Image(image())), DVec2::new(40.0, 30.0), 1.0), Some(Hit::Inside));
	assert_eq!(hit(&shape(Kind::Group), DVec2::ZERO, 10.0), None);

	let line = shape(Kind::Line(Line {
		start:     DVec2::ZERO,
		end:       DVec2::new(100.0, 0.0),
		stroke:    Stroke::default(),
		heads:     Heads::default(),
		waypoints: Vec::new(),
		spline:    false,
	}));
	assert_eq!(hit(&line, DVec2::new(50.0, 3.0), 2.0), Some(Hit::Edge));
	assert_eq!(hit(&line, DVec2::new(50.0, 3.1), 2.0), None);

	// a big filled head hits inside its triangle
	let mut a = arrow(Route::Straight, DVec2::new(100.0, 0.0));
	a.heads.size = Some(60.0);
	let s = shape(Kind::Arrow(a.clone()));
	assert_eq!(hit(&s, DVec2::new(60.0, 15.0), 0.5), Some(Hit::Edge));
	// labels hit inside their chip
	a.heads.size = None;
	a.label = "label".into();
	let s = shape(Kind::Arrow(a.clone()));
	let c = arrow_label_at(&a);
	assert_eq!(hit(&s, c + DVec2::new(20.0, 8.0), 0.5), Some(Hit::Inside));
}

#[test]
fn ink_hits_its_centerline() {
	let s = shape(Kind::Ink(ink(Pen::Ink)));
	assert_eq!(hit(&s, DVec2::new(50.0, 6.0), 2.0), Some(Hit::Edge));
	assert_eq!(hit(&s, DVec2::new(50.0, 7.0), 2.0), None);
	let o = outline(&shape(Kind::Ink(ink(Pen::Highlighter))), Look::Sketch);
	assert_eq!(o.parts.len(), 1);
	assert!(matches!(o.parts[0].paint, Paint::Fill(_)));
	assert_eq!((o.alpha, o.blend), (0.38, Blend::Multiply));
	assert_eq!(outline(&s, Look::Clean).blend, Blend::Normal);
}

#[test]
fn touches_concave_lasso_and_containment() {
	// a "U" lasso whose notch holds the shape: bboxes overlap, geometry does not
	let lasso = [
		DVec2::new(0.0, 0.0),
		DVec2::new(30.0, 0.0),
		DVec2::new(30.0, 170.0),
		DVec2::new(170.0, 170.0),
		DVec2::new(170.0, 0.0),
		DVec2::new(200.0, 0.0),
		DVec2::new(200.0, 200.0),
		DVec2::new(0.0, 200.0),
	];
	let mut inner = shape(Kind::Geo(geo(Form::Rect, 40.0, 40.0)));
	let local = |s: &Shape, pts: &[DVec2]| -> Vec<DVec2> {
		let m = DAffine2::from_translation(DVec2::new(s.x, s.y)).inverse();
		pts.iter().map(|&p| m.transform_point2(p)).collect()
	};
	inner.x = 80.0;
	inner.y = 40.0;
	assert!(!touches(&inner, &local(&inner, &lasso)));
	// moved down into the lasso's band: crossing
	inner.y = 150.0;
	assert!(touches(&inner, &local(&inner, &lasso)));
	// wholly inside the lasso's base
	inner.x = 60.0;
	inner.y = 175.0;
	let small = Shape { kind: Kind::Geo(geo(Form::Rect, 10.0, 10.0)), ..inner };
	assert!(touches(&small, &local(&small, &lasso)));
	// a marquee inside a hollow rect touches nothing; inside a filled one it
	// does
	let marquee = DRect::new(40.0, 40.0, 10.0, 10.0).corners();
	let hollow = shape(Kind::Geo(geo(Form::Rect, 100.0, 100.0)));
	assert!(!touches(&hollow, &marquee));
	let filled =
		shape(Kind::Geo(Geo { fill: Some(Color::default()), ..geo(Form::Rect, 100.0, 100.0) }));
	assert!(touches(&filled, &marquee));
	// a marquee holding the whole shape touches it, one beside it does not
	assert!(touches(&hollow, &DRect::new(-10.0, -10.0, 120.0, 120.0).corners()));
	assert!(!touches(&hollow, &DRect::new(110.0, -10.0, 50.0, 120.0).corners()));
}

#[test]
fn enclosed_by_length_inside_a_concave_lasso() {
	// The same "U", local to shapes at the origin.
	let lasso = [
		DVec2::new(0.0, 0.0),
		DVec2::new(30.0, 0.0),
		DVec2::new(30.0, 170.0),
		DVec2::new(170.0, 170.0),
		DVec2::new(170.0, 0.0),
		DVec2::new(200.0, 0.0),
		DVec2::new(200.0, 200.0),
		DVec2::new(0.0, 200.0),
	];
	let line = |start: DVec2, end: DVec2| {
		let heads = Heads::default();
		shape(Kind::Line(Line {
			start,
			end,
			stroke: Stroke::default(),
			heads,
			waypoints: Vec::new(),
			spline: false,
		}))
	};
	// In the notch: inside the lasso's box, outside the lasso.
	assert!(!enclosed(&line(DVec2::new(60.0, 50.0), DVec2::new(140.0, 50.0)), &lasso));
	// In the base: wholly inside.
	assert!(enclosed(&line(DVec2::new(10.0, 185.0), DVec2::new(190.0, 185.0)), &lasso));
	assert!(enclosed(&line(DVec2::new(15.0, 50.0), DVec2::new(15.0, 50.0)), &lasso), "a dot");
	// Out past the left side: 140 of 180 inside (78%)…
	assert!(enclosed(&line(DVec2::new(-40.0, 185.0), DVec2::new(140.0, 185.0)), &lasso));
	// …and 100 of 180 (56%) is not most of it.
	assert!(!enclosed(&line(DVec2::new(-80.0, 185.0), DVec2::new(100.0, 185.0)), &lasso));
	// A lasso moved with its shape decides the same in page space.
	let at = DAffine2::from_angle_translation(0.7, DVec2::new(500.0, -300.0));
	let page: Vec<DVec2> = lasso.iter().map(|&p| at.transform_point2(p)).collect();
	let sk = Skeleton::new(&line(DVec2::new(-40.0, 185.0), DVec2::new(140.0, 185.0)));
	assert!(sk.transformed(&at).enclosed(&flatten::Region::new(page)));
	assert!(!enclosed(&shape(Kind::Group), &lasso), "nothing to hold");
}

#[test]
fn eraser_crossing() {
	let line = shape(Kind::Line(Line {
		start:     DVec2::ZERO,
		end:       DVec2::new(100.0, 0.0),
		stroke:    Stroke::default(),
		heads:     Heads::default(),
		waypoints: Vec::new(),
		spline:    false,
	}));
	assert!(crossed(&line, DVec2::new(50.0, -20.0), DVec2::new(50.0, 20.0), 0.0));
	assert!(crossed(&line, DVec2::new(0.0, 5.0), DVec2::new(100.0, 5.0), 4.0));
	assert!(!crossed(&line, DVec2::new(0.0, 5.0), DVec2::new(100.0, 5.0), 3.9));
	let hollow = shape(Kind::Geo(geo(Form::Rect, 100.0, 100.0)));
	assert!(!crossed(&hollow, DVec2::new(40.0, 40.0), DVec2::new(60.0, 60.0), 2.0));
}

#[test]
fn text_boxes() {
	let r = text_box(&shape(Kind::Geo(geo(Form::Rect, 200.0, 100.0)))).unwrap();
	assert_eq!(r, DRect::new(8.0, 8.0, 184.0, 84.0));
	assert_eq!(
		text_box(&shape(Kind::Geo(geo(Form::Rect, 20.0, 20.0)))).unwrap(),
		DRect::new(4.0, 4.0, 12.0, 12.0)
	);
	assert_eq!(
		text_box(&shape(Kind::Geo(geo(Form::Triangle, 400.0, 400.0)))).unwrap(),
		DRect::new(12.0, 12.0, 376.0, 376.0)
	);
	assert_eq!(text_box(&shape(Kind::Text(text()))).unwrap(), DRect::new(0.0, 0.0, 100.0, 40.0));
	assert_eq!(text_box(&shape(Kind::Image(image()))), None);
}

#[test]
fn binding_rules() {
	assert!(can_bind(&shape(Kind::Geo(geo(Form::Rect, 1.0, 1.0)))));
	assert!(can_bind(&shape(Kind::Image(image()))));
	assert!(!can_bind(&shape(Kind::Text(text()))), "old bug B8");
	assert!(!can_bind(&shape(Kind::Arrow(arrow(Route::Straight, DVec2::X)))));
	assert!(!can_bind(&shape(Kind::Group)));

	// 200×100: zone = max(4, min(15, 16)) = 15 page units at zoom 1
	let t = shape(Kind::Geo(geo(Form::Rect, 200.0, 100.0)));
	let center = DVec2::splat(0.5);
	assert_eq!(anchor_at(&t, DVec2::new(115.0, 50.0), 1.0), center);
	let anchor = anchor_at(&t, DVec2::new(115.1, 50.0), 1.0);
	assert!((anchor - DVec2::new(0.5755, 0.5)).length() < 1e-12);
	// zoomed out the zone grows in page units
	assert_eq!(anchor_at(&t, DVec2::new(125.0, 50.0), 0.5), center);
	// tiny shapes keep a 4-unit zone
	let tiny = shape(Kind::Geo(geo(Form::Rect, 10.0, 10.0)));
	assert_eq!(anchor_at(&tiny, DVec2::new(9.0, 5.0), 1.0), center);
}

#[test]
fn bind_points_per_form() {
	let imprecise = Bind { target: Id(1), anchor: DVec2::splat(0.5), precise: false };
	let at = |form, toward| {
		bind_point(&shape(Kind::Geo(geo(form, 200.0, 100.0))), &imprecise, toward, 0.0)
	};
	let close = |a: DVec2, b: DVec2| (a - b).length() < 0.2;
	assert!(close(at(Form::Rect, DVec2::new(1000.0, 50.0)), DVec2::new(200.0, 50.0)));
	assert!(close(at(Form::Rect, DVec2::new(300.0, 250.0)), DVec2::new(150.0, 100.0)));
	// ellipse along the diagonal: (100 + 100cos θ, 50 + 50 sin θ) with tan θ =
	// 2·(dy/dx)
	let e = at(Form::Ellipse, DVec2::new(200.0, 100.0));
	let s = std::f64::consts::FRAC_1_SQRT_2;
	assert!(close(e, DVec2::new(100.0 + 100.0 * s, 50.0 + 50.0 * s)), "{e}");
	// diamond: the edge between (200,50) and (100,100) along the diagonal
	assert!(close(at(Form::Diamond, DVec2::new(1100.0, 550.0)), DVec2::new(150.0, 75.0)));
	// triangle base and slanted side
	assert!(close(at(Form::Triangle, DVec2::new(100.0, 900.0)), DVec2::new(100.0, 100.0)));
	assert!(close(at(Form::Triangle, DVec2::new(100.0, -900.0)), DVec2::new(100.0, 0.0)));
	let poly = shape(Kind::Polygon(Polygon {
		points:     vec![
			DVec2::new(50.0, 0.0),
			DVec2::new(100.0, 50.0),
			DVec2::new(50.0, 100.0),
			DVec2::new(0.0, 50.0),
		],
		stroke:     Stroke::default(),
		fill:       None,
		label:      Label::default(),
		fill_style: Default::default(),
		grown:      DVec2::ZERO,
	}));
	let corner = bind_point(&poly, &imprecise, DVec2::new(900.0, 900.0), 0.0);
	assert!(close(corner, DVec2::splat(75.0)));
	// precise ends sit on their anchor
	let precise = Bind { target: Id(1), anchor: DVec2::new(0.25, 1.0), precise: true };
	assert_eq!(
		bind_point(&shape(Kind::Geo(geo(Form::Rect, 200.0, 100.0))), &precise, DVec2::ZERO, 6.0),
		DVec2::new(50.0, 100.0),
		"no gap for a pinned end"
	);
	// flipped boxes anchor in their normalized frame
	let flipped = shape(Kind::Geo(geo(Form::Rect, -200.0, 100.0)));
	assert_eq!(bind_point(&flipped, &precise, DVec2::ZERO, 0.0), DVec2::new(-150.0, 100.0));
}

#[test]
fn bound_ends_keep_a_gap_off_the_outline() {
	let rect = shape(Kind::Geo(geo(Form::Rect, 200.0, 100.0)));
	let imprecise = Bind { target: Id(1), anchor: DVec2::splat(0.5), precise: false };
	let gap = bind_gap(&rect, 2.0);
	let border = f64::from(Stroke::default().width);
	assert!((gap - (4.0 + f64::midpoint(border, 2.0))).abs() < 1e-9, "air beyond both half strokes");
	let at = bind_point(&rect, &imprecise, DVec2::new(1000.0, 50.0), gap);
	assert!((at - DVec2::new(200.0 + gap, 50.0)).length() < 1e-9, "{at}");
	// The other end close by: never more than half the way to it.
	let near = bind_point(&rect, &imprecise, DVec2::new(204.0, 50.0), gap);
	assert!((near - DVec2::new(202.0, 50.0)).length() < 1e-9, "{near}");
}

#[test]
fn bind_point_on_a_rotated_target() {
	let mut target = shape(Kind::Geo(geo(Form::Rect, 200.0, 100.0)));
	target.x = 300.0;
	target.y = 300.0;
	target.rotation = std::f64::consts::FRAC_PI_2;
	let to_page = DAffine2::from_translation(DVec2::new(target.x, target.y))
		* DAffine2::from_angle(target.rotation);
	// the arrow's other end, far "right" of the page-space center
	let center = to_page.transform_point2(DVec2::new(100.0, 50.0));
	let toward = to_page
		.inverse()
		.transform_point2(center + DVec2::new(1000.0, 0.0));
	let bind = Bind { target: target.id, anchor: DVec2::splat(0.5), precise: false };
	let page = to_page.transform_point2(bind_point(&target, &bind, toward, 0.0));
	// rotated a quarter turn the box's height (100) spans x: the rim is 50 right
	assert!((page - (center + DVec2::new(50.0, 0.0))).length() < 1e-6, "{page} vs {center}");
}

/// `form` labelled `text`, `w`×`h`.
fn labelled(form: Form, w: f64, h: f64, text: &str) -> Shape {
	let label = Label::new(text.into(), TextStyle::default());
	shape(Kind::Geo(Geo { label, ..geo(form, w, h) }))
}

/// A label that needs `area / w` units of height at wrap width `w`
/// (wrapped text gets taller as its box narrows).
fn needs(area: f64) -> impl FnMut(f64) -> f64 {
	move |w| area / w.max(1.0)
}

/// How far the label box is from holding what `need` asks at its width.
fn shortfall(s: &Shape, need: &mut dyn FnMut(f64) -> f64) -> f64 {
	let b = text_box(s).unwrap();
	need(b.w) - b.h
}

#[test]
fn a_label_grows_its_box_down_instead_of_shrinking() {
	let mut s = labelled(Form::Rect, 160.0, 100.0, "a long label");
	assert!(fit_label(&mut s, &mut |_| 300.0));
	let Kind::Geo(g) = &s.kind else {
		unreachable!()
	};
	assert_eq!((s.x, s.y, g.w), (0.0, 0.0, 160.0), "the top-left and width stay");
	let b = text_box(&s).unwrap();
	assert!(b.h >= 300.0 - 0.01 && b.h < 301.0, "just tall enough: {b:?}");
	assert!(!fit_label(&mut s, &mut |_| 300.0), "a fitting label changes nothing");
	let Kind::Geo(g) = &s.kind else {
		unreachable!()
	};
	assert!(g.grown.y > 0.0 && g.grown.x == 0.0, "the growth is kept: {:?}", g.grown);
}

#[test]
fn a_shorter_label_shrinks_its_shape_back_exactly_to_the_size_it_was_given() {
	let polygon = || {
		let points =
			vec![DVec2::ZERO, DVec2::new(120.0, 0.0), DVec2::new(120.0, 90.0), DVec2::new(0.0, 90.0)];
		let label = Label::new("x".into(), TextStyle::default());
		shape(Kind::Polygon(Polygon {
			points,
			stroke: Stroke::default(),
			fill: None,
			label,
			fill_style: Default::default(),
			grown: DVec2::ZERO,
		}))
	};
	let rotated =
		Shape { rotation: 0.7, x: 30.0, y: -20.0, ..labelled(Form::Rect, 160.0, 100.0, "t") };
	let cases = [
		labelled(Form::Rect, 160.0, 100.0, "t"),
		labelled(Form::Note, 200.0, 200.0, "t"),
		labelled(Form::Ellipse, 160.0, 152.0, "t"),
		labelled(Form::Star, -150.0, 140.0, "t"),
		labelled(Form::Rect, -120.0, -90.0, "t"),
		rotated,
		polygon(),
	];
	for base in cases {
		let mut s = base.clone();
		assert!(fit_label(&mut s, &mut needs(60_000.0)), "{:?} grows", base.kind);
		assert!(fit_label(&mut s, &mut needs(90_000.0)), "{:?} grows on", base.kind);
		assert!(shortfall(&s, &mut needs(90_000.0)) <= 0.01);
		// Shorter, then one line: back to where it was given, to the bit.
		assert!(fit_label(&mut s, &mut needs(30_000.0)), "{:?} shrinks", base.kind);
		assert!(fit_label(&mut s, &mut |_| 1.0), "{:?} shrinks back", base.kind);
		let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
		let (f, g) = (frame(&s), frame(&base));
		assert!(
			near(s.x, base.x) && near(s.y, base.y) && near(f.w, g.w) && near(f.h, g.h),
			"{:?} is its base again: {f:?}",
			base.kind
		);
		match &s.kind {
			Kind::Geo(g) => assert_eq!(g.grown, DVec2::ZERO),
			Kind::Polygon(p) => assert_eq!(p.grown, DVec2::ZERO),
			_ => unreachable!(),
		}
	}
	// Emptied, a grown box goes back to its base too.
	let mut s = labelled(Form::Rect, 160.0, 100.0, "t");
	fit_label(&mut s, &mut |_| 300.0);
	let Kind::Geo(g) = &mut s.kind else {
		unreachable!()
	};
	g.label.text.clear();
	assert!(fit_label(&mut s, &mut |_| 300.0));
	let Kind::Geo(g) = &s.kind else {
		unreachable!()
	};
	assert_eq!((g.w, g.h, g.grown), (160.0, 100.0, DVec2::ZERO));
}

#[test]
fn every_closed_form_and_polygons_grow_until_their_label_fits() {
	for form in Form::ALL.into_iter().filter(|f| !f.is_open()) {
		for (w, h) in [(160.0, 100.0), (60.0, 300.0), (-120.0, -90.0)] {
			let mut s = labelled(form, w, h, "label");
			fit_label(&mut s, &mut needs(40_000.0));
			let short = shortfall(&s, &mut needs(40_000.0));
			assert!(short <= 0.01, "{form:?} {w}×{h} short by {short}");
			let f = frame(&s);
			assert!(f.h < 10_000.0, "{form:?} {w}×{h} grew too far: {f:?}");
		}
	}
	// Wide enough for its label at every height: it only deepens.
	let points = vec![
		DVec2::ZERO,
		DVec2::new(100.0, 0.0),
		DVec2::new(100.0, 80.0),
		DVec2::new(50.0, 100.0),
		DVec2::new(0.0, 80.0),
	];
	let label = Label::new("x".into(), TextStyle::default());
	let mut s = shape(Kind::Polygon(Polygon {
		points,
		stroke: Stroke::default(),
		fill: None,
		label,
		fill_style: Default::default(),
		grown: DVec2::ZERO,
	}));
	assert!(fit_label(&mut s, &mut |_| 200.0));
	let Kind::Polygon(p) = &s.kind else {
		unreachable!()
	};
	assert_eq!(p.points[0], DVec2::ZERO, "it stretches from its top");
	assert_eq!(p.points[1], DVec2::new(100.0, 0.0));
	assert!(text_box(&s).unwrap().h >= 200.0 - 0.01);
}

#[test]
fn a_mirrored_or_turned_box_grows_toward_its_drawn_bottom() {
	let mut s = Shape { x: 50.0, y: 50.0, ..labelled(Form::Rect, 100.0, -80.0, "up") };
	let top = |s: &Shape| {
		let Kind::Geo(g) = &s.kind else {
			unreachable!()
		};
		s.y + g.h.min(0.0)
	};
	let before = top(&s);
	assert!(fit_label(&mut s, &mut |_| 150.0));
	let Kind::Geo(g) = &s.kind else {
		unreachable!()
	};
	assert!(g.h < -80.0, "still mirrored: {}", g.h);
	assert!((top(&s) - before).abs() < 1e-9, "the drawn top stays");

	// A quarter turn clockwise: local down is page left, so the origin
	// (local top-left) stays and nothing else moves it.
	let mut s =
		Shape { rotation: std::f64::consts::FRAC_PI_2, ..labelled(Form::Rect, 100.0, 50.0, "t") };
	assert!(fit_label(&mut s, &mut |_| 150.0));
	assert_eq!((s.x, s.y), (0.0, 0.0));
}

#[test]
fn a_tiny_box_widens_to_hold_a_couple_of_letters() {
	let mut s = labelled(Form::Rect, 10.0, 10.0, "a");
	assert!(fit_label(&mut s, &mut |_| 21.6));
	let b = text_box(&s).unwrap();
	assert!(b.w >= 36.0 - 0.01 && b.h >= 21.6 - 0.01, "{b:?}");
}

#[test]
fn unlabelled_shapes_and_open_forms_never_grow() {
	for mut s in [
		labelled(Form::Rect, 10.0, 10.0, "  "),
		labelled(Form::Brace, 10.0, 10.0, "text"),
		shape(Kind::Text(Text {
			text:     "t".into(),
			w:        10.0,
			h:        10.0,
			style:    TextStyle::default(),
			autosize: false,
			bold:     BoldSpans::NONE,
		})),
	] {
		let before = s.clone();
		assert!(!fit_label(&mut s, &mut |_| 500.0));
		assert_eq!(s, before);
	}
}

#[test]
fn a_sketched_box_keeps_its_hand_when_resized() {
	let first = |w: f64| {
		let s = shape(Kind::Geo(geo(Form::Rect, w, 100.0)));
		let stroke = outline(&s, Look::Sketch).parts.pop().expect("the outline");
		match stroke.path.els[0] {
			El::Move(p) => p,
			ref other => panic!("starts with a move, got {other:?}"),
		}
	};
	// The pass starts at the top-left corner, jittered the same way at any
	// width (the jitter is capped below a tenth of these edges).
	assert_eq!(first(100.0), first(140.0));
}

#[test]
fn round_and_pointed_forms_keep_their_proportion_as_their_label_grows() {
	for form in [Form::Star, Form::Ellipse, Form::Diamond, Form::Triangle, Form::Hexagon] {
		let mut s = labelled(form, 160.0, 152.0, "a label longer than the box");
		assert!(fit_label(&mut s, &mut needs(30_000.0)), "{form:?}");
		let Kind::Geo(g) = &s.kind else {
			unreachable!()
		};
		assert!((g.w / g.h - 160.0 / 152.0).abs() < 1e-9, "{form:?} keeps 160:152: {}×{}", g.w, g.h);
		assert!(g.w > 160.0, "{form:?} grew");
		assert!(
			(s.x + g.w * 0.5 - 80.0).abs() < 1e-9 && s.y == 0.0,
			"{form:?} the top's middle stays"
		);
		assert!(shortfall(&s, &mut needs(30_000.0)) <= 0.01, "{form:?}");
	}
}

#[test]
fn a_polygon_label_keeps_inside_its_slanted_sides() {
	let poly = |points: Vec<DVec2>| {
		shape(Kind::Polygon(Polygon {
			points,
			stroke: Stroke::default(),
			fill: None,
			label: Label::default(),
			fill_style: Default::default(),
			grown: DVec2::ZERO,
		}))
	};
	let square = poly(vec![
		DVec2::ZERO,
		DVec2::new(100.0, 0.0),
		DVec2::new(100.0, 100.0),
		DVec2::new(0.0, 100.0),
	]);
	assert_eq!(text_box(&square), Some(DRect::new(8.0, 8.0, 84.0, 84.0)), "a square: its frame");
	// Narrowing toward the bottom: 200 wide at the top, 100 at the bottom.
	let funnel = poly(vec![
		DVec2::ZERO,
		DVec2::new(200.0, 0.0),
		DVec2::new(150.0, 100.0),
		DVec2::new(50.0, 100.0),
	]);
	let b = text_box(&funnel).unwrap();
	assert!((b.x - (37.5 + 8.0)).abs() < 1e-9 && (b.w - (125.0 - 16.0)).abs() < 1e-9, "{b:?}");
	assert_eq!((b.y, b.h), (8.0, 84.0));
}

fn line(points: &[DVec2], spline: bool) -> Line {
	let n = points.len();
	Line {
		start: points[0],
		end: points[n - 1],
		waypoints: points[1..n - 1].to_vec(),
		spline,
		stroke: Stroke::default(),
		heads: Heads::default(),
	}
}

#[test]
fn a_spline_runs_through_every_point() {
	let points =
		[DVec2::ZERO, DVec2::new(60.0, -40.0), DVec2::new(120.0, 30.0), DVec2::new(200.0, 0.0)];
	let smooth = line(&points, true);
	let curve = flatten::flatten(&line_path(&smooth), 0.05).remove(0);
	for p in points {
		assert!(curve.distance(p) < 1e-6, "{p} is off the spline");
	}
	// Between its points it bows off the straight run through them.
	let straight = flatten::flatten(&line_path(&line(&points, false)), 0.05).remove(0);
	assert!(
		line_midpoints(&smooth)
			.iter()
			.any(|&m| straight.distance(m) > 1.0)
	);
	// Every add handle sits on the curve.
	for m in line_midpoints(&smooth) {
		assert!(curve.distance(m) < 0.1, "{m} is off the spline");
	}
	// Two points make a straight line either way.
	let two = [DVec2::ZERO, DVec2::new(100.0, 40.0)];
	assert_eq!(line_path(&line(&two, true)), line_path(&line(&two, false)));
}

#[test]
fn a_line_through_points_hits_frames_and_heads_its_later_segments() {
	let points = [DVec2::ZERO, DVec2::new(100.0, 0.0), DVec2::new(100.0, 100.0)];
	let mut l = line(&points, false);
	let s = shape(Kind::Line(l.clone()));
	assert_eq!(hit(&s, DVec2::new(102.0, 60.0), 2.0), Some(Hit::Edge));
	assert_eq!(hit(&s, DVec2::new(50.0, 50.0), 2.0), None, "the chord is no part of it");
	assert_eq!(frame(&s), DRect::new(0.0, 0.0, 100.0, 100.0));
	// The end head points down the last segment, not along the chord.
	l.heads.end = Head::Filled;
	let headed = shape(Kind::Line(l));
	assert_eq!(hit(&headed, DVec2::new(102.5, 94.0), 0.5), Some(Hit::Edge));
	assert_eq!(hit(&s, DVec2::new(102.5, 94.0), 0.5), None);
}

#[test]
fn an_arrow_label_sits_at_its_share_of_every_route() {
	for route in [Route::Straight, Route::Curve, Route::Elbow] {
		let mut a = arrow(route, DVec2::new(300.0, 120.0));
		a.label = "go".into();
		a.label_at = 0.3;
		let route_line = arrow::route_line(&a);
		let want = route_line.at_length(route_line.length() * 0.3);
		assert!((arrow_label_at(&a) - want).length() < 1e-9, "{route:?}");
		assert!((label_along(&a, want, 1.0) - 0.3).abs() < 1e-6, "{route:?}");
		assert_eq!(label_along(&a, want, 1e6), 0.5, "{route:?}: near enough, the middle");
	}
	// A bare end lets the label reach it; a headed one keeps it clear.
	let mut a = arrow(Route::Straight, DVec2::new(200.0, 0.0));
	a.label = "label".into();
	a.label_at = 0.0;
	assert_eq!(arrow_label_at(&a), DVec2::ZERO);
	a.label_at = 1.0;
	assert!(label_box(&a).expect("labelled").max().x < 200.0 - 8.0);
	// Too short for the chip to clear its head, it keeps to the middle.
	let mut short = arrow(Route::Straight, DVec2::new(30.0, 0.0));
	short.label = "a long label".into();
	short.label_at = 0.9;
	assert_eq!(arrow_label_at(&short), DVec2::new(15.0, 0.0));
}

/// A pen stroke around the 100-unit square from the origin, ending 6 below
/// where it began, closed when `closed`, with `fill`.
fn ink_loop(closed: bool, fill: Option<Color>) -> Ink {
	let corners = [(0.0, 0.0), (100.0, 0.0), (100.0, 100.0), (0.0, 100.0), (0.0, 6.0)];
	let points = corners
		.array_windows()
		.flat_map(|&[a, b]| {
			let (a, b) = (DVec2::from(a), DVec2::from(b));
			(0..10).map(move |i| a.lerp(b, f64::from(i) / 10.0))
		})
		.chain([DVec2::new(0.0, 6.0)])
		.map(|p| InkPoint { x: p.x as f32, y: p.y as f32, pressure: 0.5 })
		.collect();
	Ink { points, closed, fill, ..ink(Pen::Ink) }
}

#[test]
fn a_filled_loop_hits_inside_but_is_erased_by_its_stroke() {
	let mid = DVec2::new(50.0, 50.0);
	let filled = shape(Kind::Ink(ink_loop(true, Some(Color::default()))));
	assert_eq!(hit(&filled, mid, 1.0), Some(Hit::Inside));
	assert_eq!(hit(&filled, DVec2::new(0.0, 3.0), 1.0), Some(Hit::Edge), "the seam is stroke");
	assert_eq!(hit(&shape(Kind::Ink(ink_loop(true, None))), mid, 1.0), None, "hollow");
	let open = shape(Kind::Ink(ink_loop(false, Some(Color::default()))));
	assert_eq!(hit(&open, mid, 1.0), None, "an open stroke has no inside");
	assert!(!crossed(&filled, DVec2::new(40.0, 40.0), DVec2::new(60.0, 60.0), 2.0));
	assert!(crossed(&filled, DVec2::new(90.0, 50.0), DVec2::new(110.0, 50.0), 2.0));
	let loop_ink = ink_loop(true, Some(Color::default()));
	assert_eq!(outline(&filled, Look::Clean).parts.len(), 2, "the fill under the stroke");
	let marker = shape(Kind::Ink(Ink { pen: Pen::Highlighter, ..loop_ink }));
	assert_eq!(outline(&marker, Look::Clean).parts.len(), 1, "the highlighter never fills");
}

#[test]
fn hatching_lies_inside_on_lines_shared_by_every_shape() {
	let square = |lo: f64, hi: f64, back: bool| {
		let mut p = [DVec2::new(lo, lo), DVec2::new(hi, lo), DVec2::new(hi, hi), DVec2::new(lo, hi)];
		if back {
			p.reverse();
		}
		Path::polyline(&p, true)
	};
	// A ring: the hole winds back, so nonzero leaves it clear.
	let mut ring = square(0.0, 100.0, false);
	ring.els.extend(square(30.0, 70.0, true).els);
	let lines = hatch(&ring);
	let mut length = 0.0;
	for pair in lines.els.chunks(2) {
		let [El::Move(a), El::Line(b)] = *pair else {
			panic!("move/line pairs: {pair:?}")
		};
		let k = (a.x + a.y) / (HATCH_GAP * std::f64::consts::SQRT_2);
		assert!((k - k.round()).abs() < 1e-9, "on a shared line: {a}");
		assert!(((a.x + a.y) - (b.x + b.y)).abs() < 1e-9, "along it: {a} {b}");
		let m = a.midpoint(b);
		let in_hole = (30.0..70.0).contains(&m.x) && (30.0..70.0).contains(&m.y);
		assert!(!in_hole && m.min_element() >= 0.0 && m.max_element() <= 100.0, "{a} {b}");
		length += a.distance(b);
	}
	// Lines a gap apart cover the area once.
	let area = 100.0 * 100.0 - 40.0 * 40.0;
	assert!((length * HATCH_GAP / area - 1.0).abs() < 0.05, "{length}");
}
