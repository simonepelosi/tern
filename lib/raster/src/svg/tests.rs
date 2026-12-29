use std::sync::Arc;

use stencil_color::PremulRgba8;
use stencil_svg::{ImageKind, Options, Pixels, RasterImage, Tree};
use tiny_skia::{Pixmap, Transform};

use super::render;
use crate::RenderError;

fn picture(source: &str, options: &Options<'_>) -> Result<Pixmap, RenderError> {
	let tree = Tree::from_str(source, options).unwrap();
	let mut target = Pixmap::new(tree.size.w as u32, tree.size.h as u32).unwrap();
	render(&tree, Transform::identity(), &mut target)?;
	Ok(target)
}

fn pixel(picture: &Pixmap, x: u32, y: u32) -> [u8; 4] {
	let p = picture.pixel(x, y).unwrap();
	[p.red(), p.green(), p.blue(), p.alpha()]
}

#[test]
fn opacity_applies_once_after_union_and_intersection_of_transformed_clips() {
	let image = picture(
		r#"<svg width="14" height="6">
		<clipPath id="outer"><rect x="1" width="7" height="4"/></clipPath>
		<clipPath id="inner" transform="translate(1 0)" clip-path="url(#outer)">
			<rect width="3" height="4"/><rect x="5" width="4" height="4"/>
		</clipPath>
		<g transform="translate(2 1)" opacity="0.5" clip-path="url(#inner)">
			<rect width="12" height="4" fill="red"/>
			<rect x="1" width="9" height="4" fill="blue"/>
		</g>
	</svg>"#,
		&Options::default(),
	)
	.unwrap();
	for x in [4, 8] {
		let [r, g, b, a] = pixel(&image, x, 2);
		assert_eq!([r, g, b], [0, 0, a]);
		assert!((127..=128).contains(&a));
	}
	for x in [2, 6, 11] {
		assert_eq!(pixel(&image, x, 2), [0; 4]);
	}
}

#[test]
fn mask_luminance_uses_premultiplied_channels_and_respects_the_mask_region() {
	let image = picture(
		r#"<svg width="10" height="4">
		<mask id="lum" maskUnits="userSpaceOnUse" x="1" y="0" width="3" height="4">
			<rect width="10" height="4" fill="red" fill-opacity="0.5"/>
		</mask>
		<mask id="alpha" mask-type="alpha"><rect width="10" height="4" fill="black"/></mask>
		<rect width="5" height="4" fill="white" mask="url(#lum)"/>
		<rect x="5" width="5" height="4" fill="white" mask="url(#alpha)"/>
	</svg>"#,
		&Options::default(),
	)
	.unwrap();
	assert_eq!(pixel(&image, 0, 2), [0; 4]);
	assert_eq!(pixel(&image, 2, 2), [27; 4]);
	assert_eq!(pixel(&image, 7, 2), [255; 4]);
}

#[test]
fn gradient_space_and_transformed_tile_origin_survive_layer_cropping() {
	let image = picture(r##"<svg width="18" height="8">
		<linearGradient id="g"><stop stop-color="black"/><stop offset="1" stop-color="white"/></linearGradient>
		<linearGradient id="linear" href="#g" color-interpolation="linearRGB"/>
		<pattern id="p" x="2" width="4" height="2" patternUnits="userSpaceOnUse" patternTransform="scale(2)">
			<rect width="2" height="2" fill="lime"/>
		</pattern>
		<rect width="9" height="4" fill="url(#g)"/>
		<rect x="9" width="9" height="4" fill="url(#linear)"/>
		<rect x="3" y="4" width="15" height="4" fill="url(#p)" style="isolation:isolate"/>
	</svg>"##, &Options::default()).unwrap();
	assert!((126..=129).contains(&pixel(&image, 4, 2)[0]));
	assert!((186..=190).contains(&pixel(&image, 13, 2)[0]));
	assert_eq!(pixel(&image, 5, 6), [0, 255, 0, 255]);
	assert_eq!(pixel(&image, 9, 6), [0; 4]);
	assert_eq!(pixel(&image, 13, 6), [0, 255, 0, 255]);
}

#[test]
fn stroke_can_run_under_fill_and_dash_in_local_coordinates() {
	let image = picture(r#"<svg width="16" height="16">
		<rect x="2" y="2" width="8" height="6" fill="red" stroke="blue" stroke-width="4" paint-order="stroke fill"/>
		<path transform="scale(2)" d="M0 7H8" stroke="blue" stroke-dasharray="2 2"/>
	</svg>"#, &Options::default()).unwrap();
	assert_eq!(pixel(&image, 1, 4), [0, 0, 255, 255]);
	assert_eq!(pixel(&image, 2, 4), [255, 0, 0, 255]);
	assert_eq!(pixel(&image, 2, 13), [0, 0, 255, 255]);
	assert_eq!(pixel(&image, 6, 13), [0; 4]);
}

#[test]
fn embedded_vector_slice_and_raster_meet_keep_distinct_viewports() {
	let mut options = Options::default();
	options.image_href_resolver.resolve_string = Box::new(|href, _| match href {
		"v.svg" => Some(ImageKind::Svg(Box::new(
			Tree::from_str(
				r#"<svg width="2" height="1"><rect x="1" width="6" height="1" fill="red"/></svg>"#,
				&Options::default(),
			)
			.unwrap(),
		))),
		"r.png" => Some(ImageKind::Raster(Arc::new(RasterImage::from_pixels(Pixels {
			width:  2,
			height: 1,
			data:   vec![PremulRgba8([0, 120, 0, 120]), PremulRgba8([0, 0, 255, 255])],
		})))),
		_ => None,
	});
	let image = picture(
		r#"<svg width="10" height="4">
		<image href="v.svg" width="4" height="4" preserveAspectRatio="xMidYMid slice"/>
		<image href="r.png" x="6" width="4" height="4" image-rendering="pixelated"/>
	</svg>"#,
		&options,
	)
	.unwrap();
	assert_eq!(pixel(&image, 1, 1), [0; 4]);
	assert_eq!(pixel(&image, 2, 1), [255, 0, 0, 255]);
	assert_eq!(pixel(&image, 4, 1), [0; 4]);
	assert_eq!(pixel(&image, 6, 0), [0; 4]);
	assert_eq!(pixel(&image, 6, 1), [0, 120, 0, 120]);
	assert_eq!(pixel(&image, 9, 1), [0, 0, 255, 255]);
}

#[test]
fn excessive_pattern_tile_is_rejected_even_for_a_tiny_output() {
	let result = picture(
		r#"<svg width="1" height="1">
		<pattern id="p" patternUnits="userSpaceOnUse" width="9000" height="9000"><circle r="1"/></pattern>
		<rect width="1" height="1" fill="url(#p)"/>
	</svg>"#,
		&Options::default(),
	);
	assert!(matches!(result, Err(RenderError::Limit)));
}
