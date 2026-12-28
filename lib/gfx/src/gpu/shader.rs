//! WGSL as the backends that translate it read it.
//!
//! A [`Wgsl`] is a module parsed and validated once
//! ([`Device::shader`](super::backend::Device::shader)), then cut down to
//! one entry point per pipeline stage ([`Wgsl::stage`]) for the backend's
//! writer (MSL, HLSL, SPIR-V or GLSL). The browser takes WGSL as it is.

use std::borrow::Cow;

use naga::{
	Module, ShaderStage,
	back::{PipelineConstants, pipeline_constants::process_overrides},
	front::wgsl,
	valid::{Capabilities, ModuleInfo, ValidationFlags, Validator},
};

use super::types::Error;

/// The version of naga the workspace's `Cargo.lock` resolves.
///
/// It writes every translation the backends keep on disk (Vulkan's SPIR-V,
/// GL's GLSL) and is part of their cache keys, so a naga upgrade translates
/// anew. A test fails while it disagrees with `Cargo.lock`.
pub const NAGA: &str = "30.0.1";

/// A parsed and validated WGSL module.
#[derive(Debug)]
pub struct Wgsl {
	module: Module,
	info:   ModuleInfo,
}

impl Wgsl {
	/// Parses and validates `source`.
	///
	/// # Errors
	/// [`Error::Gpu`] with the compiler's message, naming `label`, when the
	/// source is not valid WGSL.
	pub fn parse(label: &str, source: &str) -> Result<Self, Error> {
		let module = wgsl::parse_str(source).map_err(|e| {
			Error::Gpu(stencil_i18n::tr!(
				"error.shader",
				label = label,
				detail_2 = e.emit_to_string(source)
			))
		})?;
		let info = Validator::new(ValidationFlags::all(), Capabilities::default())
			.validate(&module)
			.map_err(|e| {
				Error::Gpu(stencil_i18n::tr!(
					"error.shader",
					label = label,
					detail_2 = e.emit_to_string(source)
				))
			})?;
		Ok(Self { module, info })
	}

	/// The module of one pipeline stage: entry point `entry` of `stage`
	/// with what it reaches and nothing else, every `override` it reads a
	/// constant of its value in `constants`, else of its default. Borrowed
	/// when the module already is that.
	///
	/// # Errors
	/// [`Error::Gpu`] when the module has no such entry point, `constants`
	/// names an override it does not declare, or a value does not fit the
	/// override's type.
	pub fn stage(
		&self,
		stage: ShaderStage,
		entry: &str,
		constants: &[(&str, f64)],
	) -> Result<(Cow<'_, Module>, Cow<'_, ModuleInfo>), Error> {
		let declared = self
			.module
			.entry_points
			.iter()
			.any(|ep| ep.stage == stage && ep.name == entry);
		if !declared {
			return Err(Error::Gpu(stencil_i18n::tr!(
				"error.shader_has_no_entry_point",
				stage = format!("{:?}", stage),
				entry = entry.to_string()
			)));
		}
		let mut values = PipelineConstants::default();
		for &(name, value) in constants {
			values.insert(name.to_owned(), value);
		}
		process_overrides(&self.module, &self.info, Some((stage, entry)), &values).map_err(|e| {
			Error::Gpu(stencil_i18n::tr!(
				"error.shader_entry_point",
				entry = entry.to_string(),
				e = e.to_string()
			))
		})
	}
}

#[cfg(test)]
mod tests {
	use naga::{Expression, Literal, Module, ShaderStage};

	use super::{NAGA, Wgsl};
	use crate::gpu::Error;

	#[test]
	fn the_cache_keys_name_the_naga_cargo_lock_resolves() {
		let lock = std::fs::read_to_string(stencil_checkout::crate_dir!().join("../../Cargo.lock"))
			.expect("the workspace's Cargo.lock");
		let versions: Vec<&str> = lock
			.split("[[package]]")
			.filter(|package| package.lines().any(|line| line == "name = \"naga\""))
			.filter_map(|package| {
				package
					.lines()
					.find_map(|line| line.strip_prefix("version = \""))
					.and_then(|version| version.strip_suffix('"'))
			})
			.collect();
		assert_eq!(versions, [NAGA], "set `gpu::shader::NAGA` to the naga Cargo.lock resolves");
	}

	/// The value `module` gives the override `WIDE`; `None` when the stage
	/// does not read it.
	fn wide(module: &Module) -> Option<bool> {
		let (_, constant) = module
			.constants
			.iter()
			.find(|(_, constant)| constant.name.as_deref() == Some("WIDE"))?;
		match module.global_expressions[constant.init] {
			Expression::Literal(Literal::Bool(value)) => Some(value),
			_ => None,
		}
	}

	const SOURCE: &str = "
		override WIDE: bool = true;
		@vertex fn vs(@builtin(vertex_index) v: u32) -> @builtin(position) vec4f {
			return vec4f(f32(v), 0.0, 0.0, 1.0);
		}
		@fragment fn fs_wide() -> @location(0) vec4f {
			if WIDE { return vec4f(1.0); }
			return vec4f(0.0);
		}
		@fragment fn fs_plain() -> @location(0) vec4f {
			return vec4f(0.5);
		}
	";

	#[test]
	fn a_stage_keeps_one_entry_point_and_resolves_its_overrides() {
		let wgsl = Wgsl::parse("test", SOURCE).unwrap();
		let (module, _) = wgsl
			.stage(ShaderStage::Fragment, "fs_wide", &[("WIDE", 0.0)])
			.unwrap();
		assert_eq!(module.entry_points.len(), 1);
		assert_eq!(module.entry_points[0].name, "fs_wide");
		assert_eq!(wide(&module), Some(false));
		// Unnamed, an override keeps its default.
		let (module, _) = wgsl.stage(ShaderStage::Fragment, "fs_wide", &[]).unwrap();
		assert_eq!(wide(&module), Some(true));
		// A stage that reads no override carries none.
		let (module, _) = wgsl.stage(ShaderStage::Fragment, "fs_plain", &[]).unwrap();
		assert_eq!(module.entry_points[0].name, "fs_plain");
		assert_eq!(wide(&module), None);
	}

	#[test]
	fn bad_sources_entry_points_and_constants_are_errors() {
		assert!(matches!(Wgsl::parse("test", "fn broken("), Err(Error::Gpu(_))));
		let wgsl = Wgsl::parse("test", SOURCE).unwrap();
		assert!(wgsl.stage(ShaderStage::Vertex, "fs_wide", &[]).is_err());
		assert!(
			wgsl
				.stage(ShaderStage::Fragment, "fs_wide", &[("NARROW", 1.0)])
				.is_err()
		);
	}
}
