use stencil_svg::{Node, Options, Tree};
use tiny_skia::{Pixmap, Transform};

fn run(primitives: &str, source: &[(usize, usize, [u8; 4])]) -> Pixmap {
	let xml = format!(
		r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="8">
		<defs>
			<g id="swatch"><rect width="2" height="2" fill="blue"/></g>
			<filter id="filter" filterUnits="userSpaceOnUse" x="0" y="0" width="16" height="8" color-interpolation-filters="sRGB">
				{primitives}
			</filter>
		</defs>
		<g id="target" filter="url(#filter)"><rect width="16" height="8"/></g>
	</svg>"##
	);
	let tree = Tree::from_str(&xml, &Options::default()).unwrap();
	let Some(Node::Group(group)) = tree.node_by_id("target") else {
		panic!("missing filtered group")
	};
	let mut pixmap = Pixmap::new(16, 8).unwrap();
	for &(x, y, pixel) in source {
		pixmap.data_mut().as_chunks_mut::<4>().0[y * 16 + x] = pixel;
	}
	super::apply(&group.filters[0], Transform::identity(), &mut pixmap).unwrap();
	pixmap
}

fn pixel(p: &Pixmap, x: usize, y: usize) -> [u8; 4] {
	p.data().as_chunks::<4>().0[y * 16 + x]
}

const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

#[test]
fn named_alpha_mask_survives_an_unrelated_flood_and_merges_behind_source() {
	let p = run(
		r#"
		<feOffset in="SourceAlpha" dx="2" result="mask"/>
		<feFlood flood-color="blue" flood-opacity="0.5"/>
		<feComposite in2="mask" operator="in"/>
		<feMerge><feMergeNode/><feMergeNode in="SourceGraphic"/></feMerge>"#,
		&[(3, 3, RED)],
	);
	assert_eq!(pixel(&p, 3, 3), RED);
	assert_eq!(pixel(&p, 5, 3), [0, 0, 128, 128]);
	assert_eq!(pixel(&p, 6, 3), [0; 4]);
}

#[test]
fn drop_shadow_has_soft_edges_and_does_not_replace_the_source() {
	let p =
		run(r#"<feDropShadow dx="5" dy="0" stdDeviation="1" flood-color="blue"/>"#, &[(3, 4, RED)]);
	let peak = pixel(&p, 8, 4);
	let side = pixel(&p, 9, 4);
	assert_eq!(pixel(&p, 3, 4), RED);
	assert_eq!(peak, [0, 0, peak[3], peak[3]]);
	assert!(peak[3] > side[3] && side[3] > 0);
	assert_eq!(side, pixel(&p, 7, 4));
}

#[test]
fn linear_light_average_then_straight_alpha_transfer() {
	let p = run(
		r#"
		<feFlood flood-color="red" result="a"/>
		<feFlood flood-color="blue"/>
		<feComposite in2="a" operator="arithmetic" k2="0.5" k3="0.5" color-interpolation-filters="linearRGB"/>
		<feComponentTransfer><feFuncA type="linear" slope="0.5"/></feComponentTransfer>"#,
		&[],
	);
	assert_eq!(pixel(&p, 6, 1), [94, 0, 94, 128]);
}

#[test]
fn morphology_and_asymmetric_convolution_use_their_own_origins() {
	let p = run(
		r#"
		<feMorphology radius="1" operator="dilate"/>
		<feConvolveMatrix order="3 1" kernelMatrix="1 0 0" edgeMode="none"/>"#,
		&[(6, 3, BLUE)],
	);
	assert_eq!(pixel(&p, 4, 2), BLUE);
	assert_eq!(pixel(&p, 6, 4), BLUE);
	assert_eq!(pixel(&p, 7, 3), [0; 4]);
	assert_eq!(pixel(&p, 5, 5), [0; 4]);
}

#[test]
fn primitive_viewport_places_and_clips_a_repeating_reference() {
	let p = run(
		r##"
		<feImage href="#swatch" x="3" y="1" width="4" height="2"/>
		<feTile/>"##,
		&[],
	);
	assert_eq!(pixel(&p, 3, 1), BLUE);
	assert_eq!(pixel(&p, 5, 1), [0; 4]);
	assert_eq!(pixel(&p, 7, 3), BLUE);
	assert_eq!(pixel(&p, 0, 0), BLUE);
}

#[test]
fn grazing_diffuse_light_illuminates_only_the_facing_slope() {
	let p = run(
		r#"<feDiffuseLighting surfaceScale="4" lighting-color="red">
		<feDistantLight azimuth="0" elevation="0"/>
	</feDiffuseLighting>"#,
		&[(8, 3, BLUE)],
	);
	assert_eq!(pixel(&p, 7, 3), [0, 0, 0, 255]);
	assert!(pixel(&p, 9, 3)[0] > 180);
}
