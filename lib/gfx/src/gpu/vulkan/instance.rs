//! The Vulkan instance and its adapters: the loader opened at run time,
//! the validation layers where asked for and installed, and the physical
//! devices that run the renderer.

use std::{
	ffi::{CStr, c_void},
	sync::Arc,
};

use ash::{ext, khr, vk};
use parking_lot::RwLock;

use super::device::Device;
use crate::gpu::{
	AdapterInfo, AdapterKind, Api, Error, Faults, InstanceDesc, MAX_GROUPS, PciAddress,
	backend::{self, Wait},
};

/// Orders the loader's records of every instance's drivers and devices
/// across the process. Loaders before 1.4.350 change those records holding
/// one lock (`vkCreateInstance` drops drivers that refuse the instance,
/// `vkEnumeratePhysicalDevices` drops drivers without devices,
/// `vkCreateDevice` adds a device, `vkDestroyDevice` frees the driver's
/// device and then the record) but find a device by walking every
/// instance's records holding another (`vkGetDeviceProcAddr` of
/// `vkGetDeviceQueue2`, which loading a device's commands asks for, and
/// `vkCreateSwapchainKHR`), so a lookup on one thread reads records another
/// thread is freeing. The changes hold it exclusively, the lookups shared.
pub static LOADER_RECORDS: RwLock<()> = RwLock::new(());

/// The validation layers' name.
const VALIDATION: &CStr = c"VK_LAYER_KHRONOS_validation";

/// The instance commands the renderer calls: Vulkan 1.0 and 1.1 core.
const CORE: &[&CStr] = &[
	c"vkDestroyInstance",
	c"vkEnumeratePhysicalDevices",
	c"vkEnumerateDeviceExtensionProperties",
	c"vkGetPhysicalDeviceProperties",
	c"vkGetPhysicalDeviceProperties2",
	c"vkGetPhysicalDeviceFeatures",
	c"vkGetPhysicalDeviceFeatures2",
	c"vkGetPhysicalDeviceFormatProperties",
	c"vkGetPhysicalDeviceImageFormatProperties",
	c"vkGetPhysicalDeviceMemoryProperties",
	c"vkGetPhysicalDeviceQueueFamilyProperties",
	c"vkCreateDevice",
	c"vkGetDeviceProcAddr",
];

/// `VK_KHR_surface`'s commands.
const SURFACE: &[&CStr] = &[
	c"vkDestroySurfaceKHR",
	c"vkGetPhysicalDeviceSurfaceSupportKHR",
	c"vkGetPhysicalDeviceSurfaceCapabilitiesKHR",
	c"vkGetPhysicalDeviceSurfaceFormatsKHR",
	c"vkGetPhysicalDeviceSurfacePresentModesKHR",
];

/// `VK_EXT_debug_utils`'s messenger commands.
const DEBUG_UTILS: &[&CStr] =
	&[c"vkCreateDebugUtilsMessengerEXT", c"vkDestroyDebugUtilsMessengerEXT"];

/// Whether `name` is among `extensions`.
fn has(extensions: &[vk::ExtensionProperties], name: &CStr) -> bool {
	extensions
		.iter()
		.any(|extension| extension.extension_name_as_c_str() == Ok(name))
}

/// An open Vulkan instance, shared by its adapters, devices and surfaces.
pub struct Instance {
	/// The instance; destroyed before the loader is unloaded.
	pub raw:     ash::Instance,
	/// The instance's API version.
	pub version: u32,
	/// `VK_KHR_surface`, where the loader has it.
	pub surface: Option<khr::surface::Instance>,
	/// `VK_EXT_debug_utils`: object names and pass labels for debuggers. On
	/// only with the validation layers: some drivers advertise it and crash
	/// in its calls (the Android emulator's
	/// `vk_common_SetDebugUtilsObjectNameEXT`).
	pub debug:   bool,
	/// What reports the validation layers' messages.
	messenger:   Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
	/// `VK_KHR_android_surface`.
	#[cfg(target_os = "android")]
	pub android: Option<khr::android_surface::Instance>,
	/// `VK_KHR_wayland_surface`.
	#[cfg(target_os = "linux")]
	pub wayland: Option<khr::wayland_surface::Instance>,
	/// `VK_KHR_xcb_surface`.
	#[cfg(target_os = "linux")]
	pub xcb:     Option<khr::xcb_surface::Instance>,
	/// `VK_KHR_win32_surface`.
	#[cfg(windows)]
	pub win32:   Option<khr::win32_surface::Instance>,
	/// The loader; it outlives the instance.
	_entry:      ash::Entry,
}

impl std::fmt::Debug for Instance {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Instance")
			.field("version", &self.version)
			.field("debug", &self.debug)
			.finish_non_exhaustive()
	}
}

impl Drop for Instance {
	fn drop(&mut self) {
		// SAFETY: every device and surface of the instance holds it, so they
		// are gone; the messenger is the instance's.
		unsafe {
			if let Some((utils, messenger)) = self.messenger.take() {
				utils.destroy_debug_utils_messenger(messenger, None);
			}
			self.raw.destroy_instance(None);
		}
	}
}

/// Logs a validation layer's message.
unsafe extern "system" fn report(
	severity: vk::DebugUtilsMessageSeverityFlagsEXT,
	_: vk::DebugUtilsMessageTypeFlagsEXT,
	data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
	_: *mut c_void,
) -> vk::Bool32 {
	// SAFETY: the layer passes valid callback data for the call's length.
	let message = unsafe { data.as_ref().and_then(|data| data.message_as_c_str()) }
		.map_or_else(Default::default, CStr::to_string_lossy);
	if severity.contains(vk::DebugUtilsMessageSeverityFlagsEXT::ERROR) {
		tracing::error!(%message, "vulkan validation");
	} else {
		tracing::warn!(%message, "vulkan validation");
	}
	vk::FALSE
}

impl Instance {
	/// An instance of the system's loader; `None` when there is no loader
	/// or it predates Vulkan 1.1.
	fn new(desc: InstanceDesc) -> Option<Self> {
		// SAFETY: loading the loader runs its initializers, which is what
		// opening Vulkan means; nothing here relies on another loader.
		let entry = match unsafe { ash::Entry::load() } {
			Ok(entry) => entry,
			Err(error) => {
				tracing::debug!(%error, "no vulkan loader");
				return None;
			},
		};
		// SAFETY: the entry's global functions are loaded.
		let version = unsafe { entry.try_enumerate_instance_version() }
			.ok()?
			.unwrap_or(vk::API_VERSION_1_0);
		if version < vk::API_VERSION_1_1 {
			tracing::debug!(version, "vulkan loader older than 1.1");
			return None;
		}
		let version = version.min(vk::API_VERSION_1_3);
		// SAFETY: as above.
		let extensions = unsafe { entry.enumerate_instance_extension_properties(None) }.ok()?;
		// SAFETY: as above.
		let layers = unsafe { entry.enumerate_instance_layer_properties() }.unwrap_or_default();
		let validate = desc.validate
			&& layers
				.iter()
				.any(|layer| layer.layer_name_as_c_str() == Ok(VALIDATION));
		let debug = validate && has(&extensions, ext::debug_utils::NAME);
		let mut wanted: Vec<&CStr> = vec![khr::surface::NAME];
		#[cfg(target_os = "android")]
		wanted.push(khr::android_surface::NAME);
		#[cfg(target_os = "linux")]
		wanted.extend([khr::wayland_surface::NAME, khr::xcb_surface::NAME]);
		#[cfg(windows)]
		wanted.push(khr::win32_surface::NAME);
		if debug {
			wanted.push(ext::debug_utils::NAME);
		}
		let enabled: Vec<*const std::ffi::c_char> = wanted
			.iter()
			.filter(|name| has(&extensions, name))
			.map(|name| name.as_ptr())
			.collect();
		let layers: Vec<*const std::ffi::c_char> = if validate {
			vec![VALIDATION.as_ptr()]
		} else {
			Vec::new()
		};
		let app = vk::ApplicationInfo::default()
			.application_name(c"stencil")
			.engine_name(c"stencil-gfx")
			.api_version(version);
		let info = vk::InstanceCreateInfo::default()
			.application_info(&app)
			.enabled_extension_names(&enabled)
			.enabled_layer_names(&layers);
		// Creating the instance drops the loader's records of drivers that
		// refuse it.
		let records = LOADER_RECORDS.write();
		// SAFETY: `info` names only extensions and layers the loader offers.
		let created = unsafe { entry.create_instance(&info, None) };
		drop(records);
		let raw = match created {
			Ok(raw) => raw,
			Err(error) => {
				tracing::debug!(%error, "vulkan instance refused");
				return None;
			},
		};
		// A loader or an implicit layer may advertise a version or extension
		// and still resolve none of some of its commands; ash's stand-in for
		// a missing one panics in an `extern "system"` frame, which aborts.
		// So every command is resolved here first, and the Vulkan backend (or
		// the extension) is unavailable without one.
		let handle = raw.handle();
		let resolves = |names: &[&CStr]| {
			names.iter().all(|name| {
				// SAFETY: the instance is live and `name` is NUL-terminated.
				unsafe { entry.get_instance_proc_addr(handle, name.as_ptr()) }.is_some()
			})
		};
		if !resolves(CORE) {
			tracing::warn!("the vulkan loader lacks core commands; vulkan is unavailable");
			if resolves(&[c"vkDestroyInstance"]) {
				// SAFETY: nothing was made of the instance.
				unsafe { raw.destroy_instance(None) };
			}
			return None;
		}
		let debug = debug && resolves(DEBUG_UTILS);
		let enabled_has = |name: &CStr| has(&extensions, name);
		let surfaces = enabled_has(khr::surface::NAME) && resolves(SURFACE);
		if enabled_has(khr::surface::NAME) && !surfaces {
			tracing::warn!("the vulkan loader lacks surface commands; vulkan draws offscreen only");
		}
		// A platform's surfaces, where the loader has every command they and
		// `VK_KHR_surface` take.
		let platform =
			|name: &CStr, commands: &[&CStr]| surfaces && enabled_has(name) && resolves(commands);
		let messenger = debug.then(|| {
			let utils = ext::debug_utils::Instance::new(&entry, &raw);
			let info = vk::DebugUtilsMessengerCreateInfoEXT::default()
				.message_severity(
					vk::DebugUtilsMessageSeverityFlagsEXT::ERROR
						| vk::DebugUtilsMessageSeverityFlagsEXT::WARNING,
				)
				.message_type(
					vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION
						| vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE,
				)
				.pfn_user_callback(Some(report));
			// SAFETY: the extension is enabled; `report` lives forever.
			unsafe { utils.create_debug_utils_messenger(&info, None) }
				.ok()
				.map(|messenger| (utils, messenger))
		});
		if validate {
			tracing::info!("vulkan validation layers on");
		}
		Some(Self {
			surface: surfaces.then(|| khr::surface::Instance::new(&entry, &raw)),
			#[cfg(target_os = "android")]
			android: platform(khr::android_surface::NAME, &[c"vkCreateAndroidSurfaceKHR"])
				.then(|| khr::android_surface::Instance::new(&entry, &raw)),
			#[cfg(target_os = "linux")]
			wayland: platform(khr::wayland_surface::NAME, &[
				c"vkCreateWaylandSurfaceKHR",
				c"vkGetPhysicalDeviceWaylandPresentationSupportKHR",
			])
			.then(|| khr::wayland_surface::Instance::new(&entry, &raw)),
			#[cfg(target_os = "linux")]
			xcb: platform(khr::xcb_surface::NAME, &[
				c"vkCreateXcbSurfaceKHR",
				c"vkGetPhysicalDeviceXcbPresentationSupportKHR",
			])
			.then(|| khr::xcb_surface::Instance::new(&entry, &raw)),
			#[cfg(windows)]
			win32: platform(khr::win32_surface::NAME, &[
				c"vkCreateWin32SurfaceKHR",
				c"vkGetPhysicalDeviceWin32PresentationSupportKHR",
			])
			.then(|| khr::win32_surface::Instance::new(&entry, &raw)),
			messenger: messenger.flatten(),
			debug,
			version,
			raw,
			_entry: entry,
		})
	}
}

/// The adapters of the system's Vulkan drivers.
pub fn adapters(desc: InstanceDesc) -> Vec<Adapter> {
	let Some(instance) = Instance::new(desc).map(Arc::new) else {
		return Vec::new();
	};
	// Listing the devices drops the loader's records of drivers without any.
	let records = LOADER_RECORDS.write();
	// SAFETY: the instance is live.
	let physicals = unsafe { instance.raw.enumerate_physical_devices() }.unwrap_or_default();
	drop(records);
	physicals
		.into_iter()
		.filter_map(|physical| Adapter::probe(&instance, physical, desc))
		.collect()
}

/// Arm's PCI vendor id, which its drivers and Mesa's report for Mali GPUs.
const ARM: u32 = 0x13b5;

/// The newest release (`r34p0`) of Arm's driver seen to lose a Mali-G52's
/// device over command buffers recorded on several threads.
///
/// Passes in them that load their attachments raise GPU faults (0x58 data
/// invalid, 0x5b imprecise) while submissions overlap. Full barriers before
/// every pass, a submission per buffer and a single queue all still fault,
/// so no missing dependency explains it; an idle queue between submissions
/// or recording on one thread cures it. Older releases count as affected:
/// r26p0 raises the same fault on this GPU in other apps. Newer releases
/// and other GPUs have no such report.
const MALI_G52_RECORDING_FAULT: (u32, u32) = (34, 0);

/// Whether Arm's own driver, at `version` (its `rXpY` as major and minor),
/// takes command buffers recorded on several threads for the GPU `name`
/// ([`MALI_G52_RECORDING_FAULT`]).
fn arm_records_in_parallel(name: &str, version: u32) -> bool {
	let release = (vk::api_version_major(version), vk::api_version_minor(version));
	!name.starts_with("Mali-G52") || release > MALI_G52_RECORDING_FAULT
}

/// A physical device that runs the renderer.
pub struct Adapter {
	/// The instance it belongs to.
	pub instance:           Arc<Instance>,
	/// The device.
	pub physical:           vk::PhysicalDevice,
	/// The queue family every submission goes to: graphics, presenting to
	/// the display the instance was asked for.
	pub family:             u32,
	/// The device's API version, as far as the instance goes.
	pub version:            u32,
	/// [`Caps::parallel_recording`](crate::gpu::Caps::parallel_recording):
	/// false for [`MALI_G52_RECORDING_FAULT`].
	pub parallel_recording: bool,
	/// Reported Vulkan driver ID when Vulkan 1.2 or `VK_KHR_driver_properties`
	/// is available; `None` on Vulkan 1.1 drivers without it.
	pub driver_id:          Option<vk::DriverId>,
	info:                   AdapterInfo,
}

impl std::fmt::Debug for Adapter {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Adapter")
			.field("info", &self.info)
			.finish_non_exhaustive()
	}
}

impl Adapter {
	/// The adapter of `physical`, unless it lacks what the renderer binds or
	/// a graphics queue (one presenting to `desc`'s display, when it names
	/// one).
	fn probe(
		instance: &Arc<Instance>,
		physical: vk::PhysicalDevice,
		desc: InstanceDesc,
	) -> Option<Self> {
		let raw = &instance.raw;
		// SAFETY: `physical` is a device of the live instance.
		let properties = unsafe { raw.get_physical_device_properties(physical) };
		let name = properties
			.device_name_as_c_str()
			.map_or_else(|_| String::new(), |name| name.to_string_lossy().into_owned());
		if properties.api_version < vk::API_VERSION_1_1 {
			tracing::debug!(name, "vulkan device older than 1.1");
			return None;
		}
		let limits = &properties.limits;
		// Three storage buffers per stage; a fourth in the fragment stage,
		// which Vulkan requires of every device, is the device's to say
		// (`Caps::fragment_storage`).
		if limits.max_per_stage_descriptor_storage_buffers < 3
			|| limits.max_bound_descriptor_sets < MAX_GROUPS as u32
		{
			tracing::debug!(name, "vulkan device binds too little");
			return None;
		}
		// SAFETY: as above.
		let families = unsafe { raw.get_physical_device_queue_family_properties(physical) };
		let presents = |family: u32| present_support(instance, physical, family, desc);
		let family = (0..families.len() as u32).find(|&family| {
			families[family as usize]
				.queue_flags
				.contains(vk::QueueFlags::GRAPHICS)
				&& presents(family)
		});
		let Some(family) = family else {
			tracing::debug!(name, "vulkan device has no graphics queue presenting to the display");
			return None;
		};
		let version = properties.api_version.min(instance.version);
		// SAFETY: as above.
		let extensions =
			unsafe { raw.enumerate_device_extension_properties(physical) }.unwrap_or_default();
		// Vulkan 1.1 drivers may not say which they are; Arm's own is then the
		// only one for its GPUs.
		let mut arm_driver = properties.vendor_id == ARM;
		let mut driver_id = None;
		let driver =
			if version >= vk::API_VERSION_1_2 || has(&extensions, khr::driver_properties::NAME) {
				let mut driver = vk::PhysicalDeviceDriverProperties::default();
				let mut properties2 = vk::PhysicalDeviceProperties2::default().push_next(&mut driver);
				// SAFETY: the device offers the driver properties structure.
				unsafe { raw.get_physical_device_properties2(physical, &mut properties2) };
				driver_id = Some(driver.driver_id);
				arm_driver = driver.driver_id == vk::DriverId::ARM_PROPRIETARY;
				let text = |text: Result<&CStr, std::ffi::FromBytesUntilNulError>| {
					text.map_or_else(|_| String::new(), |text| text.to_string_lossy().into_owned())
				};
				let (name, info) =
					(text(driver.driver_name_as_c_str()), text(driver.driver_info_as_c_str()));
				format!("{name} {info}").trim().to_owned()
			} else {
				String::new()
			};
		let kind = match properties.device_type {
			vk::PhysicalDeviceType::DISCRETE_GPU => AdapterKind::Discrete,
			vk::PhysicalDeviceType::INTEGRATED_GPU => AdapterKind::Integrated,
			vk::PhysicalDeviceType::VIRTUAL_GPU => AdapterKind::Virtual,
			vk::PhysicalDeviceType::CPU => AdapterKind::Cpu,
			_ => AdapterKind::Other,
		};
		let pci_address = if has(&extensions, ext::pci_bus_info::NAME) {
			let mut pci = vk::PhysicalDevicePCIBusInfoPropertiesEXT::default();
			let mut properties2 = vk::PhysicalDeviceProperties2::default().push_next(&mut pci);
			// SAFETY: the device advertises the extension queried.
			unsafe { raw.get_physical_device_properties2(physical, &mut properties2) };
			Some(PciAddress {
				domain:   pci.pci_domain,
				bus:      pci.pci_bus,
				device:   pci.pci_device,
				function: pci.pci_function,
			})
		} else {
			None
		};
		let parallel_recording =
			!arm_driver || arm_records_in_parallel(&name, properties.driver_version);
		let info = AdapterInfo {
			name,
			vendor: properties.vendor_id,
			device_id: Some(properties.device_id),
			pci_address,
			kind,
			api: Api::Vulkan,
			driver,
			low_power: false,
			headless: false,
		};
		Some(Self {
			instance: Arc::clone(instance),
			physical,
			family,
			version,
			parallel_recording,
			driver_id,
			info,
		})
	}
}

/// Whether queue family `family` of `physical` presents to the display
/// `desc` names; true without one (windows then ask their surface).
#[cfg(target_os = "linux")]
fn present_support(
	instance: &Instance,
	physical: vk::PhysicalDevice,
	family: u32,
	desc: InstanceDesc,
) -> bool {
	use crate::gpu::NativeDisplay;
	match desc.display {
		None => true,
		Some(NativeDisplay::Wayland(display)) => instance.wayland.as_ref().is_some_and(|wayland| {
			// SAFETY: the caller keeps the `wl_display` alive for the device.
			unsafe {
				wayland.get_physical_device_wayland_presentation_support(
					physical,
					family,
					&mut *display.as_ptr(),
				)
			}
		}),
		Some(NativeDisplay::Xcb(connection, screen)) => instance.xcb.as_ref().is_some_and(|xcb| {
			// SAFETY: the caller keeps the connection alive for the device.
			let visual = unsafe { xcb_root_visual(connection.as_ptr(), screen) };
			// Without libxcb's answer the window's surface tells instead.
			visual.is_none_or(|visual| {
				// SAFETY: as above.
				unsafe {
					xcb.get_physical_device_xcb_presentation_support(
						physical,
						family,
						&mut *connection.as_ptr(),
						visual,
					)
				}
			})
		}),
	}
}

/// Whether queue family `family` of `physical` presents: Android asks each
/// window's surface.
#[cfg(target_os = "android")]
const fn present_support(_: &Instance, _: vk::PhysicalDevice, _: u32, _: InstanceDesc) -> bool {
	true
}

/// Whether queue family `family` of `physical` presents to Win32 windows
/// (asked of the family alone, no window needed); true where the loader has
/// no Win32 surfaces, which then draw offscreen only.
#[cfg(windows)]
fn present_support(
	instance: &Instance,
	physical: vk::PhysicalDevice,
	family: u32,
	_: InstanceDesc,
) -> bool {
	instance.win32.as_ref().is_none_or(|win32| {
		// SAFETY: `physical` is a device of the live instance and `family` one
		// of its queue families.
		unsafe { win32.get_physical_device_win32_presentation_support(physical, family) }
	})
}

/// The root visual of screen `screen` of an XCB connection, from libxcb
/// (opened at run time: the connection's owner has it loaded).
///
/// # Safety
/// `connection` is a live `xcb_connection_t`.
#[cfg(target_os = "linux")]
unsafe fn xcb_root_visual(connection: *mut c_void, screen: i32) -> Option<u32> {
	/// `xcb_screen_t` up to its root visual.
	#[repr(C)]
	#[allow(dead_code, reason = "libxcb's layout; only the root visual is read")]
	struct Screen {
		root:                  u32,
		default_colormap:      u32,
		white_pixel:           u32,
		black_pixel:           u32,
		current_input_masks:   u32,
		width_in_pixels:       u16,
		height_in_pixels:      u16,
		width_in_millimeters:  u16,
		height_in_millimeters: u16,
		min_installed_maps:    u16,
		max_installed_maps:    u16,
		root_visual:           u32,
	}
	/// `xcb_screen_iterator_t`.
	#[repr(C)]
	#[allow(dead_code, reason = "libxcb's layout; the index is not read")]
	struct Screens {
		data:  *const Screen,
		rem:   i32,
		index: i32,
	}
	type GetSetup = unsafe extern "C" fn(*mut c_void) -> *const c_void;
	type Roots = unsafe extern "C" fn(*const c_void) -> Screens;
	type Next = unsafe extern "C" fn(*mut Screens);
	// SAFETY: libxcb's initializers are already run by the connection's
	// owner; the symbols have the C signatures above.
	unsafe {
		let library = libloading::Library::new("libxcb.so.1").ok()?;
		let get_setup = library.get::<GetSetup>(b"xcb_get_setup\0").ok()?;
		let roots = library.get::<Roots>(b"xcb_setup_roots_iterator\0").ok()?;
		let next = library.get::<Next>(b"xcb_screen_next\0").ok()?;
		let setup = get_setup(connection);
		if setup.is_null() {
			return None;
		}
		let mut screens = roots(setup);
		for _ in 0..screen.max(0) {
			if screens.rem <= 0 {
				return None;
			}
			next(&mut screens);
		}
		if screens.rem <= 0 || screens.data.is_null() {
			return None;
		}
		Some((*screens.data).root_visual)
	}
}

impl backend::Adapter<super::Vulkan> for Adapter {
	fn info(&self) -> &AdapterInfo {
		&self.info
	}

	fn open(&self, faults: Arc<Faults>) -> Wait<'_, Result<Device, Error>> {
		Box::pin(async move { Device::open(self, faults) })
	}
}

#[cfg(test)]
mod tests {
	use ash::vk::make_api_version;

	use super::arm_records_in_parallel;

	#[test]
	fn only_a_mali_g52_up_to_r34p0_records_on_one_thread() {
		let r34p0 = make_api_version(0, 34, 0, 0);
		assert!(!arm_records_in_parallel("Mali-G52", r34p0));
		assert!(!arm_records_in_parallel("Mali-G52 MC2", make_api_version(0, 34, 0, 7)));
		assert!(!arm_records_in_parallel("Mali-G52", make_api_version(0, 26, 0, 0)));
		assert!(arm_records_in_parallel("Mali-G52", make_api_version(0, 34, 1, 0)));
		assert!(arm_records_in_parallel("Mali-G52", make_api_version(0, 38, 1, 0)));
		assert!(arm_records_in_parallel("Mali-G57", r34p0));
	}
}
