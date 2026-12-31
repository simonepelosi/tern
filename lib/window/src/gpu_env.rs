//! The GPU environment variables every Stencil process honours where it
//! opens a device ([`gpu_options`]): `STENCIL_GPU` picks the adapter,
//! `STENCIL_GPU_SPLIT` works around drivers that draw wrong. The runtime
//! hands `stencil-gfx` what these say ([`GpuOptions`]).

use std::fmt;

use stencil_ui::gfx::{GpuChoice, GpuOptions};

/// A GPU environment variable the runtime cannot read.
#[derive(Debug)]
pub enum GpuEnvError {
	/// `STENCIL_GPU` names no known adapter preference.
	Preference(String),
}

impl fmt::Display for GpuEnvError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Preference(value) => {
				f.write_str(&stencil_i18n::tr!("gpu.preference", value = format!("{value:?}"),))
			},
		}
	}
}

impl std::error::Error for GpuEnvError {}

/// The options a device opens with ([`stencil_ui::gfx::Gpu::with_options`]).
///
/// `app`'s ([`crate::App::gpu_options`]), its device unless `STENCIL_GPU`
/// overrides it ([`gpu_preference`]), with the frame data layout
/// `STENCIL_GPU_SPLIT` forces (`1`/`true` or `0`/`false`; anything else
/// leaves it automatic).
/// Called by the window's device boot and `stencil-harness`'s headless
/// sessions, so both read the same variables the same way.
///
/// # Errors
///
/// [`GpuEnvError::Preference`] when `STENCIL_GPU` names no preference.
pub fn gpu_options(app: GpuOptions) -> Result<GpuOptions, GpuEnvError> {
	// The emulator's Vulkan driver can deadlock while one thread creates an
	// image and another destroys a shader module: a window's first frames and
	// the pipelines left for after it opens.
	#[cfg(target_os = "android")]
	let app = GpuOptions {
		defer_pipelines: app
			.defer_pipelines
			.or_else(|| stencil_platform::android::emulator().then_some(false)),
		..app
	};
	Ok(GpuOptions {
		choice: gpu_preference()?.unwrap_or(app.choice),
		split_frame_data: forced("STENCIL_GPU_SPLIT"),
		..app
	})
}

/// The device preference `STENCIL_GPU` names.
///
/// `high-performance` is [`GpuChoice::Discrete`],
/// `low-power` [`GpuChoice::Integrated`], `cpu` [`GpuChoice::Cpu`];
/// `Ok(None)` when unset or blank. Apps that prepare the process before a
/// device opens (Mesa's software rasterizer) ask it too.
///
/// # Errors
///
/// [`GpuEnvError::Preference`] for any other value.
pub fn gpu_preference() -> Result<Option<GpuChoice>, GpuEnvError> {
	match std::env::var("STENCIL_GPU") {
		Err(std::env::VarError::NotPresent) => Ok(None),
		Err(std::env::VarError::NotUnicode(value)) => {
			Err(GpuEnvError::Preference(value.to_string_lossy().into_owned()))
		},
		Ok(value) => parse_preference(&value),
	}
}

/// [`gpu_preference`] on the variable's value.
fn parse_preference(value: &str) -> Result<Option<GpuChoice>, GpuEnvError> {
	match value.trim() {
		"" => Ok(None),
		"high-performance" => Ok(Some(GpuChoice::Discrete)),
		"low-power" => Ok(Some(GpuChoice::Integrated)),
		"cpu" => Ok(Some(GpuChoice::Cpu)),
		_ => Err(GpuEnvError::Preference(value.to_owned())),
	}
}

/// The switch environment variable `name` forces: `1`/`true` on,
/// `0`/`false` off, `None` (automatic) when unset or anything else.
fn forced(name: &str) -> Option<bool> {
	parse_forced(std::env::var(name).ok().as_deref())
}

/// [`forced`] on the variable's value.
fn parse_forced(value: Option<&str>) -> Option<bool> {
	match value {
		Some("1" | "true") => Some(true),
		Some("0" | "false") => Some(false),
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::{GpuChoice, GpuEnvError, parse_forced, parse_preference};

	#[test]
	fn stencil_gpu_values_name_choices() {
		assert_eq!(parse_preference("high-performance").ok(), Some(Some(GpuChoice::Discrete)));
		assert_eq!(parse_preference("low-power").ok(), Some(Some(GpuChoice::Integrated)));
		assert_eq!(parse_preference(" cpu\n").ok(), Some(Some(GpuChoice::Cpu)));
		assert_eq!(parse_preference("  ").ok(), Some(None));
		assert!(matches!(
			parse_preference("warp"),
			Err(GpuEnvError::Preference(value)) if value == "warp"
		));
	}

	#[test]
	fn switches_force_on_off_or_nothing() {
		assert_eq!(parse_forced(Some("1")), Some(true));
		assert_eq!(parse_forced(Some("true")), Some(true));
		assert_eq!(parse_forced(Some("0")), Some(false));
		assert_eq!(parse_forced(Some("false")), Some(false));
		assert_eq!(parse_forced(Some("bogus")), None);
		assert_eq!(parse_forced(None), None);
	}
}
