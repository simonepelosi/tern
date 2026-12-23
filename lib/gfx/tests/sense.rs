//! Backdrop sensing: what a sensing layer's statistics say of what lies
//! under it, and that an unchanged backdrop is not sensed again.

use std::sync::Arc;

use parking_lot::Mutex;
use stencil_color::Rgba;
use stencil_gfx::{
	BackdropStats, Filter, Fragment, FragmentId, Gpu, Layer, Paint, Radii, Rect, Renderer, Scene,
	Sense, SenseSink, Sensed,
};

use super::test_gpu;

/// A sink collecting what it hears.
fn sink() -> (SenseSink, Arc<Mutex<Vec<Sensed>>>) {
	let got = Arc::new(Mutex::new(Vec::new()));
	let into = Arc::clone(&got);
	(SenseSink::new(move |s| into.lock().push(s)), got)
}

/// `backdrop` drawn, then a sensing layer over `at` (with a backdrop blur
/// when `blur`), rendered; what the layer's sink heard once every request
/// landed.
fn sense(
	renderer: &mut Renderer,
	gpu: &Gpu,
	backdrop: &dyn Fn(&mut Scene),
	blur: bool,
) -> Vec<Sensed> {
	let (sink, got) = sink();
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	backdrop(&mut scene);
	let at = Rect::new(8.0, 8.0, 48.0, 48.0);
	let mut layer = Layer::new(at);
	layer.sense = Some(Sense { id: 7, revision: 0, sink: sink.clone() });
	if blur {
		layer.backdrop = vec![Filter::Blur(6.0)];
		layer.backdrop_shape = Some((at, Radii::all(8.0)));
	}
	scene.push_layer(layer);
	scene.fill(at, Radii::all(8.0), &Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 0.1)));
	scene.pop_layer();
	let _ = renderer.render_to_image(gpu, &scene, &mut NoGlyphs, 64, 64, 1.0, Rgba::BLACK);
	let start = std::time::Instant::now();
	while sink.pending() > 0 {
		assert!(start.elapsed().as_secs() < 10, "the readback never landed");
		std::thread::sleep(std::time::Duration::from_millis(1));
	}
	got.lock().clone()
}

struct NoGlyphs;

impl stencil_gfx::GlyphSource for NoGlyphs {
	fn rasterize(&mut self, _: stencil_gfx::GlyphKey) -> Option<stencil_gfx::GlyphImage> {
		None
	}
}

fn stats(heard: &[Sensed]) -> BackdropStats {
	assert_eq!(heard.len(), 1, "one request, one delivery: {heard:?}");
	assert_eq!(heard[0].id, 7);
	heard[0].stats.expect("an opaque backdrop tells")
}

/// A held frame must not report a background that the user never saw;
/// stopping motion must still produce a reading if the last pixels held.
#[cfg(target_os = "macos")]
#[test]
fn only_presented_backdrops_are_sampled_and_a_deferred_final_sample_can_be_reissued() {
	use std::{ptr::NonNull, time::Duration};

	use objc2_quartz_core::CAMetalLayer;
	use stencil_gfx::{Presented, Surface};

	let gpu = Gpu::new().unwrap();
	if gpu.info.backend != "Metal" {
		return;
	}
	let metal = CAMetalLayer::new();
	// SAFETY: the live CAMetalLayer outlives the surface.
	let mut surface =
		unsafe { Surface::from_metal_layer(&gpu, NonNull::from(&*metal).cast()) }.unwrap();
	surface.configure(&gpu, 64, 64);
	let (deliver, heard) = flume::unbounded();
	let (retry, missed) = flume::unbounded();
	let sink =
		SenseSink::paced(move |s| deliver.send(s).unwrap(), move |id| retry.send(id).unwrap());
	let scene = |color, revision| {
		let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		let at = Rect::new(0.0, 0.0, 64.0, 64.0);
		scene.fill(at, Radii::ZERO, &Paint::Solid(color));
		let mut layer = Layer::new(at);
		layer.sense = Some(Sense { id: 7, revision, sink: sink.clone() });
		scene.push_layer(layer);
		scene.pop_layer();
		scene
	};
	let mut renderer = Renderer::new(&gpu);
	renderer.draw(&gpu, &surface, &scene(Rgba::BLACK, 0), &mut NoGlyphs, 1.0, Rgba::BLACK);
	renderer.submit_drawn(&gpu);
	sink.defer(true);
	let white = scene(Rgba::WHITE, 0);
	assert_eq!(
		renderer.render_surface(&gpu, &mut surface, &white, &mut NoGlyphs, 1.0, Rgba::BLACK),
		Presented::Shown
	);
	assert_eq!(heard.recv_timeout(Duration::from_secs(5)).unwrap().stats, None);
	assert_eq!(missed.try_recv(), Ok(7));
	assert_eq!(sink.pending(), 0);

	sink.defer(false);
	let final_frame = scene(Rgba::WHITE, 1);
	renderer.draw(&gpu, &surface, &final_frame, &mut NoGlyphs, 1.0, Rgba::BLACK);
	renderer.submit_drawn(&gpu);
	assert_eq!(renderer.present(&gpu, &mut surface), Presented::Shown);
	assert_eq!(
		heard
			.recv_timeout(Duration::from_secs(5))
			.unwrap()
			.stats
			.unwrap()
			.color,
		[255; 3]
	);

	// A headless shot's virtual clock can be frozen during interaction.
	sink.defer(true);
	let black = scene(Rgba::BLACK, 2);
	let _ = renderer.render_to_image(&gpu, &black, &mut NoGlyphs, 64, 64, 1.0, Rgba::WHITE);
	assert_eq!(
		heard
			.recv_timeout(Duration::from_secs(5))
			.unwrap()
			.stats
			.unwrap()
			.color,
		[0; 3]
	);
}

#[cfg_attr(not(target_os = "macos"), test)]
fn a_flat_backdrop_is_calm_and_tells_its_color() {
	let gpu = test_gpu::device().unwrap();
	let mut renderer = Renderer::new(&gpu);
	let orange = Rgba::new(1.0, 0.5, 0.0, 1.0);
	let s = stats(&sense(
		&mut renderer,
		&gpu,
		&|scene| scene.fill(Rect::new(0.0, 0.0, 64.0, 64.0), Radii::ZERO, &Paint::Solid(orange)),
		false,
	));
	assert!(s.color[0] >= 254 && s.color[1].abs_diff(128) <= 1 && s.color[2] <= 1, "{s:?}");
	// Rec. 709 luminance of (1, 0.214, 0) in linear light.
	assert!((s.luminance - 0.366).abs() < 0.01, "{s:?}");
	assert!(s.spread < 0.01, "{s:?}");
}

#[cfg_attr(not(target_os = "macos"), test)]
fn stripes_are_busy_and_halfway_bright() {
	let gpu = test_gpu::device().unwrap();
	let mut renderer = Renderer::new(&gpu);
	let stripes = |scene: &mut Scene| {
		scene.fill(Rect::new(0.0, 0.0, 64.0, 64.0), Radii::ZERO, &Paint::Solid(Rgba::WHITE));
		for y in (0..64).step_by(4) {
			let row = Rect::new(0.0, y as f32, 64.0, 2.0);
			scene.fill(row, Radii::ZERO, &Paint::Solid(Rgba::BLACK));
		}
	};
	// Under a backdrop filter the statistics are of what it reads, before
	// it blurs.
	for blur in [false, true] {
		let s = stats(&sense(&mut Renderer::new(&gpu), &gpu, &stripes, blur));
		assert!((s.luminance - 0.5).abs() < 0.05, "blur {blur}: {s:?}");
		assert!(s.spread > 0.45, "blur {blur}: {s:?}");
	}
	// Planned again unchanged, the backdrop is not sensed again.
	let first = sense(&mut renderer, &gpu, &stripes, false);
	assert_eq!(first.len(), 1);
	assert!(sense(&mut renderer, &gpu, &stripes, false).is_empty(), "an unchanged backdrop");
}

/// A process about to exit waits for readbacks still under way, even after
/// their renderer and device handle are gone.
#[cfg_attr(not(target_os = "macos"), test)]
fn finishing_waits_for_readbacks_under_way() {
	let gpu = test_gpu::device().unwrap();
	let (release, held) = flume::bounded::<()>(1);
	let sink = SenseSink::new(move |_| {
		let _ = held.recv();
		std::thread::sleep(std::time::Duration::from_millis(50));
	});
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	let at = Rect::new(0.0, 0.0, 64.0, 64.0);
	scene.fill(at, Radii::ZERO, &Paint::Solid(Rgba::WHITE));
	let mut layer = Layer::new(at);
	layer.sense = Some(Sense { id: 7, revision: 0, sink: sink.clone() });
	scene.push_layer(layer);
	scene.pop_layer();
	let _ =
		Renderer::new(&gpu).render_to_image(&gpu, &scene, &mut NoGlyphs, 64, 64, 1.0, Rgba::BLACK);
	drop(gpu);
	assert_eq!(sink.pending(), 1, "the readback is under way");
	release.send(()).unwrap();
	stencil_gfx::finish_device_uses();
	assert_eq!(sink.pending(), 0);
}

/// A scene builder handed the closure that places the sensing chip.
type Build<'a> = dyn Fn(&mut Scene, &dyn Fn(&mut Scene)) + 'a;

/// Renders in a window cleared to `clear` the scene `build` makes around a
/// sensing chip it places with the closure it is handed; what the chip's
/// sink heard.
fn sense_in(gpu: &Gpu, clear: Rgba, build: &Build<'_>) -> Vec<Sensed> {
	let (sink, got) = sink();
	let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
	let at = Rect::new(8.0, 8.0, 48.0, 20.0);
	let chip = |scene: &mut Scene| {
		let mut layer = Layer::new(at);
		layer.sense = Some(Sense { id: 7, revision: 0, sink: sink.clone() });
		scene.push_layer(layer);
		scene.fill(at, Radii::all(10.0), &Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 0.1)));
		scene.pop_layer();
	};
	build(&mut scene, &chip);
	let _ = Renderer::new(gpu).render_to_image(gpu, &scene, &mut NoGlyphs, 64, 64, 1.0, clear);
	let start = std::time::Instant::now();
	while sink.pending() > 0 {
		assert!(start.elapsed().as_secs() < 10, "the readback never landed");
		std::thread::sleep(std::time::Duration::from_millis(1));
	}
	got.lock().clone()
}

/// A white panel's few blue "glyphs" under the chip: the content of a
/// terminal or list, drawn without a background of its own.
fn glyphs(scene: &mut Scene) {
	let blue = Rgba::new(0.27, 0.39, 0.55, 1.0);
	for (x, y) in [(10.0, 12.0), (30.0, 12.0), (14.0, 20.0)] {
		scene.fill(Rect::new(x, y, 12.0, 3.0), Radii::ZERO, &Paint::Solid(blue));
	}
}

/// A light reading: what `:-stencil-backdrop-light` needs, never dark.
fn assert_light(heard: &[Sensed], case: &str) {
	let s = stats(heard);
	assert!(s.luminance > 0.5, "{case}: {s:?}");
	assert!(s.color.iter().all(|&c| c > 180), "{case}: {s:?}");
}

/// Glyphs on a white window are light whether the chip sits beside them or
/// inside a backdrop root that holds them over transparency (an isolating
/// layer, a retained fragment): the window behind fills what the root
/// leaves transparent, not the glyphs alone.
#[cfg_attr(not(target_os = "macos"), test)]
fn glyphs_on_a_white_window_read_light_through_a_backdrop_root() {
	let gpu = test_gpu::device().unwrap();
	let window = Rect::new(0.0, 0.0, 64.0, 64.0);
	assert_light(
		&sense_in(&gpu, Rgba::WHITE, &|scene, chip| {
			glyphs(scene);
			chip(scene);
		}),
		"beside",
	);
	assert_light(
		&sense_in(&gpu, Rgba::WHITE, &|scene, chip| {
			let mut layer = Layer::new(window);
			layer.opacity = 0.99;
			scene.push_layer(layer);
			glyphs(scene);
			chip(scene);
			scene.pop_layer();
		}),
		"isolating layer",
	);
	assert_light(
		&sense_in(&gpu, Rgba::WHITE, &|scene, chip| {
			let mut inner = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			glyphs(&mut inner);
			chip(&mut inner);
			let fragment = Arc::new(Fragment {
				id:      FragmentId::next(),
				version: 1,
				size:    window.size(),
				origin:  stencil_math::Vec2::ZERO,
				scene:   inner,
			});
			scene.fragment(window, &fragment);
		}),
		"fragment",
	);
}

/// A window drawing its own rounded corners clears the frame transparent
/// and fills its viewport white itself: a retained fragment's glyphs still
/// read light over that fill, not over the transparent clear.
#[cfg_attr(not(target_os = "macos"), test)]
fn glyphs_in_a_fragment_read_light_on_a_window_filling_its_own_ground() {
	let gpu = test_gpu::device().unwrap();
	let window = Rect::new(0.0, 0.0, 64.0, 64.0);
	assert_light(
		&sense_in(&gpu, Rgba::TRANSPARENT, &|scene, chip| {
			scene.clear(Rgba::WHITE.to_rgba8());
			scene.fill(window, Radii::all(8.0), &Paint::Solid(Rgba::WHITE));
			scene.push_clip(window, Radii::all(8.0));
			let mut inner = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			glyphs(&mut inner);
			chip(&mut inner);
			let fragment = Arc::new(Fragment {
				id:      FragmentId::next(),
				version: 1,
				size:    window.size(),
				origin:  stencil_math::Vec2::ZERO,
				scene:   inner,
			});
			scene.fragment(window, &fragment);
			scene.pop_clip();
		}),
		"rounded window",
	);
}

/// A translucent light glass window keeps its light appearance even when a
/// sensing chip inside a retained fragment looks through transparent pixels to
/// the unknown desktop behind.
#[cfg_attr(not(target_os = "macos"), test)]
fn glyphs_in_a_fragment_read_light_on_a_translucent_light_glass_window() {
	let gpu = test_gpu::device().unwrap();
	let window = Rect::new(0.0, 0.0, 64.0, 64.0);
	let glass_light = Rgba::new(0.945, 0.949, 0.949, 0.62);
	assert_light(
		&sense_in(&gpu, glass_light, &|scene, chip| {
			let mut inner = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			glyphs(&mut inner);
			chip(&mut inner);
			let fragment = Arc::new(Fragment {
				id:      FragmentId::next(),
				version: 1,
				size:    window.size(),
				origin:  stencil_math::Vec2::ZERO,
				scene:   inner,
			});
			scene.fragment(window, &fragment);
		}),
		"translucent light clear",
	);
	assert_light(
		&sense_in(&gpu, Rgba::TRANSPARENT, &|scene, chip| {
			scene.clear(glass_light.to_rgba8());
			scene.fill(window, Radii::all(8.0), &Paint::Solid(glass_light));
			scene.push_clip(window, Radii::all(8.0));
			let mut inner = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			glyphs(&mut inner);
			chip(&mut inner);
			let fragment = Arc::new(Fragment {
				id:      FragmentId::next(),
				version: 1,
				size:    window.size(),
				origin:  stencil_math::Vec2::ZERO,
				scene:   inner,
			});
			scene.fragment(window, &fragment);
			scene.pop_clip();
		}),
		"rounded translucent light glass",
	);
}

/// A translucent dark glass window keeps reading dark under a retained
/// fragment.
#[cfg_attr(not(target_os = "macos"), test)]
fn glyphs_in_a_fragment_read_dark_on_a_translucent_dark_glass_window() {
	let gpu = test_gpu::device().unwrap();
	let window = Rect::new(0.0, 0.0, 64.0, 64.0);
	let glass_dark = Rgba::new(0.047, 0.047, 0.055, 0.38);
	let heard = sense_in(&gpu, glass_dark, &|scene, chip| {
		let mut inner = Scene::new(stencil_color::Rgba8::TRANSPARENT);
		chip(&mut inner);
		let fragment = Arc::new(Fragment {
			id:      FragmentId::next(),
			version: 1,
			size:    window.size(),
			origin:  stencil_math::Vec2::ZERO,
			scene:   inner,
		});
		scene.fragment(window, &fragment);
	});
	let s = stats(&heard);
	assert!(s.luminance < 0.1, "translucent dark glass: {s:?}");
	assert!(s.color.iter().all(|&c| c < 40), "translucent dark glass: {s:?}");
}

#[test]
fn probe_glass_tone() {
	let gpu = Gpu::new().unwrap();
	let m = [
		[0.57858, -0.12588, -0.01271, 0.0, 0.56],
		[-0.03742, 0.49012, -0.01271, 0.0, 0.56],
		[-0.03742, -0.12588, 0.60329, 0.0, 0.56],
		[0.0, 0.0, 0.0, 1.0, 0.0],
	];
	for scale in [1.0_f32, 3.0] {
		for filters in
			[vec![Filter::Blur(10.0), Filter::ColorMatrix(m)], vec![Filter::ColorMatrix(m)], vec![
				Filter::Blur(10.0),
			]] {
			let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			scene.fill(Rect::new(0.0, 0.0, 400.0, 200.0), Radii::ZERO, &Paint::Solid(Rgba::WHITE));
			let at = Rect::new(38.0, 100.0, 314.0, 56.0);
			let mut layer = Layer::new(at);
			layer.backdrop = filters.clone();
			layer.backdrop_shape = Some((at, Radii::all(28.0)));
			scene.push_layer(layer);
			scene.fill(at, Radii::all(28.0), &Paint::Solid(Rgba::new(1.0, 1.0, 1.0, 0.22)));
			scene.pop_layer();
			let w = (400.0 * scale) as u32;
			let h = (200.0 * scale) as u32;
			let img = Renderer::new(&gpu).render_to_image(
				&gpu,
				&scene,
				&mut NoGlyphs,
				w,
				h,
				scale,
				Rgba::WHITE,
			);
			let px = img.pixels[((128.0 * scale) as u32 * w + (195.0 * scale) as u32) as usize];
			eprintln!("scale {scale} {} filters: {px:?}", filters.len());
		}
	}
}

test_gpu::batch!(shared_device_regressions:
	a_flat_backdrop_is_calm_and_tells_its_color,
	stripes_are_busy_and_halfway_bright,
	finishing_waits_for_readbacks_under_way,
	glyphs_on_a_white_window_read_light_through_a_backdrop_root,
	glyphs_in_a_fragment_read_light_on_a_window_filling_its_own_ground,
	glyphs_in_a_fragment_read_light_on_a_translucent_light_glass_window,
	glyphs_in_a_fragment_read_dark_on_a_translucent_dark_glass_window,
);
