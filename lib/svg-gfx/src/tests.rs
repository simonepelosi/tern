use stencil_gfx::RecordedCommand;

use super::*;

fn parsed(source: &str) -> Svg {
	Svg::new(Arc::new(Tree::from_str(source, &svg::Options::default()).unwrap()))
}

/// The commands `svg` draws into `rect`.
fn recorded(svg: &Svg, rect: Rect, tint: Option<&Paint>) -> Scene {
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	let tint = tint.map(|paint| Tint { paints: TintPaints::All(paint), strokes_only: false });
	svg.draw(&mut scene, rect, &Look { tint, ..Look::default() });
	scene
}

/// Whether `a` and `b` are one rect to within rounding.
fn close(a: Rect, b: Rect) -> bool {
	[a.x - b.x, a.y - b.y, a.w - b.w, a.h - b.h]
		.iter()
		.all(|d| d.abs() < 1e-3)
}

/// Asserts that `a` and `b` are the same commands on the same paths in
/// the same paints, their transforms and layer bounds equal to within
/// rounding.
fn assert_same(left: &Scene, right: &Scene) {
	let n = left.command_count();
	assert_eq!(n, right.command_count(), "{left:?}\n{right:?}");
	for i in 0..n {
		left.inspect_command(i, |a| {
			right.inspect_command(i, |b| {
				use RecordedCommand::*;

				let same = match (a, b) {
					(PushClip(a, ar), PushClip(b, br)) => a == b && ar == br,
					(PopClip, PopClip) | (PopLayer, PopLayer) => true,
					(PushLayer(a), PushLayer(b)) => {
						let mut moved = b.clone();
						moved.bounds = a.bounds;
						close(a.bounds, b.bounds) && *a == moved
					},
					(
						FillPath { path: ap, rule: ar, transform: at, paint: aw, edges: ae },
						FillPath { path: bp, rule: br, transform: bt, paint: bw, edges: be },
					) => {
						ap.segs() == bp.segs()
							&& ar == br
							&& at.abs_diff_eq(bt, 1e-3)
							&& aw == bw
							&& ae == be
					},
					(
						StrokePath { path: ap, stroke: ak, transform: at, paint: aw, edges: ae },
						StrokePath { path: bp, stroke: bk, transform: bt, paint: bw, edges: be },
					) => {
						ap.segs() == bp.segs()
							&& ak.key() == bk.key()
							&& at.abs_diff_eq(bt, 1e-3)
							&& aw == bw
							&& ae == be
					},
					(Deferred { source: a, transform: at }, Deferred { source: b, transform: bt }) => {
						Arc::ptr_eq(a, b) && at.abs_diff_eq(bt, 1e-3)
					},
					_ => false,
				};
				assert!(same, "{a:?}\n{b:?}");
			});
		});
	}
}

/// How many layers `svg` draws into its own canvas and the alphas of
/// its solid fills and strokes.
fn layers_and_alphas(svg: &Svg, tint: Option<&Paint>) -> (usize, Vec<f32>) {
	let scene = recorded(svg, Rect::new(0.0, 0.0, 16.0, 16.0), tint);
	let mut layers = 0;
	let mut alphas = Vec::new();
	for i in 0..scene.command_count() {
		scene.inspect_command(i, |command| match command {
			RecordedCommand::PushLayer(_) => layers += 1,
			RecordedCommand::FillPath { paint: Paint::Solid(c), .. }
			| RecordedCommand::StrokePath { paint: Paint::Solid(c), .. } => alphas.push(c.a()),
			_ => {},
		});
	}
	(layers, alphas)
}

#[test]
fn an_opacity_over_one_primitive_draws_in_its_alpha() {
	let tint = Paint::Solid(Rgba::new(0.2, 0.4, 0.6, 0.8));
	// Each drawing with its layers and its alphas, untinted and tinted.
	let cases = [
		// A translucent fill: no layer, and a tint takes its opacity.
		(r##"<path fill="#c70007" fill-opacity="0.5" d="M2 2h12v12H2z"/>"##, 0, vec![0.5], vec![0.4]),
		// A group opacity over one stroke goes into the stroke.
		(
			r##"<g opacity="0.5"><path fill="none" stroke="#c70007" stroke-opacity="0.5" d="M2 2h12v12"/></g>"##,
			0,
			vec![0.25],
			vec![0.2],
		),
		// As it does through a plain group.
		(
			r##"<g opacity="0.5"><g transform="translate(1 1)"><path fill="#c70007" d="M2 2h12v12H2z"/></g></g>"##,
			0,
			vec![0.5],
			vec![0.4],
		),
		// A fill and a stroke under one opacity overlap: the layer stays.
		(
			r##"<g opacity="0.5"><path fill="#c70007" stroke="#000" d="M2 2h12v12H2z"/></g>"##,
			1,
			vec![1.0, 1.0],
			vec![0.8, 0.8],
		),
	];
	for (body, layers, own, tinted) in cases {
		let mut svg = parsed(&format!(
			r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16">{body}</svg>"#
		));
		assert!(svg.flat.is_some(), "{body}");
		let list = [layers_and_alphas(&svg, None), layers_and_alphas(&svg, Some(&tint))];
		assert_eq!(list, [(layers, own), (layers, tinted)], "{body}");
		svg.flat = None;
		let tree = [layers_and_alphas(&svg, None), layers_and_alphas(&svg, Some(&tint))];
		assert_eq!(tree, list, "{body}");
	}
}

#[test]
fn a_plain_document_keeps_its_viewport_clip_and_fill() {
	let svg = parsed(
		r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16"><path d="M2 2h12v12H2z"/></svg>"#,
	);
	let rect = Rect::new(0.0, 0.0, 16.0, 16.0);
	let scene = recorded(&svg, rect, None);
	assert_eq!(scene.command_count(), 3);
	assert!(scene.inspect_command(0, |c| matches!(c, RecordedCommand::PushClip(r, _) if r == rect)));
	assert!(scene.inspect_command(1, |c| matches!(c, RecordedCommand::FillPath { .. })));
	assert!(scene.inspect_command(2, |c| matches!(c, RecordedCommand::PopClip)));
}

#[test]
fn a_native_blend_uses_an_existing_ancestor_layer() {
	for attrs in [r#"style="isolation:isolate""#, r#"opacity=".5""#] {
		let svg = parsed(&format!(
			r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">
				<g {attrs}><g transform="translate(1 1)">
					<rect width="8" height="8" style="mix-blend-mode:screen"/>
				</g></g>
			</svg>"#,
		));
		let (layers, _) = layers_and_alphas(&svg, None);
		assert_eq!(layers, 2, "{attrs}: only the ancestor and the blend need layers");
	}
}

#[test]
fn the_flat_list_draws_what_the_tree_draws() {
	// Nested transformed groups, one of them a layer; fills and strokes
	// in both paint orders, translucent, dashed and in a gradient; a
	// filtered group; a path off the canvas.
	let mut svg = parsed(
		r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><defs><linearGradient id="g"><stop offset="0" stop-color="#44cfff"/><stop offset="1" stop-color="#3b6cff"/></linearGradient><filter id="f"><feGaussianBlur stdDeviation="1"/></filter></defs><g transform="matrix(0.5 0 0 0.5 1 2)"><path fill-opacity="0.45" d="M2 2h12v12H2z"/><g transform="rotate(30 8 8)" opacity="0.5"><path fill="#c70007" stroke="url(#g)" stroke-width="1.45" stroke-linecap="round" d="m3.5 8.5 3 3 6-7"/><path fill="none" stroke="#000" stroke-opacity="0.3" stroke-dasharray="2 1" d="M1 1h30"/></g></g><g filter="url(#f)"><path d="M1 12h3v3H1z"/></g><path paint-order="stroke" fill="#123456" stroke="#000" d="M40 40h4v4h-4z"/><path paint-order="stroke" fill="#123456" stroke="#000" d="M9 9h4v4H9z"/></svg>"##,
	);
	assert!(svg.flat.is_some());
	let tint = Paint::Solid(Rgba::new(0.2, 0.4, 0.6, 0.8));
	let rects = [
		Rect::new(0.0, 0.0, 16.0, 16.0),
		Rect::new(12.25, 7.5, 21.0, 13.0),
		Rect::new(-3.0, 4.0, 3.0, 400.0),
	];
	let draws = |svg: &Svg| -> Vec<Scene> {
		rects
			.iter()
			.flat_map(|&rect| [recorded(svg, rect, None), recorded(svg, rect, Some(&tint))])
			.collect()
	};
	// A reveal ending on the last shape draws from the tree, all of it.
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	let all = SvgReveal { drawn: svg.shapes(), progress: 0.0 };
	svg.draw_revealed(&mut scene, rects[1], &Look::default(), all);
	assert_same(&recorded(&svg, rects[1], None), &scene);
	let flat = draws(&svg);
	svg.flat = None;
	for (flat, tree) in flat.iter().zip(draws(&svg)) {
		assert_same(flat, &tree);
	}
}

#[test]
fn a_filter_wholly_outside_the_viewport_does_not_take_a_reveal_step() {
	let svg = parsed(
		r#"<svg width="40" height="40">
			<filter id="filter"><feGaussianBlur stdDeviation="1"/></filter>
			<g transform="translate(60 0)"><rect width="20" height="20" filter="url(#filter)"/></g>
			<rect x="5" y="6" width="10" height="12"/>
		</svg>"#,
	);
	assert_eq!(svg.shape_boxes(), &[Rect::new(5.0, 6.0, 10.0, 12.0)]);
}

#[test]
fn a_partial_reveal_draws_from_the_tree() {
	let svg = parsed(
		r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><path d="M0 0h8v8H0z"/><path d="M8 8h8v8H8z"/></svg>"#,
	);
	assert!(svg.flat.is_some());
	let fills = |reveal: SvgReveal| {
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		svg.draw_revealed(&mut scene, Rect::new(0.0, 0.0, 16.0, 16.0), &Look::default(), reveal);
		(0..scene.command_count())
			.filter(|&i| scene.inspect_command(i, |c| matches!(c, RecordedCommand::FillPath { .. })))
			.count()
	};
	assert_eq!(fills(SvgReveal { drawn: 0, progress: 0.0 }), 0);
	assert_eq!(fills(SvgReveal { drawn: 1, progress: 0.0 }), 1);
	assert_eq!(fills(SvgReveal::ALL), 2);
}

#[test]
fn clips_masks_and_patterns_keep_the_tree() {
	for body in [
		r#"<defs><clipPath id="c"><circle cx="8" cy="8" r="6"/></clipPath></defs><g clip-path="url(#c)"><path d="M0 0H16V16H0Z"/></g>"#,
		r#"<defs><mask id="m"><rect width="16" height="8" fill="white"/></mask></defs><g mask="url(#m)"><path d="M0 0H16V16H0Z"/></g>"#,
		r#"<defs><pattern id="p" width="4" height="4" patternUnits="userSpaceOnUse"><path d="M0 0H3V4H0Z"/></pattern></defs><path d="M0 0H16V16H0Z" fill="url(#p)"/>"#,
	] {
		let svg = parsed(&format!(
			r#"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16">{body}</svg>"#
		));
		assert!(svg.flat.is_none(), "{body}");
	}
}

#[test]
fn overflowing_and_empty_mask_regions_hide_the_source() {
	let draw = |region| {
		let svg = parsed(&format!(
			r#"<svg width="16" height="16">
				<mask id="m" maskUnits="userSpaceOnUse" {region}>
					<rect width="16" height="16" fill="white"/>
				</mask>
				<rect width="16" height="16" fill-opacity="0.5" mask="url(#m)"/>
			</svg>"#
		));
		layers_and_alphas(&svg, None)
	};
	for region in
		[r#"x="3e38" y="0" width="3e38" height="16""#, r#"x="0" y="3e38" width="16" height="3e38""#]
	{
		let (layers, paints) = draw(region);
		assert!(layers > 0, "{region}");
		assert_eq!(paints, [0.5]);
	}
	let (layers, paints) = draw(r#"x="0" y="0" width="0" height="16""#);
	assert!(layers > 0);
	assert_eq!(paints, [0.5]);
}

#[test]
fn geometry_masks_patterns_and_clips_remain_vector() {
	let svg = parsed(
		r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40"><defs><pattern id="p" width="4" height="4" patternUnits="userSpaceOnUse"><path d="M0 0H3V4H0Z"/></pattern><clipPath id="c"><circle cx="20" cy="20" r="18"/></clipPath><mask id="m"><rect width="40" height="40" fill="white"/></mask></defs><g clip-path="url(#c)" mask="url(#m)"><path d="M0 0H40V40H0Z" fill="url(#p)"/></g></svg>"#,
	);
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	svg.draw(&mut scene, Rect::new(0.0, 0.0, 400.0, 400.0), &Look::default());
	assert!(!scene.is_empty());
	assert_eq!(scene.image_dependencies().count(), 0);
	assert!(
		!(0..scene.command_count())
			.any(|i| scene.inspect_command(i, |c| matches!(c, RecordedCommand::Deferred { .. })))
	);
}

#[test]
fn pattern_tiles_are_culled_to_the_svg_viewport() {
	let svg = parsed(
		r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><defs><pattern id="p" width="1" height="1" patternUnits="userSpaceOnUse"><path d="M0 0H1V1H0Z"/></pattern></defs><path fill="url(#p)" d="M0 0H100000V100000H0Z"/></svg>"#,
	);
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	svg.draw(&mut scene, Rect::new(5.0, 5.0, 100.0, 100.0), &Look::default());
	let n = scene.command_count();
	assert!(scene.inspect_command(0, |c| matches!(c, RecordedCommand::PushClip(_, _))));
	assert!(scene.inspect_command(n - 1, |c| matches!(c, RecordedCommand::PopClip)));
	assert!(n < 1000, "off-canvas pattern tiles must not be recorded");
}

fn solid_paints(scene: &Scene) -> Vec<(bool, Rgba)> {
	(0..scene.command_count())
		.filter_map(|index| {
			scene.inspect_command(index, |command| match command {
				RecordedCommand::FillPath { paint: Paint::Solid(color), .. } => Some((false, *color)),
				RecordedCommand::StrokePath { paint: Paint::Solid(color), .. } => Some((true, *color)),
				_ => None,
			})
		})
		.collect()
}

#[test]
fn per_shape_stroke_tints_use_local_object_boxes_and_leave_other_paint_alone() {
	let mut svg = parsed(
		r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24">
			<g transform="translate(5 2)">
				<rect x="1" y="2" width="4" height="6" fill="red" stroke="black"/>
				<path d="M1 12H5" fill="none" stroke="blue"/>
			</g>
		</svg>"#,
	);
	assert_eq!(svg.shape_boxes(), &[Rect::new(1.0, 2.0, 4.0, 6.0), Rect::new(1.0, 12.0, 4.0, 0.0)]);
	let paints = [Paint::Solid(Rgba::new(0.0, 1.0, 0.0, 1.0))];
	let look = Look {
		tint: Some(Tint { paints: TintPaints::PerShape(&paints), strokes_only: true }),
		..Look::default()
	};
	let draw = |svg: &Svg| {
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		svg.draw(&mut scene, Rect::new(0.0, 0.0, 32.0, 24.0), &look);
		scene
	};
	let flat = draw(&svg);
	svg.flat = None;
	assert_same(&flat, &draw(&svg));
	assert_eq!(solid_paints(&flat), [
		(false, Rgba::new(1.0, 0.0, 0.0, 1.0)),
		(true, Rgba::new(0.0, 1.0, 0.0, 1.0)),
		(true, Rgba::new(0.0, 0.0, 1.0, 1.0)),
	]);
}

#[test]
fn a_revealed_image_shares_its_shape_tint_across_its_paths() {
	let svg = parsed(
		r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24">
			<rect x="1" y="1" width="3" height="3"/>
			<image x="8" y="8" width="8" height="8" href="data:image/svg+xml,%3Csvg%20xmlns='http://www.w3.org/2000/svg'%20width='8'%20height='8'%3E%3Cpath%20d='M0%200H4V8H0Z'/%3E%3Cpath%20d='M4%200H8V8H4Z'/%3E%3C/svg%3E"/>
			<rect x="20" y="20" width="3" height="3"/>
		</svg>"#,
	);
	assert_eq!(svg.shape_boxes()[1], Rect::new(0.0, 0.0, 8.0, 8.0));
	let red = Rgba::new(1.0, 0.0, 0.0, 1.0);
	let blue = Rgba::new(0.0, 0.0, 1.0, 1.0);
	let paints = [Paint::Solid(red), Paint::Solid(blue)];
	let look = Look {
		tint: Some(Tint { paints: TintPaints::PerShape(&paints), strokes_only: false }),
		..Look::default()
	};
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	svg.draw_revealed(&mut scene, Rect::new(0.0, 0.0, 24.0, 24.0), &look, SvgReveal {
		drawn:    1,
		progress: 0.5,
	});
	assert_eq!(solid_paints(&scene), [
		(false, red),
		(false, blue),
		(false, blue),
		(false, Rgba::WHITE)
	]);
}
