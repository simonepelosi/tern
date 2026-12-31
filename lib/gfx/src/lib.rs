//! Renderer and compositor: primitives, glyph atlas, layers, effects,
//! backdrop filters, offscreen targets and readback, drawn through gfx's
//! own GPU layer ([`gpu`]) on the system's graphics API.
//!
//! A [`Scene`] is a display list in logical (CSS) px. [`Renderer`] replays it
//! at a device scale onto a [`Surface`] or into an [`Image`]. All color math
//! happens on sRGB-encoded, premultiplied values (the way browsers blend), so
//! every target is a non-sRGB 8-bit format and nothing is linearized.
//!
//! On macOS an engine's GPU buffer (an `IOSurface`) is drawn as an image
//! without a copy (`ExternalImage`, `Renderer::import_image`), handed back
//! once the GPU ran every frame that may read it.
//!
//! [`Path`] fills, strokes and clips retain Bézier outlines and evaluate
//! coverage at the final device scale. A [`DeferredRaster`] produces pixels
//! for just the requested region and density, or supplies a [`Turbulence`]
//! noise shader to evaluate on the GPU.
//!
//! Apps extend the vocabulary without patching gfx: registered filter passes
//! ([`Filter::Custom`], [`register_filter`], [`Renderer::register_filter`]),
//! spatial ones among them sampling in the layer's plane ([`Spatial`]),
//! registered paint kinds encoding their own records ([`Paint::Custom`],
//! [`register_paint`], [`Renderer::register_paint`], [`PaintRecord`]) and,
//! with the `custom-gpu` feature, external render nodes (`RenderNode`,
//! `Scene::node`) rendered offscreen (3D views: `stencil-model`) and
//! composited like images. `stencil-effects` registers its ripple,
//! variable blur, snapshot warp, dissolve, color field and perimeter paint
//! this way.
//!
//! # Adapter and backend
//!
//! Each system draws through its own API ([`gpu::Native`]): Metal on macOS
//! and iOS, Direct3D 11 on Windows (Vulkan, then OpenGL, where Direct3D 11
//! lists no adapter), the browser's WebGPU on the web, and on Linux and
//! Android Vulkan or OpenGL, whichever the adapter draws better with.
//!
//! [`Gpu::open_with_options`] draws on a GPU wherever one runs the renderer:
//! a hardware adapter (discrete or integrated) beats a software one
//! (llvmpipe, lavapipe, WARP, any adapter of the CPU kind), whatever its
//! API. On Linux automatic selection tries even software before a driver
//! known to have crashed. When the chosen adapter refuses a device, the
//! next one in line opens instead.
//!
//! An adapter runs the renderer when its vertex and fragment shaders each
//! read three storage buffers (the frame's primitives, composites and data
//! rows): Metal, Vulkan and Direct3D 11 (feature level `11_0`) always have
//! them, OpenGL from 4.3 and OpenGL ES from 3.1 where the driver offers
//! them to vertex shaders too. Where fragment shaders read a fourth
//! ([`gpu::Caps::fragment_storage`]), the paths a renderer draws again stay
//! in a buffer on the GPU across frames; elsewhere (some OpenGL ES 3.1
//! phones) every frame carries the paths it draws, and draws the same
//! pixels.
//!
//! On Linux an Intel integrated GPU (vendor `0x8086`) draws with GL rather
//! than Vulkan by default: Mesa's Vulkan driver took 100–250 ms of GPU time
//! per frame on a Gen9 Iris Plus 655 where GL took 3 ms. Vulkan draws where
//! the GPU has no GL adapter or its GL device fails. NVK on a Kepler GPU gives
//! way to GL the same way, since it draws text wrong.
//!
//! `STENCIL_GPU_API` (`d3d11`, `vulkan`, `gl`, or several in a comma list
//! in order of preference) names the APIs outright on Linux, Android and
//! Windows: only theirs draw, with none of these driver defaults, though
//! hardware still beats software among them (`STENCIL_GPU_API=vulkan` on
//! Windows draws with Vulkan, `gl` with OpenGL; `d3d11`, or no variable,
//! keeps Direct3D 11). [`GpuChoice`] picks the GPU, not its API;
//! [`GpuOptions::prefer`] puts an app's API first, the others staying next in
//! line. The log
//! names the adapter, its API and why it was chosen,
//! at info level.

mod atlas;
mod bins;
mod bridge;
mod canvas;
mod custom;
mod damage;
mod deferred;
#[cfg(native)]
mod device_use;
mod discard;
#[cfg(target_os = "macos")]
mod external;
mod filter_graph;
mod glass;
pub mod gpu;
mod gpu_types;
mod gradient;
mod i18n;
mod image;
mod limits;
mod memory;
#[cfg(feature = "custom-gpu")]
mod node;
mod options;
mod path;
mod plan;
pub mod presentation;
mod raster;
mod renderer;
mod scene;
mod scope;
mod sense;
mod shader_patch;
mod slots;
mod surface;
mod timing;
mod turbulence;
mod turbulence_render;
#[cfg(wasm)]
mod web_background;

use std::sync::Arc;

pub use atlas::AtlasGeometry;
pub use bins::BinDisc;
pub use bridge::{BoxBridge, BridgeAxis};
pub use custom::{
	FilterDesc, FilterKind, MAX_FILTER_PARAMS, MAX_SPATIAL_PARAMS, PaintDesc, PaintEncode,
	PaintFill, PaintKind, PaintRecord, Spatial, register_filter, register_paint,
};
pub(crate) use deferred::{DeferredGrid, deferred_grid};
pub use deferred::{DeferredImage, DeferredRaster, deferred_id};
#[cfg(native)]
pub use device_use::{DeviceUse, finish_device_uses};
#[cfg(target_os = "macos")]
pub use external::ExternalImage;
pub use filter_graph::{
	FilterChannel, FilterColorSpace, FilterComposite, FilterEdge, FilterGraph, FilterInput,
	FilterKernel, FilterLight, FilterMorphology, FilterNode, FilterOp, FilterTransfer,
};
pub use glass::Glass;
pub use gpu::Error;
pub use gradient::{AlphaInterpolation, Gradient, GradientColorSpace, GradientGeometry, Spread};
pub use image::{Image, ImageData, ImageFormat, ImageRegion};
pub use memory::{CanvasMemory, FragmentMemory, Memory};
#[cfg(all(windows, feature = "custom-gpu"))]
pub use node::register_node_pipelines;
#[cfg(feature = "custom-gpu")]
pub use node::{NodeEncode, NodeState, NodeUpload, RenderNode};
pub use options::RenderOptions;
pub use path::{Edges, PreparedStroke, prepare_stroke, stretch};
pub use plan::filter_margin;
pub use raster::{axis_aligned, raster_scale, raster_stretch, transform_scale};
#[cfg(native)]
pub use renderer::PendingImage;
pub use renderer::{PreparedImage, Renderer};
pub use scene::{
	BackdropScope, BlendMode, Dash, Filter, Fragment, FragmentId, GlyphEffect, GlyphFormat,
	GlyphImage, GlyphInstance, GlyphKey, GlyphScene, GlyphSource, ImageId, ImageLease, Layer,
	LayerOutputClip, LineStyle, Mask, Mesh, MeshVertex, Paint, Radii, RecordedCommand,
	RepeatDrawing, Sampling, Scene, Shadow, Shape, ShapeSet, Stop, StrokeAlign, Tile, Vibrancy,
	VibrancyLevel,
};
pub use scope::ErrorScope;
pub use sense::{BackdropStats, Sense, SenseSink, Sensed};
pub use shader_patch::patch_wgsl;
#[cfg(feature = "shader-patch")]
pub use shader_patch::{ShaderPatch, set_shader_patch};
pub use slots::{SlotId, SlotValue};
pub use stencil_math::{Insets, Rect, Size, Vec2};
pub use stencil_path::{FillRule, LineCap, LineJoin, Path, PathBuilder, StrokeStyle};
pub use surface::{PresentationMode, Presented, Surface};
pub use timing::FrameTimings;
pub use turbulence::{Turbulence, TurbulenceColorMatrix, TurbulenceDesc};
/// Keeps what the GPU's API compiles in `dir` between launches.
///
/// That is FXC's bytecode on Direct3D 11 (seconds for the large shaders),
/// the driver's pipeline cache on Vulkan, its linked programs on OpenGL and
/// a binary archive of the compiled pipelines on Metal: a window's first
/// frame waited for them on every launch. Call before the device opens;
/// only the first call counts. Give each version of the app its own folder.
/// macOS keeps its apps' pipelines itself: an app sets this there only to
/// test the archive.
#[cfg(any(
	target_os = "linux",
	target_os = "android",
	windows,
	target_os = "macos",
	target_os = "ios"
))]
pub fn set_shader_cache(dir: std::path::PathBuf) {
	gpu::cache::set_dir(dir);
}

/// Whether this process's windows can be translucent.
///
/// That is, whether the device it will draw with presents through
/// `DirectComposition` (Direct3D 11) rather than only through a window's
/// redirection surface, which DWM composites opaque (Vulkan and OpenGL:
/// where `STENCIL_GPU_API` names them, or Direct3D 11 lists no adapter).
///
/// Answered before a device exists, for a host creating windows that must
/// know whether to give them a redirection surface (`stencil-window` sets
/// `WindowOptions::opaque` from it). Computed once per process; the adapter
/// listing it makes is handed to the first device opening, so asking costs
/// a launch nothing it would not spend anyway, beyond waiting for that
/// listing.
#[cfg(windows)]
#[must_use]
pub fn translucent_windows() -> bool {
	static TRANSLUCENT: std::sync::LazyLock<bool> =
		std::sync::LazyLock::new(|| gpu::d3d11::translucent_windows(instance().validate));
	*TRANSLUCENT
}

/// Which device draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuChoice {
	/// The system's pick: the discrete GPU (the display-driving one first),
	/// but on a hybrid laptop (Windows and Linux: Optimus or switchable
	/// graphics, where the integrated GPU drives the display and the discrete
	/// GPU drives none) the integrated one, so the discrete GPU sleeps; when
	/// the discrete GPU drives a display too, it draws. The Intel one on Intel
	/// Macs that pair it with an AMD
	/// GPU. Adapters whose [`GpuInfo::name`] is in `avoid` (ones that hung
	/// before) are skipped: another GPU (integrated first, headless allowed)
	/// when one is left, else the CPU renderer where there is one (not on
	/// macOS, which keeps the GPU that hung). [`Self::Discrete`] still asks
	/// for the discrete GPU.
	Auto {
		/// Names of adapters not to draw on.
		avoid: Vec<String>,
	},
	/// The high-performance GPU, never substituted.
	Discrete,
	/// The low-power GPU, headless or not (falls back to `Auto` when there is
	/// none).
	Integrated,
	/// The CPU renderer: the system's software rasterizer (lavapipe,
	/// llvmpipe, WARP). Falls back to `Auto`, with a warning and
	/// [`GpuInfo::cpu_missing`], when there is none, as on macOS. On Linux,
	/// GL comes up on llvmpipe only when Mesa is told to rasterize in
	/// software before the process loads EGL
	/// (`stencil_platform::software_gl`).
	Cpu,
}

impl Default for GpuChoice {
	/// `Auto`, avoiding nothing.
	fn default() -> Self {
		Self::Auto { avoid: Vec::new() }
	}
}

/// How a [`Gpu`] opens ([`Gpu::open_with_options`]).
///
/// The device and the driver workarounds its renderers apply. Runtimes fill it
/// from their own configuration (`stencil-window` from its environment
/// variables); the default is the automatic behaviour.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuOptions {
	/// Which device draws.
	pub choice:           GpuChoice,
	/// Drivers that crashed on earlier runs. With [`GpuChoice::Auto`] and
	/// no API preference (`STENCIL_GPU_API` or [`Self::prefer`]), try these
	/// only after all other adapters, including software.
	#[cfg(target_os = "linux")]
	pub crashed:          Vec<CrashedDriver>,
	/// The graphics API to draw with where it runs (an app's setting, such
	/// as Tern's OpenGL ES switch on Android): among the adapters of one
	/// kind of GPU its own come first, with no driver defaults, and the
	/// others stay next in line for when its device fails. `STENCIL_GPU_API`
	/// overrides it; Metal and the browser draw with their own.
	pub prefer:           Option<gpu::Api>,
	/// Per-frame arrays in a buffer per binding (`Some(true)`) or packed
	/// together (`Some(false)`); `None` splits them on `VMware`'s SVGA 3D
	/// adapter only, whose driver misreads bindings at nonzero offsets.
	pub split_frame_data: Option<bool>,
	/// Whether windows open before custom paints and rarely drawn blend modes
	/// are compiled, on Vulkan and Metal ([`Gpu::warm_background`] compiles
	/// them): `None` does so with Vulkan on Android, whose drivers take
	/// seconds for them after every update.
	pub defer_pipelines:  Option<bool>,
	/// A graphics API not to draw with, whatever else picks it: one whose
	/// device opened but could not present to the app's window (OpenGL
	/// or OpenGL ES leaves out both).
	pub without:          Option<gpu::Api>,
}

/// The device every renderer draws on. Cloning shares the device and its
/// compiled pipelines, not a renderer's mutable scene or image state.
#[derive(Clone, Debug)]
pub struct Gpu {
	/// The device, opened on the adapter [`Self::info`] describes.
	pub device:                  gpu::Device,
	/// What the adapter is, for diagnostics and settings pages.
	pub info:                    Arc<GpuInfo>,
	/// [`GpuOptions::split_frame_data`], for its renderers.
	pub(crate) split_frame_data: Option<bool>,
	/// [`GpuOptions::defer_pipelines`], decided for this device.
	defer_pipelines:             bool,
	/// The pipelines every renderer on the device starts from, the registered
	/// filters and paints included ([`Self::warm`], [`Self::pipelines`]).
	pipelines:                   Arc<parking_lot::Mutex<Option<renderer::Pipelines>>>,
	/// [`DEFERRING`] from [`Self::defer_drawables`] until the [`Self::warm`]
	/// it announces finishes, with the [`deferred_bit`] of each drawable
	/// format [`Self::warm_drawable`] left to that warm meanwhile.
	#[cfg(target_os = "linux")]
	deferred:                    Arc<std::sync::atomic::AtomicU8>,
}

/// [`Gpu::deferred`]'s bit while a warm is announced.
#[cfg(target_os = "linux")]
const DEFERRING: u8 = 1;

/// [`Gpu::deferred`]'s bit of a drawable format: the two a surface takes.
#[cfg(target_os = "linux")]
const fn deferred_bit(format: gpu::Format) -> Option<u8> {
	match format {
		gpu::Format::Bgra8 => Some(2),
		gpu::Format::Rgba8 => Some(4),
		_ => None,
	}
}

/// The adapter a [`Gpu`] renders on, as diagnostics and settings pages
/// report it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuInfo {
	/// The adapter's name ("Apple M3 Max", "llvmpipe (LLVM 17.0.6, 256
	/// bits)").
	pub name:        String,
	/// The graphics API it is driven through ("Metal", "Vulkan", "OpenGL",
	/// "OpenGL ES", "Direct3D 11", "WebGPU").
	pub backend:     &'static str,
	/// The driver's name and version, empty when the API does not say.
	pub driver:      String,
	/// The adapter rasterizes on the CPU ([`is_software`]): every frame
	/// costs CPU time and effects such as backdrop blurs are slow.
	pub software:    bool,
	/// The adapter is the CPU renderer by choice ([`GpuChoice::Cpu`], or
	/// `Auto` avoiding every GPU), not for want of a GPU driver; `software`
	/// too.
	pub cpu:         bool,
	/// The CPU renderer was asked for ([`GpuChoice::Cpu`]) but the system
	/// has none (on Linux, neither Mesa's lavapipe nor its llvmpipe), so this
	/// adapter, the system's pick, draws instead.
	pub cpu_missing: bool,
}

/// A driver that crashed, identified exactly as [`GpuInfo`] reports it.
/// Another API on the same GPU, or a driver update, gets a fresh chance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashedDriver {
	/// The adapter's [`GpuInfo::name`].
	pub name:    String,
	/// The graphics API's [`GpuInfo::backend`].
	pub backend: String,
	/// The driver's name and version ([`GpuInfo::driver`]).
	pub driver:  String,
}

impl From<&gpu::AdapterInfo> for CrashedDriver {
	fn from(info: &gpu::AdapterInfo) -> Self {
		Self {
			name:    info.name.clone(),
			backend: info.api.name().to_owned(),
			driver:  info.driver.trim().to_owned(),
		}
	}
}

impl From<&GpuInfo> for CrashedDriver {
	fn from(info: &GpuInfo) -> Self {
		Self {
			name:    info.name.clone(),
			backend: info.backend.to_owned(),
			driver:  info.driver.clone(),
		}
	}
}

impl GpuInfo {
	/// Describes `info`.
	#[must_use]
	pub fn of(info: &gpu::AdapterInfo) -> Self {
		Self {
			name:        info.name.clone(),
			backend:     info.api.name(),
			driver:      info.driver.trim().to_owned(),
			software:    is_software(info.kind, &info.name),
			cpu:         false,
			cpu_missing: false,
		}
	}
}

impl std::fmt::Display for GpuInfo {
	/// `name (backend, driver)`.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{} ({}", self.name, self.backend)?;
		if !self.driver.is_empty() {
			write!(f, ", {}", self.driver)?;
		}
		f.write_str(")")
	}
}

/// The adapters [`pick`] settled on, in the order their devices open.
struct Picked {
	/// The adapter to draw on.
	first:       Candidate,
	/// The ones to try in turn when an earlier one refuses a device.
	rest:        Vec<Candidate>,
	/// The CPU renderer, deliberately ([`GpuInfo::cpu`]).
	cpu:         bool,
	/// The CPU renderer was asked for, but none exists
	/// ([`GpuInfo::cpu_missing`]).
	cpu_missing: bool,
	/// GL's adapters, when they were not listed as they could not come
	/// first ([`gl_decides`]): `rest` holds Vulkan's alone.
	#[cfg(target_os = "linux")]
	gl_later:    Option<GlLater>,
}

/// An adapter [`pick`] may draw on.
struct Candidate {
	adapter: gpu::Adapter,
	/// Why it draws, for the log.
	reason:  Reason,
}

/// Why [`pick`] draws on an adapter, as the log says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
	any(target_os = "macos", wasm),
	allow(dead_code, reason = "only `rank` makes most of them, and not on Metal or WebGPU")
)]
enum Reason {
	/// The best adapter among the APIs `STENCIL_GPU_API` names.
	Forced,
	/// The best adapter of the API the app prefers ([`GpuOptions::prefer`]).
	Preferred,
	/// The best hardware adapter.
	Hardware,
	/// GL rather than Vulkan on an Intel integrated GPU (Linux).
	IntelGl,
	/// Vulkan on an Intel integrated GPU with no usable hardware GL adapter.
	IntelNoGl,
	/// GL rather than Mesa's NVK on a Kepler GPU (Linux).
	NvkKepler,
	/// NVK on a Kepler GPU with no usable hardware GL adapter.
	NvkNoGl,
	/// The next in line after an adapter that refused a device.
	Fallback,
	/// No API offers a hardware adapter that runs the renderer.
	Software,
	/// The CPU renderer, as asked ([`GpuChoice::Cpu`]).
	Cpu,
	/// In place of a GPU that hung before ([`GpuChoice::Auto`]'s `avoid`).
	AvoidHung,
	/// The system's pick: Metal's or the browser's.
	#[cfg(any(target_os = "macos", wasm))]
	System,
}

impl std::fmt::Display for Reason {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::Forced => "STENCIL_GPU_API names its api",
			Self::Preferred => "the app prefers its graphics api",
			Self::Hardware => "the preferred hardware adapter",
			Self::IntelGl => "Intel integrated GPUs draw with OpenGL on Linux",
			Self::IntelNoGl => "Intel integrated GPU without a usable OpenGL adapter",
			Self::NvkKepler => "NVK draws text wrong on Kepler GPUs; OpenGL instead",
			Self::NvkNoGl => "NVK on a Kepler GPU without a usable OpenGL adapter",
			Self::Fallback => "the adapter before it refused a device",
			Self::Software => "no hardware adapter runs the renderer",
			Self::Cpu => "the cpu renderer, as asked",
			Self::AvoidHung => "avoiding a gpu that hung before",
			#[cfg(any(target_os = "macos", wasm))]
			Self::System => "the system's pick",
		})
	}
}

/// Graphics APIs in an order of preference: what `STENCIL_GPU_API` names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Apis {
	/// Per API (by its discriminant): its place in the list from 1, 0 when
	/// unnamed.
	places: [u8; 6],
}

impl Apis {
	/// Whether `api` is among them.
	const fn contains(self, api: gpu::Api) -> bool {
		self.places[api as usize] != 0
	}

	/// The place of `api` in the order (an unnamed one last).
	#[cfg(any(not(any(target_os = "macos", wasm)), test))]
	const fn place(self, api: gpu::Api) -> u8 {
		match self.places[api as usize] {
			0 => u8::MAX,
			place => place,
		}
	}

	/// The APIs `names` lists (`d3d11`, `vulkan`, `gl`, `metal`, `webgpu`,
	/// separated by commas), in its order; `None` when it names none. An
	/// unknown name is warned of and skipped.
	fn named(names: &str) -> Option<Self> {
		let mut apis = Self::default();
		let mut place = 0;
		for name in names.split(',') {
			let named: &[gpu::Api] = match name.trim().to_ascii_lowercase().as_str() {
				"d3d11" => &[gpu::Api::Direct3D11],
				"vulkan" => &[gpu::Api::Vulkan],
				"gl" => &[gpu::Api::OpenGl, gpu::Api::OpenGlEs],
				"metal" => &[gpu::Api::Metal],
				"webgpu" => &[gpu::Api::WebGpu],
				"" => continue,
				other => {
					tracing::warn!(
						name = other,
						"STENCIL_GPU_API names a graphics api this build does not draw with"
					);
					continue;
				},
			};
			if named.iter().all(|&api| apis.contains(api)) {
				continue;
			}
			place += 1;
			for &api in named {
				apis.places[api as usize] = place;
			}
		}
		(place != 0).then_some(apis)
	}
}

/// Whether `a` and `b` are the same graphics API, OpenGL and OpenGL ES
/// counting as one ([`GpuOptions::without`]).
fn same_api(a: gpu::Api, b: gpu::Api) -> bool {
	a == b || (a.is_gl() && b.is_gl())
}

/// The APIs `STENCIL_GPU_API` names (a comma list in order of preference):
/// read once per process, its unknown names warned of once.
fn named_apis() -> Option<Apis> {
	static NAMED: std::sync::LazyLock<Option<Apis>> = std::sync::LazyLock::new(|| {
		std::env::var("STENCIL_GPU_API")
			.ok()
			.and_then(|names| Apis::named(&names))
	});
	*NAMED
}

/// The adapters for `options` among those an instance of `desc` finds.
///
/// # Errors
/// [`Error::Adapter`] when none runs the renderer.
#[cfg_attr(
	wasm,
	expect(clippy::future_not_send, reason = "WebGPU handles are JS objects of the page's thread")
)]
async fn pick(desc: gpu::InstanceDesc, options: GpuOptions) -> Result<Picked, Error> {
	let GpuOptions { choice, without, .. } = options;
	// `STENCIL_GPU_API=vulkan,gl` (a comma list) picks the APIs outright, in
	// its order, with no driver defaults ([`rank`]): an escape hatch for
	// drivers that open but draw wrong or slowly.
	let forced = named_apis();
	let kept = |adapter: &gpu::Adapter| kept(adapter.info().api, forced, without);
	#[cfg(not(any(target_os = "macos", wasm)))]
	let mut policy = Policy {
		forced,
		prefer: options.prefer,
		linux: cfg!(target_os = "linux"),
		..Policy::default()
	};
	#[cfg(target_os = "linux")]
	{
		policy.display_gpus = display_gpus();
		policy.note_crashes(&choice, options.crashed);
	}
	// Starting EGL costs a launch tens of milliseconds (and Mesa's EGL a GL
	// context on whatever GPU the display runs on), so GL's adapter is only
	// listed where it could come first, or once a device failed to open.
	#[cfg(target_os = "linux")]
	let (mut adapters, without_gl) = {
		let mut adapters = gpu::Adapter::list_vulkan(desc).await;
		adapters.retain(kept);
		let infos: Vec<gpu::AdapterInfo> = adapters
			.iter()
			.map(|adapter| adapter.info().clone())
			.collect();
		let displays = &policy.display_gpus;
		let without_gl =
			!gl_decides(&infos, &choice, &policy, without, || gl_hybrid(&infos, displays));
		if !without_gl {
			let mut gl = gpu::Adapter::list_gl(desc).await;
			gl.retain(kept);
			adapters.append(&mut gl);
		}
		(adapters, without_gl)
	};
	#[cfg(not(target_os = "linux"))]
	let (mut adapters, without_gl) = {
		let mut adapters = gpu::Adapter::list(desc).await;
		adapters.retain(kept);
		(adapters, false)
	};
	let mut cpu_missing = false;
	if choice == GpuChoice::Cpu {
		let software = adapters
			.iter()
			.position(|adapter| is_software(adapter.info().kind, &adapter.info().name));
		if let Some(at) = software {
			let adapter = adapters.swap_remove(at);
			return Ok(Picked {
				first: Candidate { adapter, reason: Reason::Cpu },
				rest: Vec::new(),
				cpu: true,
				cpu_missing: false,
				#[cfg(target_os = "linux")]
				gl_later: None,
			});
		}
		cpu_missing = true;
		#[cfg(target_os = "linux")]
		tracing::warn!(
			"the cpu renderer is unavailable: no software rasterizer (Mesa's lavapipe or llvmpipe) \
			 answered; install Mesa's Vulkan drivers (mesa-vulkan-drivers on Debian, Ubuntu and \
			 Fedora, vulkan-swrast on Arch); drawing on the system's pick"
		);
		#[cfg(not(target_os = "linux"))]
		tracing::warn!("the cpu renderer is unavailable; drawing on the system's pick");
	}
	if adapters.is_empty() {
		return Err(Error::Adapter(
			stencil_i18n::tr!("error.no_graphics_driver_runs_the_renderer").into_owned(),
		));
	}
	#[cfg(not(target_os = "linux"))]
	let _ = without_gl;
	#[cfg(any(target_os = "macos", wasm))]
	let (first, rest, cpu) = {
		// The system's pick comes first.
		#[cfg(target_os = "macos")]
		let at = choose_metal(&adapters, &choice).unwrap_or(0);
		#[cfg(not(target_os = "macos"))]
		let at = 0;
		let adapter = adapters.swap_remove(at);
		(Candidate { adapter, reason: Reason::System }, Vec::new(), false)
	};
	#[cfg(not(any(target_os = "macos", wasm)))]
	let (first, rest, cpu) = {
		let infos: Vec<gpu::AdapterInfo> = adapters
			.iter()
			.map(|adapter| adapter.info().clone())
			.collect();
		let mut order = order_for_choice(&infos, &choice, &mut policy);
		let cpu = match &choice {
			GpuChoice::Auto { avoid } => avoid_hung(avoid, &infos, &mut order, &policy),
			_ => false,
		};
		let mut adapters: Vec<Option<gpu::Adapter>> = adapters.into_iter().map(Some).collect();
		let mut order = order.into_iter().filter_map(|(at, reason)| {
			let adapter = adapters.get_mut(at)?.take()?;
			Some(Candidate { adapter, reason })
		});
		let Some(first) = order.next() else {
			return Err(Error::Adapter(
				stencil_i18n::tr!("error.no_graphics_driver_runs_the_renderer").into_owned(),
			));
		};
		let rest = order.collect();
		if first.reason == Reason::NvkNoGl {
			tracing::warn!(
				nvk = %first.adapter.info().name,
				"NVK on a Kepler GPU draws text wrong, but no OpenGL adapter can take over"
			);
		}
		(first, rest, cpu)
	};
	Ok(Picked {
		first,
		rest,
		cpu,
		cpu_missing,
		#[cfg(target_os = "linux")]
		gl_later: without_gl.then_some(GlLater { desc, policy, without }),
	})
}

/// Whether [`pick`] keeps an adapter of `api`: one of the `forced` APIs
/// (`STENCIL_GPU_API`), if named, and not `without`.
fn kept(api: gpu::Api, forced: Option<Apis>, without: Option<gpu::Api>) -> bool {
	forced.is_none_or(|forced| forced.contains(api))
		&& without.is_none_or(|without| !same_api(api, without))
}

/// What lists GL's adapters after [`pick`] left them out ([`gl_decides`]):
/// once the first adapter refused a device, they join the rest in line.
#[cfg(target_os = "linux")]
struct GlLater {
	desc:    gpu::InstanceDesc,
	policy:  Policy,
	without: Option<gpu::Api>,
}

#[cfg(target_os = "linux")]
impl GlLater {
	/// The adapters in line after `failed` (the first, which refused a
	/// device), `rest` with GL's: ranked together as [`pick`] ranks a
	/// listing of both APIs, Vulkan's first in the order it gave them.
	async fn rest(self, failed: &gpu::AdapterInfo, rest: Vec<Candidate>) -> Vec<Candidate> {
		let Self { desc, policy, without } = self;
		let mut gl = gpu::Adapter::list_gl(desc).await;
		gl.retain(|adapter| kept(adapter.info().api, policy.forced, without));
		if gl.is_empty() {
			return rest;
		}
		let infos: Vec<gpu::AdapterInfo> = std::iter::once(failed.clone())
			.chain(
				rest
					.iter()
					.map(|candidate| candidate.adapter.info().clone()),
			)
			.chain(gl.iter().map(|adapter| adapter.info().clone()))
			.collect();
		let mut adapters: Vec<Option<gpu::Adapter>> = std::iter::once(None)
			.chain(rest.into_iter().map(|candidate| Some(candidate.adapter)))
			.chain(gl.into_iter().map(Some))
			.collect();
		after_failed(&infos, &policy)
			.into_iter()
			.filter_map(|(at, reason)| {
				let adapter = adapters.get_mut(at)?.take()?;
				Some(Candidate { adapter, reason })
			})
			.collect()
	}
}

/// [`rank`]'s order of `adapters` without the first of them, which refused
/// a device: the rest are fallbacks, or software.
#[cfg(any(target_os = "linux", test))]
fn after_failed(adapters: &[gpu::AdapterInfo], policy: &Policy) -> Vec<(usize, Reason)> {
	rank(adapters, policy)
		.into_iter()
		.filter(|&(at, _)| at != 0)
		.map(|(at, reason)| {
			let reason = if reason == Reason::Software {
				reason
			} else {
				Reason::Fallback
			};
			(at, reason)
		})
		.collect()
}

/// Whether the Vulkan listing is hybrid already or GL could make it so.
#[cfg(target_os = "linux")]
fn gl_hybrid(vulkan: &[gpu::AdapterInfo], displays: &[DisplayOwner]) -> bool {
	let drives = drives_display(vulkan, displays);
	let hardware = |info: &gpu::AdapterInfo| !is_software(info.kind, &info.name);
	// A discrete GPU driving a display keeps the window on it: the integrated
	// GPU beside it is not the hybrid case GL is listed for.
	if vulkan
		.iter()
		.any(|info| info.kind == gpu::AdapterKind::Discrete && hardware(info) && drives(info))
	{
		return false;
	}
	displays
		.iter()
		.any(|gpu| gpu.vendor.is_some_and(gpu::gl::names_vendor))
		|| hybrid(vulkan, drives)
}

/// Whether GL's adapter, listed beside `vulkan` (Vulkan's adapters that
/// [`pick`] keeps), could change which adapter comes first for `choice`.
///
/// GL lists one adapter at most: never a discrete one ([`gpu::gl`] tells
/// integrated GPUs from their strings and nothing else), and of a vendor its
/// strings name ([`gpu::gl::names_vendor`]). So it cannot come before a
/// hardware discrete Vulkan adapter unless GL is asked for (`forced`,
/// `prefer`), integrated GPUs come first (`GpuChoice::Integrated`, or a
/// hybrid system, which GL's adapter makes one only as an integrated GPU of
/// a display-driving vendor while no discrete GPU drives a display),
/// Linux's defaults hand that adapter to GL
/// ([`rank`]'s NVK on Kepler), or it is avoided (a hang or a driver
/// crash). `GpuChoice::Cpu` needs GL only for llvmpipe, where Vulkan has
/// no lavapipe.
#[cfg(any(target_os = "linux", test))]
fn gl_decides(
	vulkan: &[gpu::AdapterInfo],
	choice: &GpuChoice,
	policy: &Policy,
	without: Option<gpu::Api>,
	could_be_hybrid: impl FnOnce() -> bool,
) -> bool {
	let Policy { forced, prefer, .. } = *policy;
	let named =
		|forced: Apis| forced.contains(gpu::Api::OpenGl) || forced.contains(gpu::Api::OpenGlEs);
	if without.is_some_and(gpu::Api::is_gl) || forced.is_some_and(|forced| !named(forced)) {
		return false;
	}
	if forced.is_some() || prefer.is_some_and(gpu::Api::is_gl) {
		return true;
	}
	let software = |info: &gpu::AdapterInfo| is_software(info.kind, &info.name);
	let avoid = match choice {
		GpuChoice::Cpu => return !vulkan.iter().any(software),
		GpuChoice::Integrated => return true,
		GpuChoice::Discrete => &[][..],
		GpuChoice::Auto { avoid } => {
			if could_be_hybrid() {
				return true;
			}
			avoid.as_slice()
		},
	};
	let Some(&(top, _)) = rank(vulkan, policy).first() else {
		return true;
	};
	let top = &vulkan[top];
	top.kind != gpu::AdapterKind::Discrete
		|| software(top)
		|| is_nvk_kepler(top.api, &top.name)
		|| avoid.contains(&top.name)
		|| policy.crashed(top)
}

/// Whether `adapters` are a hybrid system's (a laptop with Optimus or
/// switchable graphics): a discrete GPU beside an integrated one that
/// `drives` the display, with the discrete GPU driving none.
/// [`GpuChoice::Auto`] draws on the integrated GPU there: a terminal needs
/// none of the discrete one's power, which would otherwise stay awake (and
/// warm) the whole time Tern runs, every frame copied over to the integrated
/// GPU's display. When the discrete GPU drives a display too, it draws: every
/// frame crossing back to it would be the slower path.
#[cfg(any(target_os = "linux", windows, test))]
fn hybrid(adapters: &[gpu::AdapterInfo], drives: impl Fn(&gpu::AdapterInfo) -> bool) -> bool {
	let hardware = |info: &gpu::AdapterInfo| !is_software(info.kind, &info.name);
	let drives_hardware = |info: &gpu::AdapterInfo| hardware(info) && drives(info);
	adapters
		.iter()
		.any(|info| info.kind == gpu::AdapterKind::Discrete && hardware(info))
		&& adapters
			.iter()
			.any(|info| info.kind == gpu::AdapterKind::Integrated && drives_hardware(info))
		&& !adapters
			.iter()
			.any(|info| info.kind == gpu::AdapterKind::Discrete && drives_hardware(info))
}

/// A GPU that drives a display, identified as finely as the platform reports
/// it: PCI address, then model (vendor and device id).
#[cfg(any(target_os = "linux", windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisplayOwner {
	vendor: Option<u32>,
	device: Option<u32>,
	pci:    Option<gpu::PciAddress>,
}

/// Whether an adapter draws a display one of `displays` describes.
///
/// PCI addresses decide when both sides know them. Without them, a matching
/// model (vendor and device id) or vendor counts only when it is unambiguous
/// among `adapters`, ignoring adapters a known PCI address rules out: two
/// same-model adapters with one display card are unknown, not both owners.
#[cfg(any(target_os = "linux", windows, test))]
fn drives_display<'a>(
	adapters: &'a [gpu::AdapterInfo],
	displays: &'a [DisplayOwner],
) -> impl Fn(&gpu::AdapterInfo) -> bool + 'a {
	move |info| {
		displays.iter().any(|display| {
			if let (Some(display_pci), Some(adapter_pci)) = (display.pci, info.pci_address) {
				return display_pci == adapter_pci;
			}
			let Some(display_vendor) = display.vendor else {
				return false;
			};
			if display_vendor != info.vendor {
				return false;
			}
			let pci_compatible = |other: &gpu::AdapterInfo| match (display.pci, other.pci_address) {
				(Some(display_pci), Some(adapter_pci)) => display_pci == adapter_pci,
				_ => true,
			};
			match (display.device, info.device_id) {
				(Some(display_device), Some(adapter_device)) => {
					if display_device != adapter_device {
						return false;
					}
					adapters
						.iter()
						.filter(|other| {
							other.vendor == info.vendor
								&& other.device_id == Some(display_device)
								&& pci_compatible(other)
						})
						.count()
						== 1
				},
				_ => {
					displays
						.iter()
						.filter(|other| other.vendor == Some(info.vendor))
						.count()
						== 1
						&& adapters
							.iter()
							.filter(|other| other.vendor == info.vendor && pci_compatible(other))
							.count()
							== 1
				},
			}
		})
	}
}

/// A DXGI output as the ownership rule reads it.
#[cfg(any(windows, test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct D3d11Output {
	/// Its GDI device name (`\\.\DISPLAY1`).
	pub(crate) name:     String,
	/// `DXGI_OUTPUT_DESC::AttachedToDesktop`.
	pub(crate) attached: bool,
}

/// Which adapters own a display: an attached output belongs to the first
/// adapter that lists it, once per output name — the adapter that scans it
/// out, as `stencil-screen`'s Windows output enumeration reads it.
#[cfg(any(windows, test))]
pub(crate) fn d3d11_output_owners(adapters: &[Vec<D3d11Output>]) -> Vec<bool> {
	let mut seen: Vec<&str> = Vec::new();
	adapters
		.iter()
		.map(|outputs| {
			let mut owns = false;
			for output in outputs {
				if !output.attached || seen.contains(&output.name.as_str()) {
					continue;
				}
				seen.push(&output.name);
				owns = true;
			}
			owns
		})
		.collect()
}

/// Whether a Direct3D 11 adapter owns a display. `AdapterInfo::headless` is
/// set from [`d3d11_output_owners`], so this is the same attached-output rule
/// the adapter probe applies. Exposed to tests on every host.
#[cfg(any(windows, test))]
fn d3d11_drives_display(info: &gpu::AdapterInfo) -> bool {
	info.api == gpu::Api::Direct3D11 && !info.headless
}

/// Whether an adapter owns a display on Windows: D3D11 probes know it exactly
/// through `headless`, while other APIs match the DXGI owner identities using
/// the common unambiguous model/vendor rule.
#[cfg(any(windows, test))]
fn windows_owner(
	adapters: &[gpu::AdapterInfo],
	owners: &[DisplayOwner],
	info: &gpu::AdapterInfo,
) -> bool {
	if info.api == gpu::Api::Direct3D11 {
		d3d11_drives_display(info)
	} else {
		drives_display(adapters, owners)(info)
	}
}

/// Turn DXGI's `(vendor, device)` display-owner models into [`DisplayOwner`]s.
#[cfg(any(windows, test))]
fn windows_display_owners(models: impl IntoIterator<Item = (u32, u32)>) -> Vec<DisplayOwner> {
	models
		.into_iter()
		.map(|(vendor, device)| DisplayOwner {
			vendor: Some(vendor),
			device: Some(device),
			pci:    None,
		})
		.collect()
}

/// The DXGI display-owner identities, read once.
#[cfg(windows)]
static WINDOWS_DISPLAY_MODELS: std::sync::LazyLock<Vec<DisplayOwner>> =
	std::sync::LazyLock::new(|| windows_display_owners(gpu::d3d11::display_owner_models()));

/// The GPUs that drive a display, from connected DRM connectors' cards (or
/// the `boot_vga` card when no connector identifies an owner).
#[cfg(target_os = "linux")]
fn display_gpus() -> Vec<DisplayOwner> {
	display_gpus_from(std::path::Path::new("/sys/class/drm"))
}

/// The display-driving GPUs in a `/sys/class/drm`-shaped directory: every card
/// with a connected connector, or the `boot_vga` card when no connector
/// identifies a display owner.
#[cfg(target_os = "linux")]
fn display_gpus_from(drm: &std::path::Path) -> Vec<DisplayOwner> {
	let gpus = connected_gpus(drm);
	if !gpus.is_empty() {
		return gpus;
	}
	boot_vga_gpu(drm).into_iter().collect()
}

/// The GPUs of the DRM cards under `drm` with a connected connector.
#[cfg(target_os = "linux")]
fn connected_gpus(drm: &std::path::Path) -> Vec<DisplayOwner> {
	let Ok(entries) = std::fs::read_dir(drm) else {
		return Vec::new();
	};
	let mut gpus = Vec::new();
	for entry in entries.flatten() {
		let name = entry.file_name();
		let Some(card) = name
			.to_str()
			.and_then(|name| name.split_once('-').map(|(card, _)| card))
		else {
			continue;
		};
		if !card.starts_with("card") {
			continue;
		}
		let connected = std::fs::read_to_string(entry.path().join("status"))
			.is_ok_and(|status| status.trim() == "connected");
		if !connected {
			continue;
		}
		let Some(gpu) = card_gpu(drm, card) else {
			continue;
		};
		if !gpus.contains(&gpu) {
			gpus.push(gpu);
		}
	}
	gpus
}

/// The PCI identity of the DRM card `card` under `drm`.
#[cfg(target_os = "linux")]
fn card_gpu(drm: &std::path::Path, card: &str) -> Option<DisplayOwner> {
	let device = drm.join(card).join("device");
	let vendor = std::fs::read_to_string(device.join("vendor"))
		.ok()
		.and_then(|vendor| parse_hex_id(&vendor));
	let device_id = std::fs::read_to_string(device.join("device"))
		.ok()
		.and_then(|device| parse_hex_id(&device));
	let pci = std::fs::read_to_string(device.join("uevent"))
		.ok()
		.and_then(|uevent| {
			uevent.lines().find_map(|line| {
				line
					.strip_prefix("PCI_SLOT_NAME=")
					.and_then(gpu::PciAddress::parse)
			})
		})
		.or_else(|| {
			std::fs::read_link(&device).ok().and_then(|path| {
				path
					.file_name()
					.and_then(|name| name.to_str())
					.and_then(gpu::PciAddress::parse)
			})
		});
	if vendor.is_none() && pci.is_none() {
		return None;
	}
	Some(DisplayOwner { vendor, device: device_id, pci })
}

/// A PCI id in sysfs's `0x...` form (or bare hex).
#[cfg(target_os = "linux")]
fn parse_hex_id(text: &str) -> Option<u32> {
	let text = text.trim();
	let digits = text
		.strip_prefix("0x")
		.or_else(|| text.strip_prefix("0X"))
		.unwrap_or(text);
	u32::from_str_radix(digits, 16).ok()
}

/// The GPU the firmware booted the display on: the DRM card whose `boot_vga`
/// is 1.
#[cfg(target_os = "linux")]
fn boot_vga_gpu(drm: &std::path::Path) -> Option<DisplayOwner> {
	let cards = std::fs::read_dir(drm).ok()?;
	cards.flatten().find_map(|card| {
		let name = card.file_name();
		let name = name.to_str()?;
		if !name.starts_with("card") || name.contains('-') {
			return None;
		}
		let boot = std::fs::read_to_string(card.path().join("device/boot_vga")).ok()?;
		if boot.trim() != "1" {
			return None;
		}
		card_gpu(drm, name)
	})
}

/// PCI vendor id of Intel's GPUs, as Vulkan and GL (from the vendor
/// string) report it.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
const INTEL: u32 = 0x8086;

/// How [`rank`] orders adapters.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
#[derive(Debug, Default)]
struct Policy {
	/// `STENCIL_GPU_API`'s APIs: only theirs count, in its order, without
	/// driver defaults.
	forced:       Option<Apis>,
	/// The API the app prefers ([`GpuOptions::prefer`]): first among each
	/// kind of GPU's adapters, without driver defaults; `forced` overrides it.
	prefer:       Option<gpu::Api>,
	/// Integrated GPUs before discrete ones ([`GpuChoice::Integrated`]).
	low_power:    bool,
	/// Linux's driver defaults: GL for Intel integrated GPUs and for NVK on
	/// Kepler.
	linux:        bool,
	/// Drivers to try last, including when GL joins the listing later.
	crashed:      Vec<CrashedDriver>,
	/// Display-driving Linux GPUs, from `/sys/class/drm`.
	#[cfg(target_os = "linux")]
	display_gpus: Vec<DisplayOwner>,
}

#[cfg(any(not(any(target_os = "macos", wasm)), test))]
impl Policy {
	/// Explicit device or API choices take precedence over crash history.
	#[cfg(any(target_os = "linux", test))]
	fn note_crashes(&mut self, choice: &GpuChoice, crashed: Vec<CrashedDriver>) {
		if matches!(choice, GpuChoice::Auto { .. }) && self.forced.is_none() && self.prefer.is_none()
		{
			self.crashed = crashed;
		}
	}

	/// Match [`GpuInfo::of`] without copying the adapter's strings.
	fn crashed(&self, info: &gpu::AdapterInfo) -> bool {
		self.crashed.iter().any(|entry| {
			entry.name == info.name
				&& entry.backend == info.api.name()
				&& entry.driver == info.driver.trim()
		})
	}

	/// Which adapters drive displays, matching `adapters`' indices.
	#[cfg(any(target_os = "linux", windows))]
	fn owners(&self, adapters: &[gpu::AdapterInfo]) -> Vec<bool> {
		adapters
			.iter()
			.map(|info| drives(self, adapters, info))
			.collect()
	}
}

/// Whether `info` drives a display among `adapters`.
#[cfg(target_os = "linux")]
fn drives(policy: &Policy, adapters: &[gpu::AdapterInfo], info: &gpu::AdapterInfo) -> bool {
	drives_display(adapters, &policy.display_gpus)(info)
}

/// Whether `info` drives a display among `adapters`.
#[cfg(windows)]
fn drives(_policy: &Policy, adapters: &[gpu::AdapterInfo], info: &gpu::AdapterInfo) -> bool {
	windows_owner(adapters, &WINDOWS_DISPLAY_MODELS, info)
}

/// The order to open devices on `adapters` in, as indices into it, each
/// with why it would draw.
///
/// Drivers that crashed come last. Within each group, hardware comes
/// before software ([`is_software`]). Among hardware,
/// discrete GPUs come first (integrated ones with `low_power`), then other
/// and virtual ones; ties go to the system's own API (Direct3D, Metal),
/// then Vulkan, then GL, then adapters that drive a display, then the order
/// given. With `policy.forced`
/// (`STENCIL_GPU_API`) only adapters of its APIs count, and ties go to them
/// in its order; else with `policy.prefer` ties go to its API first.
/// Otherwise, with `policy.linux`, a first Vulkan adapter on an Intel
/// integrated GPU gives way to the first hardware GL adapter of an Intel
/// GPU, and NVK on a Kepler GPU to the first hardware GL adapter; Vulkan
/// stays next in line, for when GL's device fails.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
fn rank(adapters: &[gpu::AdapterInfo], policy: &Policy) -> Vec<(usize, Reason)> {
	#[cfg(any(target_os = "linux", windows))]
	let owners = policy.owners(adapters);
	#[cfg(not(any(target_os = "linux", windows)))]
	let owners = vec![false; adapters.len()];
	rank_with_owners(adapters, policy, &owners)
}

/// The `Auto`/explicit choice's low-power state and [`rank`] order.
#[cfg(not(any(target_os = "macos", wasm)))]
fn order_for_choice(
	adapters: &[gpu::AdapterInfo],
	choice: &GpuChoice,
	policy: &mut Policy,
) -> Vec<(usize, Reason)> {
	let low_power = match choice {
		GpuChoice::Integrated => true,
		#[cfg(not(any(target_os = "linux", windows)))]
		GpuChoice::Auto { .. } => false,
		#[cfg(any(target_os = "linux", windows))]
		GpuChoice::Auto { .. } => {
			let hybrid = hybrid(adapters, |info| drives(policy, adapters, info));
			if hybrid {
				tracing::info!(
					"hybrid graphics: drawing on the integrated gpu that drives the display"
				);
			}
			hybrid
		},
		GpuChoice::Discrete | GpuChoice::Cpu => false,
	};
	policy.low_power = low_power;
	rank(adapters, policy)
}

/// [`rank`] with the display-owner flags already computed.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
fn rank_with_owners(
	adapters: &[gpu::AdapterInfo],
	policy: &Policy,
	owners: &[bool],
) -> Vec<(usize, Reason)> {
	let hardware = |info: &gpu::AdapterInfo| !is_software(info.kind, &info.name);
	let mut order: Vec<usize> = (0..adapters.len())
		.filter(|&at| {
			policy
				.forced
				.is_none_or(|forced| forced.contains(adapters[at].api))
		})
		.collect();
	order.sort_by_key(|&at| {
		let info = &adapters[at];
		let preferred = |api| policy.prefer.is_some_and(|prefer| same_api(api, prefer));
		let api = match policy.forced {
			Some(forced) => forced.place(info.api),
			None if preferred(info.api) => 0,
			None => api_order(info.api) + 1,
		};
		(
			policy.crashed(info),
			!hardware(info),
			device_order(info.kind, policy.low_power),
			api,
			!owners[at],
		)
	});
	let Some(&top) = order.first() else {
		return Vec::new();
	};
	let top = &adapters[top];
	let preferred = policy.forced.is_none()
		&& policy
			.prefer
			.is_some_and(|prefer| same_api(top.api, prefer));
	let vulkan = policy.forced.is_none()
		&& policy.prefer.is_none()
		&& policy.linux
		&& top.api == gpu::Api::Vulkan
		&& hardware(top);
	let gl = |intel: bool| {
		order.iter().position(|&at| {
			let info = &adapters[at];
			info.api.is_gl()
				&& hardware(info)
				&& (!intel || info.vendor == INTEL)
				&& policy.crashed(info) == policy.crashed(top)
		})
	};
	let (swap, reason) = if vulkan && top.vendor == INTEL && top.kind == gpu::AdapterKind::Integrated
	{
		gl(true).map_or((None, Reason::IntelNoGl), |at| (Some(at), Reason::IntelGl))
	} else if vulkan && is_nvk_kepler(top.api, &top.name) {
		gl(false).map_or((None, Reason::NvkNoGl), |at| (Some(at), Reason::NvkKepler))
	} else if policy.forced.is_some() {
		(None, Reason::Forced)
	} else if preferred {
		(None, Reason::Preferred)
	} else if hardware(top) {
		(None, Reason::Hardware)
	} else {
		(None, Reason::Software)
	};
	if let Some(at) = swap {
		let gl = order.remove(at);
		order.insert(0, gl);
	}
	order
		.into_iter()
		.enumerate()
		.map(|(n, at)| {
			let reason = if n == 0 {
				reason
			} else if hardware(&adapters[at]) {
				Reason::Fallback
			} else {
				Reason::Software
			};
			(at, reason)
		})
		.collect()
}

/// [`rank`]'s order of adapter kinds: discrete GPUs first, or integrated
/// ones when `low_power`, then other, virtual and CPU ones.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
const fn device_order(kind: gpu::AdapterKind, low_power: bool) -> u8 {
	match kind {
		gpu::AdapterKind::Integrated if low_power => 0,
		gpu::AdapterKind::Discrete if low_power => 1,
		gpu::AdapterKind::Discrete => 0,
		gpu::AdapterKind::Integrated => 1,
		gpu::AdapterKind::Other => 2,
		gpu::AdapterKind::Virtual => 3,
		gpu::AdapterKind::Cpu => 4,
	}
}

/// [`rank`]'s order of APIs for one GPU: the system's own, then Vulkan,
/// then GL.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
const fn api_order(api: gpu::Api) -> u8 {
	match api {
		gpu::Api::Direct3D11 | gpu::Api::Metal | gpu::Api::WebGpu => 0,
		gpu::Api::Vulkan => 1,
		gpu::Api::OpenGl | gpu::Api::OpenGlEs => 2,
	}
}

/// The Metal device `choice` draws on instead of the system's pick, the
/// first of `adapters` (the high-performance device); `None` keeps that.
///
/// `Discrete` (and `Cpu`, which Metal has no adapter for) keeps the system's
/// pick. `Integrated` takes the first low-power device, headless or not
/// (iMacs and Mac Pros expose their Intel GPU headless, and macOS copies its
/// frames to the display's GPU), and keeps the system's pick where there is
/// none (Apple silicon). `Auto` takes `integrated_over_amd`'s pick, else the
/// system's, unless it is in `avoid`; then a low-power device not in
/// `avoid`, headless allowed, and with none left the avoided one after all.
#[cfg(target_os = "macos")]
fn choose_metal(adapters: &[gpu::Adapter], choice: &GpuChoice) -> Option<usize> {
	let avoid = match choice {
		GpuChoice::Discrete | GpuChoice::Cpu => return None,
		GpuChoice::Integrated => &[][..],
		GpuChoice::Auto { avoid } => avoid.as_slice(),
	};
	let name = |at: usize| adapters[at].info().name.as_str();
	let system = name(0);
	let avoided = |name: &str| avoid.iter().any(|avoided| avoided == name);
	let low_power = adapters
		.iter()
		.position(|adapter| adapter.info().low_power && !avoided(&adapter.info().name));
	if *choice == GpuChoice::Integrated {
		if let Some(integrated) = low_power {
			tracing::info!(adapter = name(integrated), "drawing on the low-power gpu, as asked");
		} else {
			tracing::info!(adapter = system, "no low-power gpu; drawing on the system's pick");
		}
		return low_power;
	}
	let preferred = integrated_over_amd(adapters);
	let preferred_name = preferred.map_or(system, name);
	if !avoided(preferred_name) {
		return preferred;
	}
	if let Some(integrated) = low_power {
		tracing::info!(
			avoided = preferred_name,
			adapter = name(integrated),
			"avoiding a gpu that hung before; drawing on the integrated gpu"
		);
	} else {
		tracing::warn!(
			adapter = preferred_name,
			"no gpu but the one that hung before; drawing on it"
		);
	}
	low_power
}

/// The integrated GPU among `adapters` to draw on instead of the system's
/// pick, their first, when that is an AMD GPU (Metal names them "AMD Radeon
/// …"), on the Intel Macs that pair the two with automatic graphics
/// switching. Their AMD drivers hang under load and take the window server
/// down with them, restarting the Mac (a 2016 15-inch with a Radeon Pro 455,
/// the window's command buffers pending), while the Intel GPU drives the
/// display anyway. `None` keeps the AMD GPU: no AMD GPU, or no low-power GPU
/// that drives a display (iMacs and Mac Pros, whose Intel GPU, if exposed at
/// all, is headless and costs a copy every frame; `choose_metal` takes it
/// once the AMD GPU has hung).
#[cfg(target_os = "macos")]
fn integrated_over_amd(adapters: &[gpu::Adapter]) -> Option<usize> {
	let system = &adapters.first()?.info().name;
	if !system.starts_with("AMD") {
		return None;
	}
	let integrated = adapters.iter().position(|adapter| {
		let info = adapter.info();
		info.low_power && !info.headless
	});
	if let Some(integrated) = integrated {
		tracing::info!(
			amd = %system,
			adapter = %adapters[integrated].info().name,
			"drawing on the integrated gpu: amd drivers hang intel macs"
		);
	} else {
		tracing::debug!(amd = %system, "no integrated gpu drives a display; keeping the amd gpu");
	}
	integrated
}

/// Replaces the first adapter when [`GpuChoice::Auto`] avoids it (it hung
/// before): prefer integrated hardware, then other GPUs, then software,
/// still trying crashed drivers last. Nothing else stays in line then.
/// Returns whether it is now the CPU renderer. On macOS `choose_metal`
/// does this with Metal's device properties.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
fn avoid_hung(
	avoid: &[String],
	adapters: &[gpu::AdapterInfo],
	order: &mut Vec<(usize, Reason)>,
	policy: &Policy,
) -> bool {
	let Some(&(first, _)) = order.first() else {
		return false;
	};
	let avoided = &adapters[first].name;
	if !avoid.contains(avoided) {
		return false;
	}
	let other = order[1..]
		.iter()
		.filter_map(|&(at, _)| {
			let info = &adapters[at];
			let cpu = is_software(info.kind, &info.name);
			(cpu || !avoid.contains(&info.name)).then_some((at, cpu))
		})
		.min_by_key(|&(at, cpu)| {
			let info = &adapters[at];
			(
				policy.crashed(info),
				if cpu {
					u8::MAX
				} else {
					device_order(info.kind, true)
				},
			)
		});
	let Some((at, cpu)) = other else {
		tracing::warn!(%avoided, "avoiding a gpu that hung before, but no other adapter draws");
		return false;
	};
	let adapter = &adapters[at];
	if cpu {
		tracing::info!(
			%avoided,
			adapter = %adapter.name,
			"avoiding a gpu that hung before; no other gpu, so drawing on the cpu"
		);
	} else {
		tracing::info!(
			%avoided,
			adapter = %adapter.name,
			"avoiding a gpu that hung before; drawing on another gpu"
		);
	}
	order.clear();
	order.push((at, Reason::AvoidHung));
	cpu
}

/// Whether an adapter is Mesa's NVK Vulkan driver on a Kepler GPU (the 600
/// and 700 series), which [`rank`] puts behind GL on Linux: text drew as
/// solid boxes on a GT 710 there, while the nouveau GL driver (what Mesa
/// still gives Kepler GPUs for GL, rather than GL on NVK) draws other apps'
/// text right. NVK names devices after their chipset, `NVIDIA GeForce GT 710
/// (NVK GK208B)` (or `NVK GK20A` when the chipset is the only name), and
/// Kepler's chipsets are the `GK` ones.
#[cfg(any(not(any(target_os = "macos", wasm)), test))]
fn is_nvk_kepler(api: gpu::Api, name: &str) -> bool {
	api == gpu::Api::Vulkan && name.contains("NVK GK")
}

/// Whether an adapter rasterizes on the CPU.
///
/// That is an adapter of the CPU kind (lavapipe on Vulkan, llvmpipe on GL,
/// WARP on Direct3D), or the name of Mesa's or Google's software
/// rasterizers for drivers that report another kind, or of WARP under
/// OpenGL and Vulkan layered on Direct3D 12 (Mesa's d3d12 and Dozen drivers).
#[must_use]
pub fn is_software(kind: gpu::AdapterKind, name: &str) -> bool {
	/// Software rasterizers, lowercase.
	const NAMES: [&str; 5] =
		["llvmpipe", "lavapipe", "softpipe", "swiftshader", "microsoft basic render driver"];
	if kind == gpu::AdapterKind::Cpu {
		return true;
	}
	let name = name.to_ascii_lowercase();
	NAMES.iter().any(|software| name.contains(software))
}

impl Gpu {
	/// Builds the built-in render pipelines ahead of the first renderer: the
	/// thread that opened the device calls it, so a window's first renderer
	/// does not compile them on the main thread. Then starts building in the
	/// background, without waiting for them, the pipelines of the filters
	/// registered so far (all at once; only a frame drawing one waits for
	/// it) and, on a pool thread, the copies a frame draws into an 8-bit
	/// drawable with (its retained canvas, and the fragments composited over
	/// it as a scroll or a hoisted view first does), which frames would
	/// otherwise compile as they first need them. Direct3D compiles only
	/// phase 1 here (the core single-sample raster + swapchain copies needed
	/// for frame 1) and leaves custom paints, custom filters, liquid glass,
	/// filter graphs, turbulence, render-node models, and MSAA rasters to
	/// [`Self::warm_background`], so cold FXC compiles after an update do not
	/// keep the window hidden. Metal leaves liquid glass, filter graphs,
	/// turbulence and the filters' builds to it too:
	/// compiled cold (after an update) they take seconds on Intel Macs, which
	/// the frame first drawing them spent on the UI thread. So does Vulkan on
	/// Android, with the custom paints and rarely drawn blend modes
	/// ([`GpuOptions::defer_pipelines`]): its drivers kept windows hidden for
	/// seconds. Until [`Self::warm_background`] finishes, frames skip those
	/// effects and redraw as each lands, and one blending in a mode not built
	/// yet builds it first, so a caller of this calls it next.
	///
	/// # Errors
	/// The driver refused a pipeline every window draws with, so no window
	/// can show anything on this device; the rest is left unbuilt.
	pub fn warm(&self) -> Result<(), Error> {
		let mut pipelines = self.pipelines.lock();
		let pipes = pipelines
			.get_or_insert_with(|| renderer::Pipelines::new(&self.device, self.defer_pipelines));
		pipes.usable(&self.device)?;
		#[cfg(windows)]
		if self.api() == gpu::Api::Direct3D11 {
			// Register slots for custom filters and paints without running
			// their FXC compiles until phase 2 (`Self::warm_background`).
			pipes.sync_custom_inner(&self.device, false);
			pipes.warm_d3d11_core(&self.device);
			return Ok(());
		}
		// Filters registered before the device opened start building here,
		// in slots every renderer (`Self::pipelines`) shares, unless phase 2
		// builds them with the rest it is left.
		pipes.sync_custom_inner(&self.device, !self.defer_pipelines);
		#[cfg(native)]
		if self.api().is_gl() {
			pipes.warm_gl(&self.device);
		} else {
			pipes.warm(&self.device, &[gpu::Format::Bgra8, gpu::Format::Rgba8], false);
			// Glass, filter graphs, noise, the filters' builds and what the
			// base set defers: phase 2.
			if self.api() == gpu::Api::Metal || self.defer_pipelines {
				pipes.begin_warming();
			}
		}
		#[cfg(wasm)]
		pipes.warm(&self.device, &[gpu::Format::Bgra8, gpu::Format::Rgba8], false);
		#[cfg(target_os = "linux")]
		{
			let deferred = self.deferred.swap(0, std::sync::atomic::Ordering::AcqRel);
			for format in [gpu::Format::Bgra8, gpu::Format::Rgba8] {
				if deferred_bit(format).is_some_and(|bit| deferred & bit != 0) {
					pipes.warm(&self.device, &[format], true);
				}
			}
		}
		Ok(())
	}

	/// Phase 2: builds what [`Self::warm`] left, beside a window's first
	/// frames. A window calls it as soon as it has the device, so it can
	/// overlap the frame that opens it. On Direct3D 11 that is custom paints,
	/// custom filters, glass, SVG filter graphs, turbulence, registered
	/// render-node (3D model) pipelines and MSAA rasters; on Metal, and on
	/// Vulkan with [`GpuOptions::defer_pipelines`], glass, filter graphs,
	/// turbulence and custom filters, with that option also custom paints and
	/// rarely drawn blend modes. Builds them without holding the
	/// `self.pipelines` lock, notifying windows as each lands. No-op
	/// elsewhere.
	#[cfg(native)]
	pub fn warm_background(&self) {
		let pipes = {
			let mut pipelines = self.pipelines.lock();
			let pipes = pipelines
				.get_or_insert_with(|| renderer::Pipelines::new(&self.device, self.defer_pipelines));
			if !pipes.warming() {
				return;
			}
			#[cfg(windows)]
			pipes.sync_custom_inner(&self.device, false);
			pipes.clone()
		};
		pipes.warm_rest(&self.device);
	}

	/// Announces a [`Self::warm`] on another thread: until it finishes,
	/// [`Self::warm_drawable`] leaves a surface's format to it instead of
	/// waiting for it (a window configures its surface meanwhile).
	#[cfg(target_os = "linux")]
	pub fn defer_drawables(&self) {
		self
			.deferred
			.fetch_or(DEFERRING, std::sync::atomic::Ordering::AcqRel);
	}

	/// Starts building what frames into a drawable of `format` build as they
	/// first draw ([`Self::warm`]'s copies, and the pipelines drawing straight
	/// into it, which macOS frames never do: `Renderer::render_surface`), on
	/// a pool thread, once the device's pipelines are built.
	pub(crate) fn warm_drawable(&self, format: gpu::Format) {
		#[cfg(target_os = "linux")]
		if let Some(bit) = deferred_bit(format) {
			use std::sync::atomic::Ordering::{AcqRel, Acquire};
			let mut state = self.deferred.load(Acquire);
			while state & DEFERRING != 0 {
				match self
					.deferred
					.compare_exchange_weak(state, state | bit, AcqRel, Acquire)
				{
					Ok(_) => return,
					Err(now) => state = now,
				}
			}
		}
		if let Some(pipes) = &*self.pipelines.lock() {
			pipes.warm(&self.device, &[format], !cfg!(target_os = "macos"));
		}
	}

	/// A new renderer's pipelines: the shared ones ([`Self::warm`], built now
	/// if not yet) with the paints registered since and the slots of the
	/// filters registered since, whose builds start in the background.
	pub(crate) fn pipelines(&self) -> renderer::Pipelines {
		let mut pipelines = self.pipelines.lock();
		let pipes = pipelines
			.get_or_insert_with(|| renderer::Pipelines::new(&self.device, self.defer_pipelines));
		#[cfg(windows)]
		let spawn_filters = !(self.api() == gpu::Api::Direct3D11 && pipes.warming());
		#[cfg(not(windows))]
		let spawn_filters = true;
		pipes.sync_custom_inner(&self.device, spawn_filters);
		pipes.clone()
	}

	/// [`Self::open_with_options`] with the default options
	/// ([`GpuChoice::Auto`], avoiding nothing). The only constructor on
	/// wasm32, where the browser resolves adapter and device asynchronously.
	#[cfg_attr(
		wasm,
		expect(
			clippy::future_not_send,
			reason = "WebGPU handles are JS objects of the page's thread"
		)
	)]
	pub async fn open() -> Result<Self, Error> {
		Self::open_with_options(GpuOptions::default()).await
	}

	/// Opens the adapter `options` choose ([`GpuOptions::choice`]) and a
	/// device on it.
	///
	/// `Discrete` asks for the high-performance GPU and `Integrated` for the
	/// low-power one on dual-GPU machines; `Auto` picks as [`GpuChoice::Auto`]
	/// describes (the display-driving discrete GPU, the integrated GPU on a
	/// hybrid laptop whose discrete GPU drives no display, and the Intel GPU on
	/// Intel Macs with an AMD GPU), and skips adapters it avoids. Single-GPU
	/// machines get their only adapter either way. The browser has no
	/// environment, so the web always asks for high performance.
	///
	/// `Cpu` draws on the system's software rasterizer (lavapipe, llvmpipe,
	/// softpipe, WARP); macOS has none. Without one the system's pick draws
	/// ([`GpuInfo::cpu_missing`]).
	///
	/// Otherwise a hardware adapter beats a software one (WARP on Windows,
	/// lavapipe or llvmpipe on Linux) on any API, except that automatic
	/// selection on Linux tries drivers known to have crashed last. On Linux
	/// Intel integrated GPUs and Kepler GPUs under NVK draw with OpenGL rather
	/// than Vulkan (`rank`), unless `STENCIL_GPU_API` names the APIs. When an
	/// adapter refuses a device, the next one in line opens.
	///
	/// # Errors
	/// [`Error::Adapter`] when no adapter runs the renderer, and the last
	/// adapter's [`Error::Device`] when every one refuses a device.
	#[cfg_attr(
		wasm,
		expect(
			clippy::future_not_send,
			reason = "WebGPU handles are JS objects of the page's thread"
		)
	)]
	pub async fn open_with_options(options: GpuOptions) -> Result<Self, Error> {
		Self::open_with(
			instance(),
			options,
			#[cfg(target_os = "linux")]
			None,
		)
		.await
	}

	/// [`Self::with_options`] on the Wayland connection `display` (a
	/// `wl_display`), which windows' surfaces ([`Surface::from_wayland`]) then
	/// present to. Vulkan needs no display up front, but GL does: EGL binds
	/// its display to the connection as it starts. Offscreen rendering works
	/// either way. `opening` runs just before each device creation attempt,
	/// including fallbacks, so a crash can be attributed to its driver.
	///
	/// # Safety
	///
	/// `display` must be a live `wl_display` that outlives the device.
	///
	/// # Errors
	/// As [`Self::open_with_options`].
	#[cfg(target_os = "linux")]
	pub unsafe fn new_on_wayland(
		display: std::ptr::NonNull<std::ffi::c_void>,
		options: GpuOptions,
		opening: fn(&gpu::AdapterInfo),
	) -> Result<Self, Error> {
		let display = Some(gpu::NativeDisplay::Wayland(display));
		pollster::block_on(Self::open_with(
			gpu::InstanceDesc { display, ..instance() },
			options,
			Some(opening),
		))
	}

	/// [`Self::with_options`] on the X server connection `connection` (an
	/// `xcb_connection_t`) and its `screen`, which windows' surfaces
	/// ([`Surface::from_xcb`]) then present to. As on Wayland, GL needs the
	/// display up front (EGL's XCB platform); Vulkan does not.
	/// `opening` runs just before each device creation attempt, including
	/// fallbacks, so a crash can be attributed to its driver.
	///
	/// # Safety
	///
	/// `connection` must be a live `xcb_connection_t` that outlives the
	/// device.
	///
	/// # Errors
	/// As [`Self::open_with_options`].
	#[cfg(target_os = "linux")]
	pub unsafe fn new_on_xcb(
		connection: std::ptr::NonNull<std::ffi::c_void>,
		screen: i32,
		options: GpuOptions,
		opening: fn(&gpu::AdapterInfo),
	) -> Result<Self, Error> {
		let display = Some(gpu::NativeDisplay::Xcb(connection, screen));
		pollster::block_on(Self::open_with(
			gpu::InstanceDesc { display, ..instance() },
			options,
			Some(opening),
		))
	}

	/// [`Self::open_with_options`] among the adapters an instance of `desc`
	/// finds.
	#[cfg_attr(
		wasm,
		expect(
			clippy::future_not_send,
			reason = "WebGPU handles are JS objects of the page's thread"
		)
	)]
	async fn open_with(
		desc: gpu::InstanceDesc,
		options: GpuOptions,
		#[cfg(target_os = "linux")] opening: Option<fn(&gpu::AdapterInfo)>,
	) -> Result<Self, Error> {
		let split_frame_data = options.split_frame_data;
		let defer_pipelines = options.defer_pipelines;
		let picked = pick(desc, options).await?;
		let Picked { first, rest, cpu, cpu_missing, .. } = picked;
		#[cfg(target_os = "linux")]
		let mut gl_later = picked.gl_later;
		let mut rest = rest.into_iter();
		let mut candidate = first;
		let device = loop {
			#[cfg(target_os = "linux")]
			if let Some(opening) = opening {
				opening(candidate.adapter.info());
			}
			match candidate.adapter.open().await {
				Ok(device) => break device,
				Err(err) => {
					// GL's adapters join the rest in line.
					#[cfg(target_os = "linux")]
					if let Some(gl) = gl_later.take() {
						rest = gl
							.rest(candidate.adapter.info(), rest.collect())
							.await
							.into_iter();
					}
					let Some(next) = rest.next() else {
						return Err(err);
					};
					let (failed, next_info) = (candidate.adapter.info(), next.adapter.info());
					tracing::warn!(
						%err,
						failed = %failed.name,
						failed_api = failed.api.name(),
						adapter = %next_info.name,
						api = next_info.api.name(),
						"the gpu adapter refused a device; trying the next one"
					);
					candidate = next;
				},
			}
		};
		let reason = candidate.reason;
		let raw = device.info();
		let info = GpuInfo { cpu, cpu_missing, ..GpuInfo::of(raw) };
		tracing::info!(
			adapter = %info.name,
			backend = info.backend,
			%reason,
			driver = %info.driver,
			software = info.software,
			cpu = info.cpu,
			max_texture_size = device.caps().max_texture_size,
			timestamps = device.caps().timestamps,
			"gpu adapter"
		);
		// Without a GPU driver the system settles on a CPU rasterizer
		// (lavapipe or llvmpipe on Linux, WARP on Windows), which is easy to
		// land on by accident and makes every frame slow, so say so; the CPU
		// renderer asked for is no accident.
		if info.cpu {
			tracing::info!("drawing on the cpu: {info}");
		} else if info.software {
			tracing::warn!(
				"software rendering on {info}: no usable GPU driver, so every frame is drawn on the \
				 CPU (on Linux, install Mesa's Vulkan driver for the GPU)"
			);
		}
		// GL in place of Vulkan, where no driver default or `STENCIL_GPU_API`
		// chose it, is easy to land on by accident (no `libvulkan.so.1` on
		// the loader's path, as on NixOS).
		#[cfg(target_os = "linux")]
		if !info.software && raw.api.is_gl() && matches!(reason, Reason::Hardware | Reason::Fallback)
		{
			tracing::warn!(
				"no Vulkan device (is libvulkan.so.1 and a Vulkan driver installed?); rendering with \
				 {info}"
			);
		}
		let defer_pipelines = match device.info().api {
			gpu::Api::Vulkan => defer_pipelines.unwrap_or(cfg!(target_os = "android")),
			gpu::Api::Metal => defer_pipelines.unwrap_or(false),
			// OpenGL compiles on the thread that draws, and Direct3D 11 builds
			// its variants from shader objects phase 1 compiles anyway.
			_ => false,
		};
		Ok(Self {
			device,
			info: Arc::new(info),
			split_frame_data,
			defer_pipelines,
			pipelines: Arc::default(),
			#[cfg(target_os = "linux")]
			deferred: Arc::default(),
		})
	}

	/// Whether resources from one handle are valid on the other. Two opens
	/// of the same adapter are distinct devices; background queues are not.
	#[must_use]
	pub fn same_device(&self, other: &Self) -> bool {
		self.device.same_device(&other.device)
	}

	/// A handle for rendering off the foreground path. Call on the worker:
	/// backends with a separate queue create it here. The worker constructs
	/// its own [`Renderer`] while reusing this device's compiled pipelines.
	/// Keep its mutable render targets, buffers and streams lane-private.
	/// Finish the producer's submissions before another lane samples a
	/// prepared texture: sharing a logical device does not synchronize queues.
	#[must_use]
	pub fn background(&self) -> Self {
		Self {
			device: self.device.background(),
			info: Arc::clone(&self.info),
			split_frame_data: self.split_frame_data,
			defer_pipelines: self.defer_pipelines,
			pipelines: Arc::clone(&self.pipelines),
			#[cfg(target_os = "linux")]
			deferred: Arc::clone(&self.deferred),
		}
	}

	/// The graphics API the device draws with.
	#[must_use]
	pub fn api(&self) -> gpu::Api {
		self.device.info().api
	}

	/// Whether the device was lost: its driver removed or reset it (a hang
	/// past the system's watchdog, a driver update or crash, the GPU going
	/// away). Nothing draws on it any more; frames fail until the process
	/// opens another device.
	#[must_use]
	pub fn lost(&self) -> bool {
		self.device.lost()
	}

	/// Why the system removed the device ([`Self::lost`]), as Direct3D says
	/// (`GetDeviceRemovedReason`: hung, reset, a driver error, out of
	/// memory, ...); `None` on other APIs or while it is not removed.
	#[must_use]
	pub fn lost_reason(&self) -> Option<String> {
		self.device.lost_reason()
	}

	/// [`Self::open`], blocking the calling thread until the device is ready.
	///
	/// # Errors
	/// As [`Self::open_with_options`].
	#[cfg(native)]
	pub fn new() -> Result<Self, Error> {
		Self::with_options(GpuOptions::default())
	}

	/// [`Self::open_with_options`], blocking the calling thread until the
	/// device is ready.
	///
	/// # Errors
	/// As [`Self::open_with_options`].
	#[cfg(native)]
	pub fn with_options(options: GpuOptions) -> Result<Self, Error> {
		pollster::block_on(Self::open_with_options(options))
	}

	/// Metal command buffers that hung the GPU in this process so far (ran
	/// past its watchdog, or were ignored by macOS for that); 0 off Metal.
	#[must_use]
	pub fn hangs(&self) -> u64 {
		self.device.hangs()
	}

	/// Metal command buffers that failed in this process so far, for any
	/// reason ([`Self::hangs`] among them; iOS refuses all of an app's work
	/// in the background); 0 off Metal. Nothing a failed one carried ran:
	/// glyph uploads and canvas pixels it was to write are missing, which
	/// [`Renderer::reset_caches`] starts over from.
	#[must_use]
	pub fn failures(&self) -> u64 {
		self.device.failures()
	}

	/// Bytes of GPU memory the device holds for this process (Metal's
	/// `currentAllocatedSize`: every buffer and texture, drawables and the
	/// driver's padding included), the total [`Renderer::memory`] breaks
	/// down; `None` off Metal.
	#[must_use]
	pub fn allocated(&self) -> Option<u64> {
		self.device.allocated()
	}

	/// Blocks until the GPU has finished all submitted work. Native only:
	/// the browser cannot block on the GPU.
	#[cfg(native)]
	pub fn wait_idle(&self) {
		self.device.wait();
	}

	/// Hands the GPU the writes made since the last submission (image
	/// uploads and rewrites) without waiting. Drawing submits them; a driver
	/// that paints scenes without drawing them (a headless session) calls
	/// this, or their staging memory stays held until something draws.
	pub fn flush(&self) {
		self.device.submit([], None);
	}
}

/// How devices look for adapters: debug builds turn on the graphics API's
/// own validation where it is installed.
#[cfg_attr(
	not(target_os = "linux"),
	expect(clippy::needless_update, reason = "the display connection is a field on Linux only")
)]
fn instance() -> gpu::InstanceDesc {
	gpu::InstanceDesc { validate: cfg!(debug_assertions), ..Default::default() }
}

#[cfg(test)]
use crate as gfx;
#[cfg(test)]
#[path = "../tests/support/device.rs"]
mod test_gpu;
#[cfg(test)]
mod tests {
	use super::{
		Apis, CrashedDriver, D3d11Output, GpuChoice, GpuInfo, INTEL, Policy, Reason, after_failed,
		avoid_hung, d3d11_drives_display, d3d11_output_owners, gl_decides,
		gpu::{
			AdapterInfo,
			AdapterKind::{self, Cpu, Discrete, Integrated, Other},
			Api::{self, Direct3D11, OpenGl, OpenGlEs, Vulkan},
			PciAddress,
		},
		hybrid, is_nvk_kepler, is_software, rank, rank_with_owners, windows_owner,
	};

	/// Linux's defaults with no `STENCIL_GPU_API`, asking for high performance.
	#[cfg(target_os = "linux")]
	const LINUX: Policy = Policy {
		forced:       None,
		prefer:       None,
		low_power:    false,
		linux:        true,
		crashed:      Vec::new(),
		display_gpus: Vec::new(),
	};

	/// Linux's defaults with no `STENCIL_GPU_API`, asking for high performance.
	#[cfg(not(target_os = "linux"))]
	const LINUX: Policy = Policy {
		forced:    None,
		prefer:    None,
		low_power: false,
		linux:     true,
		crashed:   Vec::new(),
	};

	fn pci(text: &str) -> PciAddress {
		PciAddress::parse(text).expect("pci address")
	}

	#[cfg(target_os = "linux")]
	fn drm_card(
		dir: &std::path::Path,
		name: &str,
		vendor: &str,
		device: Option<&str>,
		pci: Option<&str>,
		boot: bool,
	) {
		let path = dir.join(name).join("device");
		std::fs::create_dir_all(&path).unwrap();
		if !vendor.is_empty() {
			std::fs::write(path.join("vendor"), vendor).unwrap();
		}
		if let Some(device) = device {
			std::fs::write(path.join("device"), device).unwrap();
		}
		if let Some(pci) = pci {
			std::fs::write(path.join("uevent"), format!("PCI_SLOT_NAME={pci}\n")).unwrap();
		}
		if boot {
			std::fs::write(path.join("boot_vga"), "1\n").unwrap();
		}
	}

	#[cfg(target_os = "linux")]
	fn drm_connector(dir: &std::path::Path, name: &str, status: &str) {
		std::fs::create_dir_all(dir.join(name)).unwrap();
		std::fs::write(dir.join(name).join("status"), status).unwrap();
	}

	/// What an adapter reports, as [`rank`] reads it.
	fn adapter(api: Api, kind: AdapterKind, vendor: u32, name: &str) -> AdapterInfo {
		AdapterInfo {
			name: name.to_owned(),
			vendor,
			device_id: None,
			pci_address: None,
			kind,
			api,
			driver: String::new(),
			low_power: false,
			headless: false,
		}
	}

	/// The reporter's Iris Plus 655 under Mesa's ANV (Vulkan) and iris (GL).
	fn iris() -> [AdapterInfo; 2] {
		[
			adapter(Vulkan, Integrated, INTEL, "Intel(R) Iris(R) Plus Graphics 655 (CFL GT3)"),
			adapter(OpenGl, Integrated, INTEL, "Mesa Intel(R) Iris(R) Plus Graphics 655 (CFL GT3)"),
		]
	}

	/// Mesa's software rasterizer on `api`.
	fn mesa_software(api: Api) -> AdapterInfo {
		adapter(api, Cpu, 0x1_0005, "llvmpipe (LLVM 17.0.6, 256 bits)")
	}

	#[test]
	fn after_a_refused_device_the_rest_follow_in_line_with_gl_before_software() {
		let desktop = [
			adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5070"),
			mesa_software(Vulkan),
			adapter(OpenGl, Other, 0x10de, "NVIDIA GeForce RTX 5070/PCIe/SSE2"),
		];
		assert_eq!(after_failed(&desktop, &LINUX), [(2, Reason::Fallback), (1, Reason::Software)]);
		// Nothing else: nothing in line.
		assert!(after_failed(&desktop[..1], &LINUX).is_empty());
	}

	fn crashed(info: &AdapterInfo) -> CrashedDriver {
		CrashedDriver::from(&GpuInfo::of(info))
	}

	#[test]
	fn a_crash_is_specific_to_the_device_api_and_driver() {
		let mut vk = adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5070");
		vk.driver = " 580.95.05 ".to_owned();
		let before_open = CrashedDriver::from(&vk);
		assert_eq!(before_open, crashed(&vk));
		let mut policy = LINUX;
		policy.note_crashes(&GpuChoice::default(), vec![before_open]);
		let gl = AdapterInfo { api: OpenGl, kind: Other, ..vk.clone() };
		let updated = AdapterInfo { driver: "580.105.08".to_owned(), ..vk.clone() };
		let other = AdapterInfo { name: "NVIDIA GeForce RTX 5080".to_owned(), ..vk.clone() };
		let adapters = [vk, gl, updated, other, mesa_software(Vulkan)];
		assert_eq!(rank(&adapters, &policy), [
			(2, Reason::Hardware),
			(3, Reason::Fallback),
			(1, Reason::Fallback),
			(4, Reason::Software),
			(0, Reason::Fallback),
		]);
		assert_eq!(rank(&adapters[..2], &policy)[0], (1, Reason::Hardware));
	}

	#[test]
	fn linux_gl_defaults_cannot_promote_a_crashed_driver() {
		let adapters = iris();
		let mut policy = LINUX;
		policy.note_crashes(&GpuChoice::default(), vec![crashed(&adapters[1])]);
		assert_eq!(rank(&adapters, &policy)[0].0, 0);
		// With no fresh alternatives, keep the usual order rather than fail to
		// open.
		policy.crashed.push(crashed(&adapters[0]));
		assert_eq!(rank(&adapters, &policy), rank(&adapters, &LINUX));
	}

	#[test]
	fn an_explicit_device_or_api_overrides_crash_history() {
		let adapters =
			[adapter(Vulkan, Discrete, 0x10de, "GeForce"), adapter(OpenGl, Other, 0x10de, "GeForce")];
		for (choice, mut policy) in [
			(GpuChoice::Discrete, LINUX),
			(GpuChoice::default(), Policy { prefer: Some(Vulkan), ..LINUX }),
			(GpuChoice::default(), Policy { forced: Apis::named("vulkan,gl"), ..LINUX }),
		] {
			policy.note_crashes(&choice, vec![crashed(&adapters[0])]);
			assert_eq!(rank(&adapters, &policy)[0].0, 0);
		}
	}

	#[test]
	fn a_hung_gpu_gives_way_to_software_before_a_crashed_driver() {
		let adapters = [
			adapter(Vulkan, Discrete, 0x10de, "GeForce"),
			adapter(Vulkan, Integrated, INTEL, "Iris"),
			mesa_software(Vulkan),
		];
		let mut policy = LINUX;
		let avoid = [adapters[0].name.clone()];
		policy.note_crashes(&GpuChoice::default(), vec![crashed(&adapters[1])]);
		let mut order = rank(&adapters, &policy);
		assert!(avoid_hung(&avoid, &adapters, &mut order, &policy));
		assert_eq!(order, [(2, Reason::AvoidHung)]);
	}

	#[test]
	fn gl_is_listed_before_retrying_a_crashed_vulkan_driver() {
		let auto = GpuChoice::default();
		let desktop = [
			adapter(Vulkan, Discrete, 0x10de, "GeForce"),
			mesa_software(Vulkan),
			adapter(OpenGl, Other, 0x10de, "GeForce"),
		];
		let mut policy = LINUX;
		policy.note_crashes(&auto, vec![crashed(&desktop[0])]);
		assert!(gl_decides(&desktop[..1], &auto, &policy, None, || false));
		assert!(gl_decides(&desktop[..2], &auto, &policy, None, || false));
		assert!(!gl_decides(&desktop[..2], &auto, &policy, Some(OpenGlEs), || false));
		// Healthy discrete Vulkan still skips EGL. A late GL listing after
		// device refusal must respect the crash history too.
		policy.note_crashes(&auto, vec![crashed(&desktop[2])]);
		assert!(!gl_decides(&desktop[..2], &auto, &policy, None, || false));
		assert_eq!(after_failed(&desktop, &policy), [(1, Reason::Software), (2, Reason::Fallback)]);
	}

	/// The skip of GL's listing: only where GL's one adapter (never a
	/// discrete one, of a vendor its strings name) cannot come first.
	#[cfg(target_os = "linux")]
	#[test]
	fn gl_is_listed_only_where_it_could_come_first() {
		use super::{DisplayOwner, gl_hybrid};
		const ASPEED: u32 = 0x1a03;
		let display = |vendor: u32| DisplayOwner { vendor: Some(vendor), device: None, pci: None };
		let auto = GpuChoice::default();
		let nvidia =
			[adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5070"), mesa_software(Vulkan)];
		let decides =
			|vulkan: &[AdapterInfo], choice: &GpuChoice, prefer, displays: &[DisplayOwner]| {
				gl_decides(vulkan, choice, &Policy { prefer, ..LINUX }, None, || {
					gl_hybrid(vulkan, displays)
				})
			};
		// A BMC drives the boot display: GL cannot make the desktop hybrid.
		assert!(!decides(&nvidia, &auto, None, &[display(ASPEED)]));
		assert!(!decides(&nvidia, &auto, None, &[]));
		assert!(!decides(&nvidia, &GpuChoice::Discrete, None, &[display(0x10de)]));
		assert!(!decides(&nvidia, &auto, Some(Vulkan), &[]));
		// The discrete GPU drives a display too: keep it and skip GL.
		assert!(!decides(&nvidia, &auto, None, &[display(0x10de)]));
		assert!(!decides(&nvidia, &auto, None, &[display(0x10de), display(INTEL)]));
		// GL's adapter could be an integrated GPU of a display-driving vendor.
		assert!(decides(&nvidia, &auto, None, &[display(INTEL)]));
		// Asked for, low power, Linux's defaults, avoided or no lavapipe.
		assert!(decides(&nvidia, &auto, Some(OpenGl), &[]));
		assert!(decides(&nvidia, &GpuChoice::Integrated, None, &[]));
		assert!(decides(&[iris()[0].clone()], &auto, None, &[]));
		let kepler = [adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce GT 710 (NVK GK208B)")];
		assert!(decides(&kepler, &auto, None, &[]));
		let avoid = GpuChoice::Auto { avoid: vec!["NVIDIA GeForce RTX 5070".to_owned()] };
		assert!(decides(&nvidia, &avoid, None, &[]));
		assert!(decides(&nvidia[..1], &GpuChoice::Cpu, None, &[]));
		assert!(!decides(&nvidia, &GpuChoice::Cpu, None, &[]));
		assert!(decides(&[], &auto, None, &[]));
		// Left out by `without` or `STENCIL_GPU_API`, GL never decides.
		assert!(!gl_decides(&[], &auto, &LINUX, Some(OpenGlEs), || false));
		let forced = |names| Policy { forced: Apis::named(names), ..LINUX };
		assert!(!gl_decides(&[], &auto, &forced("vulkan"), None, || false));
		assert!(gl_decides(&nvidia, &auto, &forced("gl,vulkan"), None, || false));
	}

	#[test]
	fn a_hybrid_laptop_is_a_discrete_gpu_beside_an_integrated_one_driving_the_display() {
		let laptop = [
			adapter(Direct3D11, Discrete, 0x10de, "NVIDIA GeForce GTX 860M"),
			adapter(Direct3D11, Integrated, INTEL, "Intel(R) HD Graphics 4600"),
		];
		let integrated_drives = |info: &AdapterInfo| info.kind == Integrated;
		assert!(hybrid(&laptop, integrated_drives));
		// Automatic then ranks it as Integrated GPU does: the integrated GPU
		// first.
		let low_power = Policy { low_power: true, linux: false, ..LINUX };
		assert_eq!(rank(&laptop, &low_power)[0], (1, Reason::Hardware));
		// A desktop whose monitors hang off the discrete GPU keeps it.
		assert!(!hybrid(&laptop, |info: &AdapterInfo| info.kind == Discrete));
		// Displays on both: the discrete GPU keeps the window (no copies
		// back to it from the integrated GPU).
		assert!(!hybrid(&laptop, |_: &AdapterInfo| true));
		// No discrete GPU: nothing to spare.
		assert!(!hybrid(&laptop[1..], integrated_drives));
	}

	#[test]
	fn windows_display_predicate_checks_d3d11_outputs() {
		let output = |name: &str, attached| D3d11Output { name: name.to_owned(), attached };
		// Adapter 0 owns both attached outputs, including DISPLAY2; the duplicate
		// on adapter 1 and the detached output on adapter 2 own nothing.
		let owners = d3d11_output_owners(&[
			vec![output("\\\\.\\DISPLAY1", true), output("\\\\.\\DISPLAY2", true)],
			vec![output("\\\\.\\DISPLAY2", true)],
			vec![output("\\\\.\\DISPLAY3", false)],
			vec![output("\\\\.\\DISPLAY4", true)],
		]);
		assert_eq!(owners, [true, false, false, true]);
		let adapter = adapter(Direct3D11, Discrete, 0x10de, "NVIDIA GeForce GTX 860M");
		let owner = AdapterInfo { headless: !owners[0], ..adapter.clone() };
		let duplicate = AdapterInfo { headless: !owners[1], ..adapter.clone() };
		let detached = AdapterInfo { headless: !owners[2], ..adapter.clone() };
		let headless = AdapterInfo { headless: true, ..adapter.clone() };
		assert!(d3d11_drives_display(&owner));
		assert!(!d3d11_drives_display(&duplicate));
		assert!(!d3d11_drives_display(&detached));
		assert!(!d3d11_drives_display(&headless));
		let vulkan = AdapterInfo { api: Vulkan, ..adapter };
		assert!(!d3d11_drives_display(&vulkan));
	}

	#[test]
	fn windows_ownership_composes_with_hybrid_and_rank() {
		let integrated = AdapterInfo {
			headless: false,
			..adapter(Direct3D11, Integrated, INTEL, "Intel(R) HD Graphics 4600")
		};
		let discrete = AdapterInfo {
			headless: true,
			..adapter(Direct3D11, Discrete, 0x10de, "NVIDIA GeForce GTX 860M")
		};
		let adapters = [integrated.clone(), discrete.clone()];
		let owners = [];
		assert!(hybrid(&adapters, |info| windows_owner(&adapters, &owners, info)));
		let order = rank_with_owners(&adapters, &Policy { low_power: true, ..LINUX }, &[true, false]);
		assert_eq!(order[0].0, 0);
		// Both adapters drive displays: hybrid is false and the discrete GPU
		// wins the owner tie.
		let integrated_owner = AdapterInfo { headless: false, ..integrated };
		let discrete_owner = AdapterInfo { headless: false, ..discrete };
		let adapters = [integrated_owner, discrete_owner];
		assert!(!hybrid(&adapters, |info| windows_owner(&adapters, &owners, info)));
		let order = rank_with_owners(&adapters, &Policy { low_power: false, ..LINUX }, &[true, true]);
		assert_eq!(order[0].0, 1);
	}

	#[test]
	fn windows_forced_vulkan_and_gl_use_dxgi_owners() {
		use super::DisplayOwner;
		let integrated = AdapterInfo {
			api: Vulkan,
			device_id: Some(0x7d67),
			..adapter(Vulkan, Integrated, INTEL, "Intel(R) UHD Graphics")
		};
		let discrete = AdapterInfo {
			api: Vulkan,
			device_id: Some(0x2c58),
			..adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 3050")
		};
		let adapters = [integrated.clone(), discrete.clone()];
		let owners = [DisplayOwner { vendor: Some(INTEL), device: Some(0x7d67), pci: None }];
		assert!(windows_owner(&adapters, &owners, &integrated));
		assert!(!windows_owner(&adapters, &owners, &discrete));
		assert!(hybrid(&adapters, |info| windows_owner(&adapters, &owners, info)));
		let order = rank_with_owners(&adapters, &Policy { low_power: true, ..LINUX }, &[true, false]);
		assert_eq!(order[0].0, 0);
		let gl = AdapterInfo {
			api: OpenGl,
			device_id: None,
			pci_address: None,
			..adapter(OpenGl, Integrated, INTEL, "Mesa Intel(R) UHD Graphics")
		};
		let gl_adapters = [gl.clone(), discrete];
		assert!(windows_owner(&gl_adapters, &owners, &gl));
	}

	#[test]
	fn windows_display_owner_models_preserve_vendor_and_device() {
		use super::{DisplayOwner, windows_display_owners};
		assert_eq!(windows_display_owners([(INTEL, 0x7d67), (0x10de, 0x2c58)]), [
			DisplayOwner { vendor: Some(INTEL), device: Some(0x7d67), pci: None },
			DisplayOwner { vendor: Some(0x10de), device: Some(0x2c58), pci: None },
		]);
	}

	#[test]
	fn windows_vendor_only_owner_requires_one_owner_model() {
		use super::DisplayOwner;
		let gl = AdapterInfo {
			api: OpenGl,
			kind: Integrated,
			device_id: None,
			pci_address: None,
			..adapter(OpenGl, Integrated, 0x10de, "Mesa NVIDIA")
		};
		let adapters = [gl.clone()];
		let one = [DisplayOwner { vendor: Some(0x10de), device: Some(0x1111), pci: None }];
		assert!(windows_owner(&adapters, &one, &gl));
		let two =
			[DisplayOwner { vendor: Some(0x10de), device: Some(0x1111), pci: None }, DisplayOwner {
				vendor: Some(0x10de),
				device: Some(0x2222),
				pci:    None,
			}];
		assert!(!windows_owner(&adapters, &two, &gl));
	}

	#[test]
	fn same_vendor_adapters_are_matched_by_device_id() {
		use super::{DisplayOwner, drives_display};
		let integrated = AdapterInfo {
			device_id: Some(0x164d),
			..adapter(Vulkan, Integrated, 0x1002, "AMD Radeon 780M Graphics")
		};
		let discrete = AdapterInfo {
			device_id: Some(0x73bf),
			..adapter(Vulkan, Discrete, 0x1002, "AMD Radeon RX 7900 XTX")
		};
		let adapters = [integrated, discrete.clone()];
		let on_integrated =
			[DisplayOwner { vendor: Some(0x1002), device: Some(0x164d), pci: None }];
		assert!(hybrid(&adapters, drives_display(&adapters, &on_integrated)));
		let on_discrete = [DisplayOwner { vendor: Some(0x1002), device: Some(0x73bf), pci: None }];
		assert!(!hybrid(&adapters, drives_display(&adapters, &on_discrete)));
		// An unknown device identity beside two same-vendor adapters is
		// ambiguous: neither is marked the owner.
		let unknown = [DisplayOwner { vendor: Some(0x1002), device: None, pci: None }];
		assert!(!drives_display(&adapters, &unknown)(&discrete));
		// A lone adapter can still match by vendor fallback (GL has no ids).
		let gl = AdapterInfo { api: OpenGl, kind: Other, device_id: None, ..discrete };
		let only_gl = [gl.clone()];
		assert!(drives_display(&only_gl, &on_discrete)(&gl));
	}

	#[test]
	fn pci_excluded_discrete_gpu_does_not_block_the_integrated_gl_owner() {
		use super::{DisplayOwner, drives_display};
		let discrete = AdapterInfo {
			device_id: Some(0x73bf),
			pci_address: Some(pci("0000:01:00.0")),
			..adapter(Vulkan, Discrete, 0x1002, "AMD Radeon RX 7900 XTX")
		};
		let gl = AdapterInfo {
			api: OpenGl,
			kind: Integrated,
			device_id: None,
			pci_address: None,
			..adapter(OpenGl, Integrated, 0x1002, "AMD Radeon 780M Graphics")
		};
		let adapters = [discrete.clone(), gl.clone()];
		let displays = [DisplayOwner {
			vendor: Some(0x1002),
			device: Some(0x164d),
			pci:    Some(pci("0000:03:00.0")),
		}];
		let drives = drives_display(&adapters, &displays);
		assert!(drives(&gl));
		assert!(!drives(&discrete));
		assert!(hybrid(&adapters, drives));
	}

	#[test]
	fn display_with_pci_matches_a_unique_adapter_without_pci() {
		use super::{DisplayOwner, drives_display};
		let integrated = AdapterInfo {
			device_id: Some(0x7d67),
			pci_address: None,
			..adapter(Vulkan, Integrated, INTEL, "Intel(R) UHD Graphics")
		};
		let display = [DisplayOwner {
			vendor: Some(INTEL),
			device: Some(0x7d67),
			pci:    Some(pci("0000:00:02.0")),
		}];
		assert!(drives_display(std::slice::from_ref(&integrated), &display)(&integrated));
		let twin = AdapterInfo { name: "Intel(R) UHD Graphics 2".to_owned(), ..integrated.clone() };
		let adapters = [integrated.clone(), twin.clone()];
		let drives = drives_display(&adapters, &display);
		assert!(!drives(&integrated));
		assert!(!drives(&twin));
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn auto_choice_sets_hybrid_low_power_from_display_owners() {
		use super::{DisplayOwner, order_for_choice};
		let integrated = AdapterInfo {
			device_id: Some(0x164d),
			pci_address: Some(pci("0000:03:00.0")),
			..adapter(Vulkan, Integrated, 0x1002, "AMD Radeon 780M Graphics")
		};
		let discrete = AdapterInfo {
			device_id: Some(0x73bf),
			pci_address: Some(pci("0000:01:00.0")),
			..adapter(Vulkan, Discrete, 0x1002, "AMD Radeon RX 7900 XTX")
		};
		let adapters = [discrete, integrated];
		let integrated_display = DisplayOwner {
			vendor: Some(0x1002),
			device: Some(0x164d),
			pci:    Some(pci("0000:03:00.0")),
		};
		let displays = [integrated_display];
		let mut policy = Policy { display_gpus: displays.to_vec(), ..LINUX };
		let order = order_for_choice(&adapters, &GpuChoice::Auto { avoid: Vec::new() }, &mut policy);
		assert!(policy.low_power);
		assert_eq!(order[0].0, 1);
		let displays = [integrated_display, DisplayOwner {
			vendor: Some(0x1002),
			device: Some(0x73bf),
			pci:    Some(pci("0000:01:00.0")),
		}];
		let mut policy = Policy { display_gpus: displays.to_vec(), ..LINUX };
		let order = order_for_choice(&adapters, &GpuChoice::Auto { avoid: Vec::new() }, &mut policy);
		assert!(!policy.low_power);
		assert_eq!(order[0].0, 0);
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn display_gpus_read_connected_cards_and_boot_vga_only_as_fallback() {
		use super::{DisplayOwner, connected_gpus, display_gpus_from};
		let temp = tempfile::tempdir().expect("temp dir");
		let dir = temp.path();
		drm_card(dir, "card0", "0x10de\n", Some("0x2c58\n"), Some("0000:02:00.0"), false);
		drm_card(dir, "card1", "0x8086\n", Some("0x7d67\n"), Some("0000:00:02.0"), false);
		drm_card(dir, "card2", "0x1002\n", Some("0x73bf\n"), Some("0000:03:00.0"), false);
		drm_card(dir, "card3", "1002\n", Some("0x164d\n"), Some("0000:04:00.0"), false);
		drm_card(dir, "card4", "nothex\n", Some("0x1\n"), Some("0000:05:00.0"), false);
		drm_card(dir, "card5", "0x1234\n", Some("0x5678\n"), Some("0000:06:00.0"), true);
		drm_card(dir, "notcard", "0xdead\n", Some("0xbeef\n"), Some("0000:07:00.0"), false);
		drm_connector(dir, "card0-DP-1", "connected\n");
		drm_connector(dir, "card0-HDMI-A-1", "disconnected\n");
		drm_connector(dir, "card1-eDP-1", "connected\n");
		drm_connector(dir, "card1-eDP-2", "connected\n");
		drm_connector(dir, "card2-DP-1", "connected\n");
		drm_connector(dir, "card3-DP-1", "connected\n");
		drm_connector(dir, "card4-DP-1", "connected\n");
		drm_connector(dir, "card5-DP-1", "disconnected\n");
		drm_connector(dir, "notcard-DP-1", "connected\n");
		let expected_connected = [
			DisplayOwner { vendor: None, device: Some(0x1), pci: Some(pci("0000:05:00.0")) },
			DisplayOwner {
				vendor: Some(0x1002),
				device: Some(0x164d),
				pci:    Some(pci("0000:04:00.0")),
			},
			DisplayOwner {
				vendor: Some(0x1002),
				device: Some(0x73bf),
				pci:    Some(pci("0000:03:00.0")),
			},
			DisplayOwner {
				vendor: Some(0x10de),
				device: Some(0x2c58),
				pci:    Some(pci("0000:02:00.0")),
			},
			DisplayOwner {
				vendor: Some(0x8086),
				device: Some(0x7d67),
				pci:    Some(pci("0000:00:02.0")),
			},
		];
		let sort = |mut gpus: Vec<DisplayOwner>| {
			gpus.sort_by_key(|gpu| (gpu.vendor, gpu.device));
			gpus
		};
		assert_eq!(sort(connected_gpus(dir)), expected_connected);
		let mut merged = display_gpus_from(dir);
		merged.sort_by_key(|gpu| (gpu.vendor, gpu.device));
		assert_eq!(merged, expected_connected);
		let missing = dir.join("missing");
		assert!(connected_gpus(&missing).is_empty());
		assert!(display_gpus_from(&missing).is_empty());
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn boot_vga_is_a_display_owner_only_without_connected_gpus() {
		use super::{DisplayOwner, connected_gpus, display_gpus_from};
		let temp = tempfile::tempdir().expect("temp dir");
		let dir = temp.path();
		drm_card(dir, "card0", "0x1234\n", Some("0x5678\n"), Some("0000:06:00.0"), true);
		drm_connector(dir, "card0-DP-1", "disconnected\n");
		assert!(connected_gpus(dir).is_empty());
		assert_eq!(display_gpus_from(dir), [DisplayOwner {
			vendor: Some(0x1234),
			device: Some(0x5678),
			pci:    Some(pci("0000:06:00.0")),
		}]);
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn a_connected_card_without_a_vendor_file_is_kept_by_its_pci_address() {
		use super::{DisplayOwner, connected_gpus};
		let temp = tempfile::tempdir().expect("temp dir");
		let dir = temp.path();
		drm_card(dir, "card0", "", Some("0x9999\n"), Some("0000:08:00.0"), false);
		drm_connector(dir, "card0-DP-1", "connected\n");
		assert_eq!(connected_gpus(dir), [DisplayOwner {
			vendor: None,
			device: Some(0x9999),
			pci:    Some(pci("0000:08:00.0")),
		}]);
	}

	#[test]
	fn same_model_adapters_need_pci_identity_and_ambiguous_models_are_unknown() {
		use super::{DisplayOwner, drives_display};
		let first = AdapterInfo {
			device_id: Some(0x2c58),
			pci_address: Some(pci("0000:01:00.0")),
			..adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5070")
		};
		let second = AdapterInfo {
			device_id: Some(0x2c58),
			pci_address: Some(pci("0000:02:00.0")),
			..adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5070")
		};
		let adapters = [first.clone(), second.clone()];
		let with_pci = [DisplayOwner {
			vendor: Some(0x10de),
			device: Some(0x2c58),
			pci:    Some(pci("0000:01:00.0")),
		}];
		let drives = drives_display(&adapters, &with_pci);
		assert!(drives(&first));
		assert!(!drives(&second));
		let no_pci = [AdapterInfo { pci_address: None, ..first.clone() }, AdapterInfo {
			pci_address: None,
			..second
		}];
		let without_pci = [DisplayOwner { vendor: Some(0x10de), device: Some(0x2c58), pci: None }];
		assert!(!drives_display(&no_pci, &without_pci)(&no_pci[0]));
		let single = [AdapterInfo { pci_address: None, ..first }];
		assert!(drives_display(&single, &without_pci)(&single[0]));
	}

	#[cfg(target_os = "linux")]
	#[test]
	fn automatic_ranks_the_display_driving_adapter_first() {
		use super::{DisplayOwner, drives_display};
		let internal = AdapterInfo {
			device_id: Some(0x2c58),
			pci_address: Some(pci("0000:01:00.0")),
			..adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5070 Laptop GPU")
		};
		let egpu = AdapterInfo {
			device_id: Some(0x2684),
			pci_address: Some(pci("0000:0c:00.0")),
			..adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5080")
		};
		let adapters = [internal, egpu];
		let displays = [DisplayOwner {
			vendor: Some(0x10de),
			device: Some(0x2684),
			pci:    Some(pci("0000:0c:00.0")),
		}];
		let policy = Policy { display_gpus: displays.to_vec(), ..LINUX };
		assert_eq!(rank(&adapters, &policy)[0], (1, Reason::Hardware));
		assert_eq!(rank(&adapters, &LINUX)[0], (0, Reason::Hardware));
		assert!(!hybrid(&adapters, drives_display(&adapters, &displays)));
	}

	#[test]
	fn a_preferred_api_draws_first_and_the_other_stays_next_in_line() {
		// A phone's GPU under both APIs (Tern's OpenGL ES switch on Android).
		let mali = [
			adapter(Vulkan, Integrated, 0x13b5, "Mali-G710"),
			adapter(OpenGlEs, Integrated, 0x13b5, "Mali-G710"),
		];
		let android = Policy { linux: false, ..LINUX };
		assert_eq!(rank(&mali, &android), [(0, Reason::Hardware), (1, Reason::Fallback)]);
		let gl = Policy { prefer: Some(OpenGl), ..android };
		assert_eq!(rank(&mali, &gl), [(1, Reason::Preferred), (0, Reason::Fallback)]);
		// `STENCIL_GPU_API` overrides it.
		let forced =
			Policy { forced: Apis::named("vulkan"), prefer: gl.prefer, linux: false, ..LINUX };
		assert_eq!(rank(&mali, &forced), [(0, Reason::Forced)]);
		// Preferred, Vulkan keeps its place over Linux's GL default for Intel.
		let vulkan = Policy { prefer: Some(Vulkan), ..LINUX };
		assert_eq!(rank(&iris(), &vulkan), [(0, Reason::Preferred), (1, Reason::Fallback)]);
		// The preference orders one kind of GPU's adapters, not the GPUs.
		let dual = [
			adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 3060"),
			adapter(OpenGl, Integrated, INTEL, "Mesa Intel(R) UHD Graphics 630"),
		];
		assert_eq!(rank(&dual, &gl)[0], (0, Reason::Hardware));
	}

	#[test]
	fn intel_integrated_gpus_draw_with_gl_on_linux() {
		let [vk, gl] = iris();
		let adapters = [vk.clone(), gl.clone(), mesa_software(Vulkan)];
		// GL first, Vulkan next in line, software last.
		assert_eq!(rank(&adapters, &LINUX), [
			(1, Reason::IntelGl),
			(0, Reason::Fallback),
			(2, Reason::Software)
		]);
		// Elsewhere Vulkan keeps its place.
		let elsewhere = Policy { linux: false, ..LINUX };
		assert_eq!(rank(&adapters, &elsewhere)[0], (0, Reason::Hardware));
		// Intel's discrete GPUs keep Vulkan (GL calls every Intel GPU
		// integrated).
		let arc = [
			adapter(Vulkan, Discrete, INTEL, "Intel(R) Arc(tm) A770 Graphics (DG2)"),
			adapter(OpenGl, Integrated, INTEL, "Mesa Intel(R) Arc(tm) A770 Graphics (DG2)"),
		];
		assert_eq!(rank(&arc, &LINUX)[0], (0, Reason::Hardware));
		// Beside a discrete GPU, the Intel one draws only when low power is
		// asked.
		let nvidia = adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 3050 Laptop GPU");
		let hybrid = [vk, gl, nvidia];
		assert_eq!(rank(&hybrid, &LINUX)[0], (2, Reason::Hardware));
		let low_power = Policy { low_power: true, ..LINUX };
		assert_eq!(rank(&hybrid, &low_power)[..2], [(1, Reason::IntelGl), (0, Reason::Fallback)]);
	}

	#[test]
	fn named_apis_win_over_the_defaults() {
		let adapters = iris();
		let forced = |names| Policy { forced: Apis::named(names), ..LINUX };
		assert_eq!(rank(&adapters, &forced("vulkan")), [(0, Reason::Forced)]);
		assert_eq!(rank(&adapters, &forced("gl")), [(1, Reason::Forced)]);
		// Naming both drops the Intel default too, and the list's order
		// decides between the APIs of one GPU.
		assert_eq!(rank(&adapters, &forced("vulkan, gl")), [
			(0, Reason::Forced),
			(1, Reason::Fallback)
		]);
		assert_eq!(rank(&adapters, &forced("gl,vulkan")), [
			(1, Reason::Forced),
			(0, Reason::Fallback)
		]);
		// The order picks the API, not the GPU: a discrete GPU's Vulkan beats
		// an integrated GPU's GL named first.
		let nvidia = adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce RTX 5070");
		let hybrid = [adapters[1].clone(), nvidia];
		assert_eq!(rank(&hybrid, &forced("gl,vulkan"))[0], (1, Reason::Forced));
		// Only the APIs' own names count.
		assert_eq!(Apis::named("vk, opengl, dx11, dx12"), None);
		assert_eq!(Apis::named("d3d11").map(|apis| apis.contains(Direct3D11)), Some(true));
		// A named API draws even on software.
		let software = [mesa_software(Vulkan), adapters[1].clone()];
		assert_eq!(rank(&software, &forced("vulkan")), [(0, Reason::Forced)]);
		// A list naming no API this build draws with forces nothing.
		assert_eq!(rank(&adapters, &forced("dx12"))[0], (1, Reason::IntelGl));
	}

	#[test]
	fn hardware_beats_software_on_any_backend() {
		// lavapipe against a GPU only GL drives (no Vulkan driver installed).
		let radeon = adapter(OpenGl, Other, 0x1002, "AMD Radeon RX 580 Series (radeonsi, polaris10)");
		let adapters = [mesa_software(Vulkan), radeon];
		assert_eq!(rank(&adapters, &LINUX), [(1, Reason::Hardware), (0, Reason::Software)]);
		// Software that reports no CPU kind is known by name.
		let softpipe = adapter(OpenGl, Other, 0x1_0005, "softpipe");
		let integrated = adapter(Vulkan, Integrated, 0x1002, "AMD Radeon Graphics (RADV RENOIR)");
		assert_eq!(rank(&[softpipe, integrated], &LINUX)[0], (1, Reason::Hardware));
		// WARP beside a VM's GPU on Windows.
		let windows = Policy { linux: false, ..LINUX };
		let warp = adapter(Direct3D11, Cpu, 0x1414, "Microsoft Basic Render Driver");
		let vmware = adapter(Direct3D11, Other, 0x15ad, "VMware SVGA 3D");
		assert_eq!(rank(&[warp, vmware], &windows), [(1, Reason::Hardware), (0, Reason::Software)]);
		// Only software: Vulkan's before GL's.
		let only = [mesa_software(OpenGl), mesa_software(Vulkan)];
		assert_eq!(rank(&only, &LINUX), [(1, Reason::Software), (0, Reason::Software)]);
	}

	#[test]
	fn a_failed_request_falls_back() {
		let [vk, gl] = iris();
		// No GL adapter for the Intel GPU (EGL failed): Vulkan draws.
		assert_eq!(rank(&[vk.clone(), mesa_software(Vulkan)], &LINUX), [
			(0, Reason::IntelNoGl),
			(1, Reason::Software)
		]);
		// No Vulkan driver: GL draws.
		assert_eq!(rank(&[gl.clone(), mesa_software(OpenGl)], &LINUX), [
			(0, Reason::Hardware),
			(1, Reason::Software)
		]);
		// GL's device fails: Vulkan opens next.
		assert_eq!(rank(&[vk, gl], &LINUX)[1], (0, Reason::Fallback));
		// NVK on Kepler gives way to nouveau's GL the same way.
		let nvk = adapter(Vulkan, Discrete, 0x10de, "NVIDIA GeForce GT 710 (NVK GK208B)");
		let nouveau = adapter(OpenGl, Other, 0, "NV106");
		assert_eq!(rank(&[nvk.clone(), nouveau], &LINUX), [
			(1, Reason::NvkKepler),
			(0, Reason::Fallback)
		]);
		assert_eq!(rank(&[nvk], &LINUX), [(0, Reason::NvkNoGl)]);
		// Nothing at all.
		assert!(rank(&[], &LINUX).is_empty());
	}

	#[test]
	fn only_nvk_on_kepler_chipsets_matches() {
		assert!(is_nvk_kepler(Vulkan, "NVIDIA GeForce GT 710 (NVK GK208B)"));
		assert!(is_nvk_kepler(Vulkan, "NVK GK20A"));
		// Maxwell and later under NVK, nouveau GL and NVIDIA's own driver.
		assert!(!is_nvk_kepler(Vulkan, "NVIDIA GeForce GTX 750 Ti (NVK GM107)"));
		assert!(!is_nvk_kepler(OpenGl, "NV106"));
		assert!(!is_nvk_kepler(Vulkan, "NVIDIA GeForce GT 710"));
	}

	#[test]
	fn cpu_adapters_and_known_rasterizers_are_software() {
		// lavapipe (Vulkan) and WARP report the CPU kind.
		assert!(is_software(Cpu, "llvmpipe (LLVM 17.0.6, 256 bits)"));
		assert!(is_software(Cpu, "Microsoft Basic Render Driver"));
		// Drivers that report another kind are caught by name.
		assert!(is_software(Other, "llvmpipe (LLVM 15.0.7, 256 bits)"));
		assert!(is_software(Other, "softpipe"));
		assert!(is_software(Other, "SwiftShader Device (Subzero)"));
		assert!(is_software(Other, "Lavapipe"));
		// WARP under OpenGL and Vulkan layered on Direct3D 12.
		assert!(is_software(Other, "D3D12 (Microsoft Basic Render Driver)"));
		assert!(is_software(Other, "Microsoft Direct3D12 (Microsoft Basic Render Driver)"));
		// Hardware stays hardware.
		assert!(!is_software(Integrated, "Apple M3 Max"));
		assert!(!is_software(Discrete, "NVIDIA GeForce RTX 4090"));
		assert!(!is_software(Other, "Mesa Intel(R) UHD Graphics 620 (KBL GT2)"));
	}
}
