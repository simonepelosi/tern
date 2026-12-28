//! Tern as a [`stencil_window::App`] on every target.
//!
//! The `#[app]` of [`boot`]: natively the window, headless runs and the command
//! line ([`super::world`]), in a browser tab the web client (`crate::web`),
//! with the same identity and extensions (but the web views and devtools, which
//! a page has none of).

use super::Tern;

/// Device opening races app boot. Register the shader kinds here too, before
/// the device-opening thread compiles them (`Gpu::warm`), including effects
/// normally registered only when first shown.
#[cfg(windows)]
pub(crate) fn register_shaders() {
	stencil_effects::gpu::register();
	super::monochrome::kinds();
	super::retro::kinds();
	super::drain::kind();
	super::power_off::filter();
	super::colors::shader();
	tern_clawdi::render::outline::filter();
	stencil_model::register_pipelines();
}

/// Tern's native boot ([`super::world::boot`]); a browser tab boots through
/// `crate::web::boot` instead.
///
/// # Errors
/// As [`super::world::boot`].
#[stencil_window::app(
	name = "tern",
	id = "so.stencil.tern",
	display_name = "Tern",
	icon = "../../assets/icon/tern",
	world = super::world::World,
	window = super::window::options,
	help = super::world::HELP,
	argv = super::world::exec_argv,
	value_flags = ["--dir"],
	default_shots = ["single", "split", "palette", "find", "tabs"],
	appearances = [false, true],
	goldens = "goldens",
	state = Tern::state,
	gpu_options = crate::gpu::options,
	extensions = [
		stencil_kit::chrome::Chrome,
		#[cfg(any(target_os = "macos", target_os = "linux", windows))]
		super::clawdi::Commands,
		super::termlinks::Interrupts,
		#[cfg(native)]
		stencil_webview::WebViews,
		#[cfg(all(feature = "devtools", native))]
		stencil_devtools::Devtools::new().shortcut(false),
		stencil_window::system::Integration,
		stencil_spelling::Spelling,
		stencil_secrets::Accounts,
	],
	plugins = [
		stencil_effects::Effects,
		super::monochrome::Monochrome,
		super::retro::Retro,
		super::drain::Drain,
		stencil_markdown_view::Markdown,
		stencil_model::Models,
		stencil_ui_loaders::Files,
	],
	trace = crate::trace,
	control_sources = [crate::daemon::ctl::PANE],
	bundle = super::world::BUNDLE,
	web_views = super::world::WEB_VIEWS,
	web_boot = crate::web::boot
)]
pub fn boot(args: &[String], mode: stencil_window::Mode) -> Result<Tern, String> {
	super::world::boot(args, mode)
}
