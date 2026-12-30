//! Adversarial documents: records with extreme (finite in JSON) values that
//! decode must load, lay out, render-prepare, export and round-trip without
//! panics, in bounded time.

use std::{
	path::Path,
	sync::Arc,
	time::{Duration, Instant},
};

use serde_json::{Value, json};
use stencil_canvas::{
	doc::Doc,
	export::{self, Options},
	geom, ink,
	model::{
		Arrow, BoldSpans, Change, Color, Easing, Form, Geo, Heads, Id, Ids, Image, Ink, InkPoint,
		Kind, Label, Line, Look, Op, Pen, Polygon, Pressure, Route, Shape, Snapshot, Stroke,
		Terminal, Text, TextStyle, ZIndex, sanitize,
	},
	text,
};
use stencil_math::DVec2;
use stencil_text::FontSystem;
use stencil_thread::{Builder, Qos};

/// Points in the adversarial ink stroke.
const INK_POINTS: usize = 1_000_000;
/// Groups nested in a chain.
const NESTING: usize = 10_000;
const NESTED_ROOT: usize = 1_000;

/// Runs `f` on its own thread, failing when it takes more than `secs`.
fn within<T: Send + 'static>(secs: u64, f: impl FnOnce() -> T + Send + 'static) -> T {
	let deadline = Instant::now() + Duration::from_secs(secs);
	let handle = Builder::new("canvas-robustness", Qos::User)
		.stack_size(8 << 20)
		.spawn(f)
		.expect("test thread spawns");
	while !handle.is_finished() {
		assert!(Instant::now() < deadline, "did not finish within {secs} s");
		std::thread::sleep(Duration::from_millis(5));
	}
	match handle.join() {
		Ok(value) => value,
		Err(panic) => std::panic::resume_unwind(panic),
	}
}

/// A font system with the faces the canvas lays text out in.
fn fonts() -> FontSystem {
	let dir = Path::new("../text/tests/fixtures");
	let mut fonts = FontSystem::new();
	for (family, file, weight) in [
		("Geist", "GeistVariable.ttf", (100.0, 900.0)),
		("Ioskeley Mono Term", "IoskeleyMonoTerm-Regular.ttf", (400.0, 400.0)),
		("Excalifont", "Excalifont-Regular.ttf", (400.0, 400.0)),
	] {
		fonts
			.add_face(family, &dir.join(file), weight, false)
			.expect("font parses");
	}
	fonts
}

fn shape(id: u64, kind: Kind) -> Shape {
	Shape::new(Id(id), ZIndex::first(), kind)
}

fn stroke() -> Stroke {
	Stroke { color: Color::default(), ..Stroke::default() }
}

fn label(text: &str) -> Label {
	Label::new(text.into(), TextStyle::default())
}

fn geo(w: f64, h: f64, text: &str) -> Kind {
	Kind::Geo(Geo {
		form: Form::Rect,
		w,
		h,
		stroke: stroke(),
		fill: Some(Color::default()),
		label: label(text),
		fill_style: Default::default(),
		grown: DVec2::ZERO,
	})
}

/// `shape` as JSON with `edit` applied: where values beyond the model's
/// ranges (or `f32`'s) go in.
fn edited(shape: &Shape, edit: impl FnOnce(&mut Value)) -> String {
	let mut value = serde_json::to_value(shape).unwrap();
	edit(&mut value);
	value.to_string()
}

/// A snapshot's JSON holding every adversarial record, in the sketch look
/// (hachure fills).
fn adversarial(ink_points: usize, waypoints: i32, nesting: usize) -> Vec<u8> {
	let mut parts = Vec::new();
	// A page-sized filled box with a huge stroke and a huge label.
	parts.push(edited(&shape(1, geo(1.0, 1.0, "huge")), |v| {
		v["x"] = json!(-1e20);
		v["y"] = json!(-1e20);
		v["props"]["w"] = json!(2e20);
		v["props"]["h"] = json!(2e20);
		v["props"]["stroke"]["width"] = json!(1e300);
		v["props"]["label"]["style"]["size"] = json!(1e10);
	}));
	// A label whose font never fits by one-unit steps.
	parts.push(edited(&shape(2, geo(100.0, 1.0, "label")), |v| {
		v["props"]["h"] = json!(1e10);
		v["props"]["label"]["style"]["size"] = json!(1e10);
	}));
	parts.push(edited(
		&shape(
			3,
			Kind::Text(Text {
				text:     "a\tb huge".into(),
				w:        1.0,
				h:        1.0,
				style:    TextStyle::default(),
				autosize: false,
				bold:     BoldSpans::NONE,
			}),
		),
		|v| {
			v["props"]["w"] = json!(1e300);
			v["props"]["h"] = json!(1e300);
			v["props"]["style"]["size"] = json!(1e30);
		},
	));
	parts.push(edited(
		&shape(
			4,
			Kind::Line(Line {
				start:     DVec2::ZERO,
				end:       DVec2::ONE,
				stroke:    stroke(),
				heads:     Heads { size: Some(1.0), ..Heads::default() },
				waypoints: Vec::new(),
				spline:    false,
			}),
		),
		|v| {
			v["props"]["start"] = json!([-1e300, 1e300]);
			v["props"]["heads"]["size"] = json!(1e300);
			v["props"]["stroke"]["width"] = json!(1e300);
		},
	));
	let waypoints = (0..waypoints)
		.map(|k| DVec2::new(f64::from(k) * 1e15, -f64::from(k) * 1e15))
		.collect();
	parts.push(edited(
		&shape(
			5,
			Kind::Arrow(Arrow {
				start: Terminal { point: DVec2::ZERO, bind: None },
				end: Terminal { point: DVec2::splat(1e18), bind: None },
				route: Route::Curve,
				bend: Some(DVec2::splat(-1e18)),
				waypoints,
				stroke: stroke(),
				heads: Heads::default(),
				label: "far".into(),
				label_at: 0.5,
			}),
		),
		|_| {},
	));
	parts.push(edited(
		&shape(
			6,
			Kind::Polygon(Polygon {
				points:     vec![DVec2::ZERO, DVec2::new(1e20, 0.0), DVec2::new(0.0, 1e20)],
				stroke:     stroke(),
				fill:       Some(Color::default()),
				label:      label("tri"),
				fill_style: Default::default(),
				grown:      DVec2::ZERO,
			}),
		),
		|_| {},
	));
	parts.push(edited(
		&shape(
			7,
			Kind::Image(Image {
				asset: stencil_canvas::model::AssetId(9),
				w:     1e20,
				h:     1e20,
				crop:  None,
			}),
		),
		|_| {},
	));
	// An ink stroke with its size beyond f32.
	let points: Arc<[InkPoint]> = (0..ink_points)
		.map(|k| InkPoint { x: (k % 1000) as f32, y: (k / 1000) as f32, pressure: 0.5 })
		.collect();
	let stroke_shape = shape(
		8,
		Kind::Ink(Ink {
			pen: Pen::Ink,
			color: Color::default(),
			size: 4.0,
			points,
			pressure: Pressure::Real,
			thinning: 0.5,
			smoothing: 0.5,
			streamline: 0.5,
			easing: Easing::Pen,
			nib: None,
			closed: false,
			fill: None,
			fill_style: Default::default(),
		}),
	);
	parts.push(serde_json::to_string(&stroke_shape).unwrap().replacen(
		"\"size\":4.0",
		"\"size\":1e300",
		1,
	));
	parts.extend(nested_groups(nesting));
	snapshot_json(&parts)
}

fn nested_groups(depth: usize) -> impl Iterator<Item = String> {
	(0..=depth).map(move |k| {
		let id = (NESTED_ROOT + k) as u64;
		let kind = if k == depth {
			geo(10.0, 10.0, "deep")
		} else {
			Kind::Group
		};
		let mut record = shape(id, kind);
		if k < depth {
			record.x = 1.0;
		}
		record.parent = (k > 0).then(|| Id(id - 1));
		serde_json::to_string(&record).unwrap()
	})
}

fn snapshot_json(parts: &[String]) -> Vec<u8> {
	format!(
		r#"{{"format":1,"meta":{{"look":"sketch"}},"shapes":[{}],"assets":[]}}"#,
		parts.join(",")
	)
	.into_bytes()
}

#[test]
fn adversarial_snapshots_decode_into_the_documented_ranges() {
	let snapshot = within(30, || {
		Snapshot::from_json(&adversarial(INK_POINTS, 50_000, NESTING)).expect("decodes")
	});
	assert_eq!(snapshot.shapes.len(), 8 + NESTING + 1);
	let max_coord = sanitize::MAX_COORD;
	for shape in &snapshot.shapes {
		assert!(shape.x.abs() <= max_coord && shape.y.abs() <= max_coord, "{:?}", shape.id);
		match &shape.kind {
			Kind::Geo(g) => {
				assert!(g.w.abs() <= max_coord && g.h.abs() <= max_coord);
				assert!(g.stroke.width <= sanitize::MAX_WIDTH);
				assert!(g.label.style.size <= sanitize::MAX_FONT);
			},
			Kind::Line(l) => {
				assert!(l.start.abs().max_element() <= max_coord);
				assert!(l.heads.size.is_none_or(|s| s <= sanitize::MAX_WIDTH));
			},
			Kind::Arrow(a) => assert!(a.waypoints.len() <= sanitize::MAX_POINTS),
			Kind::Ink(i) => {
				assert!(i.points.len() <= sanitize::MAX_POINTS);
				assert!(i.size.is_finite() && i.size <= sanitize::MAX_WIDTH);
			},
			Kind::Text(t) => assert!(t.w <= max_coord && t.style.size <= sanitize::MAX_FONT),
			_ => {},
		}
	}
}

#[test]
fn adversarial_documents_load_render_prepare_and_round_trip() {
	within(50, || {
		let snapshot = Snapshot::from_json(&adversarial(1_024, 64, 128)).expect("decodes");
		let doc = Doc::new(snapshot);
		let mut fonts = fonts();
		for shape in doc.records().shapes() {
			for look in [Look::Clean, Look::Sketch] {
				let _ = geom::outline(shape, look);
			}
			assert!(doc.bounds(shape.id).w.is_finite(), "{:?}", shape.id);
			if let Kind::Ink(i) = &shape.kind {
				let _ = ink::outline(i);
			}
			if let (Kind::Geo(Geo { label, .. }), Some(area)) = (&shape.kind, geom::text_box(shape)) {
				let laid = text::fit(&mut fonts, label.styled(), Look::Sketch, area.w, area.h);
				assert!(laid.size.is_finite());
			}
		}
		let svg = export::svg(&doc, None, false, &Options::default(), &mut fonts).expect("exports");
		assert!(!svg.contains("NaN") && !svg.contains("inf"), "numbers stay finite");

		// The snapshot, a change and the portable file round-trip.
		let snapshot = doc.snapshot();
		assert_eq!(Snapshot::from_json(&snapshot.to_json()).unwrap(), snapshot);
		let change = Change { ops: snapshot.shapes.iter().cloned().map(Op::Put).collect() };
		assert_eq!(Change::from_json(&change.to_json()).unwrap(), change);
		let opened = export::open(&export::file(&doc), &mut Ids::new(1)).unwrap();
		assert_eq!(opened, snapshot);
	});
}
