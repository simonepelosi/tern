//! Every entry point of every first-party shader module the renderer and its
//! crates build translates to MSL, and the generated Metal source has no
//! gated loop form (`if (!loop_init) { ... }`) that hangs legacy AMD GCN
//! drivers on OpenCore Legacy Patcher Macs, nor a buffer that is a bare array
//! of structs, which Intel's Haswell driver aborts on. Runs without a GPU on
//! any host.

use naga::{
	AddressSpace, Module, TypeInner,
	back::{msl, pipeline_constants},
	front::wgsl,
	valid::{Capabilities, ValidationFlags, Validator},
};

use crate::limits;

const SHAPES: &str = concat!(
	include_str!("../src/shaders/shape_math.wgsl"),
	"\n",
	include_str!("../src/shaders/shape_data.wgsl"),
	"\n",
);
/// The primitive shader up to its `paint_main`, as `renderer.rs` builds it.
const PRIM: &str = concat!(
	include_str!("../src/shaders/shape_math.wgsl"),
	"\n",
	include_str!("../src/shaders/shape_data.wgsl"),
	"\n",
	include_str!("../src/shaders/common.wgsl"),
	"\n",
	include_str!("../src/shaders/prim.wgsl"),
	"\n",
);
/// A registered filter's source up to its `filter_main`.
const FILTER: &str = include_str!("../src/shaders/filter_common.wgsl");
/// A spatial registered filter's source up to its `filter_main`.
const SPATIAL: &str = concat!(
	include_str!("../src/shaders/shape_math.wgsl"),
	"\n",
	include_str!("../src/shaders/shape_data.wgsl"),
	"\n",
	include_str!("../src/shaders/filter_common.wgsl"),
	"\n",
	include_str!("../src/shaders/filter_spatial.wgsl"),
);
const GRAPH: &str = concat!(
	include_str!("../src/shaders/filter_common.wgsl"),
	"\n",
	include_str!("../src/shaders/blend.wgsl"),
	"\n",
	include_str!("../src/shaders/turbulence_common.wgsl"),
	"\n",
	include_str!("../src/shaders/filter_graph.wgsl"),
	"\n",
	include_str!("../src/shaders/filter_graph_spatial.wgsl"),
);
const TURBULENCE: &str = concat!(
	include_str!("../src/shaders/turbulence.wgsl"),
	"\n",
	include_str!("../src/shaders/turbulence_common.wgsl"),
);
const CUSTOM: &str = include_str!("../src/shaders/filter_custom.wgsl");
const FILM: &str = include_str!("../../film/src/film.wgsl");
/// What ends a module built on common.wgsl, as the renderer picks it for a
/// device: `path_row` reading the path store's binding too, or (where
/// fragment shaders read only three storage buffers) the frame's data alone.
const PATH_ROWS: [(&str, &str); 2] = [
	("stored paths", include_str!("../src/shaders/path_stored.wgsl")),
	("inline paths", include_str!("../src/shaders/path_inline.wgsl")),
];

/// Every module, named, with its source as its crate builds it: the 2D
/// renderer's modules (its own, registered paints and filters) start with
/// its loop caps, and those built on common.wgsl come once per
/// [`PATH_ROWS`]; `SAMPLING` is still to be replaced.
fn modules() -> Vec<(String, String)> {
	let caps = limits::wgsl();
	let filter = |head: &str, body: &str| format!("{caps}{head}\n{body}\n{CUSTOM}");
	let field = format!(
		"const MAX_FIELD_ANCHORS: u32 = 32u;\n{}",
		include_str!("../../effects/src/gpu/field.wgsl")
	);
	let common = [
		("prim", format!("{caps}{PRIM}{}", include_str!("../src/shaders/prim_paint.wgsl"))),
		(
			"composite",
			format!(
				"{caps}{SHAPES}{}\n{}\n{}",
				include_str!("../src/shaders/common.wgsl"),
				include_str!("../src/shaders/blend.wgsl"),
				include_str!("../src/shaders/composite.wgsl")
			),
		),
		("field paint", format!("{caps}{PRIM}{field}")),
		("flux paint", format!("{caps}{PRIM}{}", include_str!("../../effects/src/gpu/flux.wgsl"))),
		("intro paint", format!("{caps}{PRIM}{}", include_str!("../../effects/src/gpu/intro.wgsl"))),
		(
			"perimeter paint",
			format!("{caps}{PRIM}{}", include_str!("../../effects/src/gpu/perimeter.wgsl")),
		),
	];
	let mut modules = Vec::new();
	for (name, source) in &common {
		for (rows_name, rows) in PATH_ROWS {
			modules.push((format!("{name}, {rows_name}"), format!("{source}\n{rows}")));
		}
	}
	for (name, source) in [
		("filter", format!("{caps}{FILTER}\n{}", include_str!("../src/shaders/filter.wgsl"))),
		("filter graph", format!("{caps}{GRAPH}")),
		("turbulence", format!("{caps}{TURBULENCE}")),
		("model", include_str!("../../model/src/shaders/model.wgsl").to_owned()),
		("model background", include_str!("../../model/src/shaders/background.wgsl").to_owned()),
		(
			"power-off filter",
			filter(FILTER, include_str!("../../../app/tern/src/view/power_off.wgsl")),
		),
		(
			"monochrome filter",
			filter(FILTER, include_str!("../../../app/tern/src/view/monochrome.wgsl")),
		),
		("colors filter", filter(FILTER, include_str!("../../../app/tern/src/view/colors.wgsl"))),
		("retro filter", filter(FILTER, include_str!("../../../app/tern/src/view/retro.wgsl"))),
		("crt filter", filter(FILTER, include_str!("../../../app/tern/src/view/crt.wgsl"))),
		("drain filter", filter(FILTER, include_str!("../../../app/tern/src/view/drain.wgsl"))),
		(
			"outline filter",
			filter(FILTER, include_str!("../../../app/tern-clawdi/src/render/outline.wgsl")),
		),
		("film contour filter", filter(FILTER, include_str!("../../film/src/contour.wgsl"))),
		(
			"film light filter",
			filter(FILTER, &format!("{FILM}\n{}", include_str!("../../film/src/light.wgsl"))),
		),
		(
			"film lens filter",
			filter(FILTER, &format!("{FILM}\n{}", include_str!("../../film/src/lens.wgsl"))),
		),
		(
			"film shutter filter",
			filter(FILTER, &format!("{FILM}\n{}", include_str!("../../film/src/shutter.wgsl"))),
		),
		(
			"film print filter",
			filter(FILTER, &format!("{FILM}\n{}", include_str!("../../film/src/print.wgsl"))),
		),
	] {
		modules.push((name.to_owned(), source));
	}
	for (name, body) in [
		("glass filter", include_str!("../src/shaders/glass.wgsl")),
		("ripple filter", include_str!("../../effects/src/gpu/ripple.wgsl")),
		("blur filter", include_str!("../../effects/src/gpu/blur.wgsl")),
		("warp filter", include_str!("../../effects/src/gpu/warp.wgsl")),
		("dissolve filter", include_str!("../../effects/src/gpu/dissolve.wgsl")),
	] {
		modules.push((name.to_owned(), filter(SPATIAL, body)));
	}
	modules
}

/// The first line of `msl` with Naga's gated-loop form, if any: a `loop_init`
/// flag guarding the continuing block of a lowered WGSL `for` loop.
fn gated_loop(msl: &str) -> Option<&str> {
	msl.lines().find(|line| line.contains("if (!loop_init"))
}

fn translate(source: &str) -> Vec<String> {
	let module =
		wgsl::parse_str(source).unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
	let info = Validator::new(ValidationFlags::all(), Capabilities::default())
		.validate(&module)
		.unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
	let options = msl::Options { lang_version: (3, 2), ..msl::Options::default() };
	let mut written = Vec::new();
	for point in &module.entry_points {
		// One stage, its overrides at their defaults, as the backend gets it
		// from `Wgsl::stage`.
		let (stage, stage_info) = pipeline_constants::process_overrides(
			&module,
			&info,
			Some((point.stage, &point.name)),
			&Default::default(),
		)
		.unwrap_or_else(|error| panic!("{}: {error}", point.name));
		let pipeline_options = msl::PipelineOptions {
			entry_point: Some((point.stage, point.name.clone())),
			..msl::PipelineOptions::default()
		};
		let (source, _) = msl::write_string(&stage, &stage_info, &options, &pipeline_options)
			.unwrap_or_else(|error| panic!("{}: {error}", point.name));
		written.push(source);
	}
	written
}

#[test]
fn a_wgsl_for_loop_emits_the_gated_msl_form() {
	let source = "
		@fragment fn fs() -> @location(0) vec4f {
			var sum = 0.0;
			for (var i = 0; i < 4; i++) {
				sum += f32(i);
			}
			return vec4f(sum);
		}
	";
	let msl = translate(source);
	assert!(
		msl.iter().any(|source| gated_loop(source).is_some()),
		"the detector missed a `for` loop"
	);
}

#[test]
fn no_entry_point_emits_a_gated_msl_loop() {
	let mut failures = Vec::new();
	let mut written = 0;
	for (name, source) in modules() {
		// Both interpolations the renderer substitutes: single-sample and MSAA.
		let samplings: &[_] = if source.contains("SAMPLING") {
			&["center", "sample"]
		} else {
			&["center"]
		};
		for &sampling in samplings {
			let source = source.replace("SAMPLING", sampling);
			for msl in translate(&source) {
				written += 1;
				if let Some(line) = gated_loop(&msl) {
					failures.push(format!("{name} ({sampling}): {}", line.trim()));
				}
			}
		}
	}
	assert!(failures.is_empty(), "{failures:#?}");
	assert!(written > 40, "only {written} entry points were written");
}

/// The buffers of `module` declared as a bare array of structs. Naga binds
/// one as a reference to an array (`device T const&`, `T` an array type), and
/// the Metal compiler plugin of Intel's Haswell driver asserts that a buffer
/// described by struct metadata points to a struct: it aborts, and every
/// pipeline reading the buffer fails with "Compiler encountered an internal
/// error". A struct around the array has the same layout and compiles.
fn bare_struct_arrays(module: &Module) -> Vec<&str> {
	module
		.global_variables
		.iter()
		.filter(|(_, var)| matches!(var.space, AddressSpace::Storage { .. } | AddressSpace::Uniform))
		.filter(|(_, var)| match module.types[var.ty].inner {
			TypeInner::Array { base, .. } => {
				matches!(module.types[base].inner, TypeInner::Struct { .. })
			},
			_ => false,
		})
		.map(|(_, var)| var.name.as_deref().unwrap_or("unnamed"))
		.collect()
}

#[test]
fn no_module_binds_a_bare_array_of_structs() {
	let mut failures = Vec::new();
	for (name, source) in modules() {
		let source = source.replace("SAMPLING", "center");
		let module = wgsl::parse_str(&source)
			.unwrap_or_else(|error| panic!("{}", error.emit_to_string(&source)));
		for buffer in bare_struct_arrays(&module) {
			failures.push(format!("{name}: {buffer}"));
		}
	}
	assert!(failures.is_empty(), "wrap these arrays in a struct: {failures:#?}");
}
