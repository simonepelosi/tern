//! Shared-memory presentation and low-latency control arena for `ABHost`
//! (`"shm"` capability in `welcome.ops`, version 1).
//!
//! Pairs a fixed 640 KiB control arena (header, dirty-rect list, 4096-entry
//! lock-free SPSC input queue, 64 KiB UTF-8 text ring, 256 KiB SPSC audio PCM
//! ring, cursor/viewport/focus/mute state and pacing atomics) with a
//! dynamically sized framebuffer (`<fbPrefix>.fb.<gen>`) that over-allocates
//! on growth, reuses its buffer in place for resizes inside capacity, writes
//! only dirty regions, and trims on a deferred tick.
//!
//! An OS event trigger (Unix domain socket on POSIX, auto-reset named events
//! on Windows) wakes a sleeping peer once; both sides then stay in a
//! continuous active window at `target_fps` for `active_window_ms` without
//! triggering kernel events per frame.

#[cfg(windows)]
use std::ffi::c_void;
use std::{
	mem::{offset_of, size_of},
	ptr,
	sync::{
		Arc,
		atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering, fence},
	},
	thread::JoinHandle,
	time::{Duration, Instant},
};

use serde_json::{Value as Json, json};
use stencil_input::Held;
use stencil_thread::{Builder, Qos, Wake};

use super::Incoming;
use crate::{
	PointerButton, WebPatch, WebRect,
	webengine::engine::{Input, TouchPhase, WheelStep, second_end},
};

/// Binary arena magic (`"ABSHM001"`).
pub const MAGIC: u64 = 0x4142_5348_4d30_3031;
/// Binary arena protocol version.
pub const VERSION: u32 = 1;

/// Host writes frames into `<fbPrefix>.fb.<gen>`.
pub const FLAG_FRAMEBUFFER: u32 = 1 << 0;
/// Host drains the lock-free input ring buffer.
pub const FLAG_INPUT: u32 = 1 << 1;
/// Audio PCM ring buffer is enabled.
pub const FLAG_AUDIO: u32 = 1 << 2;
/// Host writes premultiplied RGBA8 into the framebuffer (else native BGRA8).
#[cfg_attr(target_os = "linux", allow(dead_code, reason = "Linux presenters consume native BGRA8"))]
pub const FLAG_PIXEL_RGBA8: u32 = 1 << 3;

/// Premultiplied 32-bit BGRA pixels (native WPE order).
pub const PIXEL_FORMAT_BGRA8: u32 = 1;
/// Premultiplied 32-bit RGBA pixels (`stencil-gfx` order).
pub const PIXEL_FORMAT_RGBA8: u32 = 2;

/// Interleaved little-endian 32-bit float PCM.
pub const AUDIO_FORMAT_F32LE: u32 = 1;

/// Maximum dirty rectangles carried per frame before falling back to full
/// frame.
pub const MAX_DIRTY_RECTS: usize = 64;
/// Size of [`ArenaHeader`] in bytes.
pub const HEADER_SIZE: usize = 4096;
/// Byte offset of the SPSC input ring inside the control arena.
pub const INPUT_RING_OFFSET: usize = 4096;
/// Number of 64-byte slots in the input ring (power of 2; ~4 s at 1 kHz).
pub const INPUT_RING_CAPACITY: usize = 4096;
/// Byte length of the input ring.
pub const INPUT_RING_BYTES: usize = INPUT_RING_CAPACITY * size_of::<ShmInputEvent>();
/// Byte offset of the UTF-8 IME text ring inside the control arena.
pub const TEXT_RING_OFFSET: usize = INPUT_RING_OFFSET + INPUT_RING_BYTES;
/// Byte length of the UTF-8 text ring (power of 2; 64 KiB).
pub const TEXT_RING_BYTES: usize = 65_536;
/// Byte offset of the SPSC audio PCM ring inside the control arena.
pub const AUDIO_RING_OFFSET: usize = TEXT_RING_OFFSET + TEXT_RING_BYTES;
/// Byte length of the audio PCM ring (power of 2; 256 KiB, ~682 ms @ 48 kHz
/// stereo f32).
pub const AUDIO_RING_BYTES: usize = 262_144;
/// Total size of the control arena (640 KiB, page-aligned).
pub const CTL_ARENA_SIZE: usize = 655_360;

/// Default active burst window after any tick, input or frame (ms).
pub const DEFAULT_ACTIVE_MS: u32 = 1000;
/// Default deferred shrink delay before trimming an oversized framebuffer (ms).
pub const DEFAULT_TRIM_DELAY_MS: u32 = 5000;
/// Default maximum over-allocation cap for the framebuffer (256 MiB).
pub const DEFAULT_MAX_FB_BYTES: u64 = 256 << 20;

/// Modifier bitflags in [`ShmInputEvent::modifiers`].
const MOD_SHIFT: u8 = 1 << 0;
const MOD_CTRL: u8 = 1 << 1;
const MOD_ALT: u8 = 1 << 2;
const MOD_META: u8 = 1 << 3;

/// Input event kind tags in [`ShmInputEvent::kind`].
const KIND_MOUSE_MOVE: u8 = 1;
const KIND_MOUSE_BUTTON: u8 = 2;
const KIND_WHEEL: u8 = 3;
const KIND_KEY: u8 = 4;
const KIND_TEXT: u8 = 5;
const KIND_TOUCH: u8 = 6;
const KIND_LEAVE: u8 = 7;

/// Wheel flags in [`ShmInputEvent::flags`].
const INPUT_FLAG_PRECISE: u16 = 1 << 0;
const INPUT_FLAG_STOP: u16 = 1 << 1;

/// Monotonic sequence counter for unique shm names within this process.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// One dirty rectangle in device pixels, matching `AgentHost::ShmRect`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShmRect {
	/// Left edge in device px.
	pub x:      u32,
	/// Top edge in device px.
	pub y:      u32,
	/// Width in device px.
	pub width:  u32,
	/// Height in device px.
	pub height: u32,
}

/// One 64-byte input queue entry, matching `AgentHost::ShmInputEvent`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ShmInputEvent {
	/// Event kind (`KIND_*`).
	pub kind:         u8,
	/// Action tag (button/key: 0=up,1=down; wheel: 0=gesture,1=end,2=notch;
	/// touch: 0..3).
	pub action:       u8,
	/// Mouse button (0=none, 1=left, 2=middle, 3=right, 4=back, 5=forward).
	pub button:       u8,
	/// Modifier bitmask (`MOD_*`).
	pub modifiers:    u8,
	/// Click count for mouse buttons, or touch id for touch events.
	pub clicks:       u32,
	/// Evdev hardware keycode (host adds 8 for WPE).
	pub keycode:      u32,
	/// XKB keysym.
	pub keysym:       u32,
	/// Client monotonic timestamp in microseconds.
	pub timestamp_us: u64,
	/// X coordinate in CSS px.
	pub x:            f64,
	/// Y coordinate in CSS px.
	pub y:            f64,
	/// Horizontal delta in CSS px.
	pub dx:           f64,
	/// Vertical delta in CSS px.
	pub dy:           f64,
	/// Length of UTF-8 text in the text ring (`KIND_TEXT`).
	pub text_len:     u16,
	/// Auxiliary flags (`INPUT_FLAG_*`).
	pub flags:        u16,
	/// Starting offset in the text ring (`mod TEXT_RING_BYTES`).
	pub text_offset:  u32,
}

/// Shared 4 KiB header at offset 0 of the control arena, matching
/// `AgentHost::ArenaHeader`.
#[repr(C)]
pub struct ArenaHeader {
	// Cache line 0 (0..64): Identity & liveness.
	pub magic:        u64,
	pub version:      u32,
	pub flags:        u32,
	pub host_pid:     AtomicU32,
	pub client_pid:   AtomicU32,
	pub host_alive:   AtomicU32,
	pub client_alive: AtomicU32,
	pub block_id:     u64,
	pub ctl_size:     u32,
	pub reserved0:    [u32; 5],

	// Cache line 1 (64..128): Event trigger & active-window pacing.
	pub target_fps:        AtomicU32,
	pub active_window_ms:  AtomicU32,
	pub host_sleeping:     AtomicU32,
	pub client_sleeping:   AtomicU32,
	pub activity_seq:      AtomicU64,
	pub client_tick_seq:   AtomicU64,
	pub host_wake_count:   AtomicU64,
	pub client_wake_count: AtomicU64,
	pub reserved1:         [u64; 2],

	// Cache line 2 (128..192): Frame seqlock & dimensions.
	pub frame_seq:          AtomicU64,
	pub client_ack_seq:     AtomicU64,
	pub client_reading:     AtomicU32,
	pub pixel_format:       u32,
	pub frame_width:        u32,
	pub frame_height:       u32,
	pub frame_stride:       u32,
	pub dirty_count:        u32,
	pub dirty_overflow:     u32,
	pub reserved2a:         u32,
	pub frame_timestamp_us: u64,
	pub fb_used:            u64,

	// Cache line 3 (192..256): Framebuffer over-resize & deferred trim.
	pub fb_generation:        AtomicU32,
	pub client_fb_generation: AtomicU32,
	pub fb_capacity:          AtomicU64,
	pub fb_max_bytes:         u64,
	pub fb_trim_delay_ms:     u32,
	pub fb_resize_count:      AtomicU32,
	pub fb_trim_count:        AtomicU32,
	pub reserved3a:           u32,
	pub reserved3:            [u64; 3],

	// Cache line 4 (256..320): Fast viewport, focus, mute, cursor & telemetry.
	pub viewport_seq:         AtomicU32,
	pub viewport_ack_seq:     AtomicU32,
	pub desired_width:        AtomicU32,
	pub desired_height:       AtomicU32,
	pub desired_scale_milli:  AtomicU32,
	pub focus_seq:            AtomicU32,
	pub focus_value:          AtomicU32,
	pub muted_seq:            AtomicU32,
	pub muted_value:          AtomicU32,
	pub cursor_seq:           AtomicU32,
	pub dropped_inputs:       AtomicU32,
	pub dropped_audio_frames: AtomicU32,
	pub scroll_x:             AtomicI32,
	pub scroll_y:             AtomicI32,
	pub reserved4:            [u32; 2],

	// Cache line 5 (320..384): Cursor name & input/text ring indices.
	pub cursor_name:     [u8; 32],
	pub input_write_idx: AtomicU64,
	pub input_read_idx:  AtomicU64,
	pub text_write_pos:  AtomicU64,
	pub text_read_pos:   AtomicU64,

	// Cache line 6 (384..448): Audio ring metadata & indices.
	pub audio_sample_rate: AtomicU32,
	pub audio_channels:    AtomicU32,
	pub audio_format:      AtomicU32,
	pub audio_flags:       AtomicU32,
	pub audio_write_pos:   AtomicU64,
	pub audio_read_pos:    AtomicU64,
	pub reserved6:         [u64; 4],

	// Dirty rects (448..1472).
	pub dirty_rects: [ShmRect; MAX_DIRTY_RECTS],

	// Header tail padding (1472..4096).
	pub header_pad: [u8; HEADER_SIZE - 448 - size_of::<ShmRect>() * MAX_DIRTY_RECTS],
}

// Compile-time ABI checks against `Source/WebKit/AgentHost/ShmArena.h`.
const _: () = {
	assert!(size_of::<ShmRect>() == 16);
	assert!(size_of::<ShmInputEvent>() == 64);
	assert!(size_of::<ArenaHeader>() == HEADER_SIZE);
	assert!(offset_of!(ArenaHeader, target_fps) == 64);
	assert!(offset_of!(ArenaHeader, frame_seq) == 128);
	assert!(offset_of!(ArenaHeader, fb_generation) == 192);
	assert!(offset_of!(ArenaHeader, viewport_seq) == 256);
	assert!(offset_of!(ArenaHeader, cursor_name) == 320);
	assert!(offset_of!(ArenaHeader, audio_sample_rate) == 384);
	assert!(offset_of!(ArenaHeader, dirty_rects) == 448);
};

/// A frame update read out of the shared-memory framebuffer.
pub enum ShmFrame {
	/// Full uncompressed frame (either premultiplied RGBA8 or premultiplied
	/// BGRA8).
	Full {
		/// Width in device px.
		width:  u32,
		/// Height in device px.
		height: u32,
		/// Bytes per row.
		stride: u32,
		/// `true`: premultiplied RGBA8; `false`: premultiplied BGRA8.
		rgba:   bool,
		/// `stride * height` pixel bytes.
		data:   Vec<u8>,
	},
	/// Dirty-region update into an existing frame of the same dimensions
	/// (premultiplied RGBA8).
	Patch(WebPatch),
}

/// Events the shared-memory consumer thread forwards to the main thread.
pub enum ShmEvent {
	/// A new frame or dirty-region patch.
	Frame(ShmFrame),
	/// The page's CSS cursor keyword changed.
	Cursor(String),
	/// The host detached or died.
	Closed,
}

/// The page state last set through an arena ([`ShmArena::staged`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Staged {
	/// Width and height in CSS px, and device px per CSS px.
	pub viewport: Option<(u32, u32, f64)>,
	/// Keyboard focus.
	pub focused:  Option<bool>,
	/// Audio muted.
	pub muted:    Option<bool>,
}

/// Mapped framebuffer generation on the client side.
struct FbView {
	generation: u32,
	capacity:   usize,
	data:       *const u8,
	#[cfg(unix)]
	fd:         libc::c_int,
	#[cfg(windows)]
	handle:     *mut c_void,
}

impl FbView {
	/// Opens and maps `<fb_prefix>.fb.<generation>` read-only.
	fn open(fb_prefix: &str, generation: u32, capacity: usize) -> Option<Self> {
		if capacity == 0 {
			return None;
		}
		let path = format!("{fb_prefix}.fb.{generation}");
		#[cfg(unix)]
		{
			let cpath = std::ffi::CString::new(path.as_str()).ok()?;
			// SAFETY: valid C path string.
			let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
			if fd < 0 {
				return None;
			}
			// Unlink immediately after opening: both host and client now hold open
			// descriptors, so even a crash leaves zero files behind.
			// SAFETY: valid C path string.
			unsafe { libc::unlink(cpath.as_ptr()) };
			// SAFETY: mapping `capacity` bytes read-only from valid `fd`.
			let mapped = unsafe {
				libc::mmap(ptr::null_mut(), capacity, libc::PROT_READ, libc::MAP_SHARED, fd, 0)
			};
			if mapped == libc::MAP_FAILED {
				// SAFETY: closing our descriptor.
				unsafe { libc::close(fd) };
				return None;
			}
			Some(Self { generation, capacity, data: mapped.cast::<u8>(), fd })
		}
		#[cfg(windows)]
		{
			use windows_sys::Win32::{
				Foundation::CloseHandle,
				System::Memory::{FILE_MAP_READ, MapViewOfFile, OpenFileMappingW},
			};
			let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
			// SAFETY: NUL-terminated UTF-16 object name.
			let handle = unsafe { OpenFileMappingW(FILE_MAP_READ, 0, wide.as_ptr()) };
			if handle.is_null() {
				return None;
			}
			// SAFETY: mapping `capacity` bytes from valid handle.
			let view = unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, capacity) };
			if view.Value.is_null() {
				// SAFETY: closing valid handle.
				unsafe { CloseHandle(handle) };
				return None;
			}
			Some(Self { generation, capacity, data: view.Value.cast::<u8>(), handle })
		}
	}

	/// Slice of the mapped framebuffer bytes.
	const fn bytes(&self) -> &[u8] {
		// SAFETY: `self.data` is a valid shared read-only mapping of
		// `self.capacity` bytes.
		unsafe { std::slice::from_raw_parts(self.data, self.capacity) }
	}
}

impl Drop for FbView {
	fn drop(&mut self) {
		#[cfg(unix)]
		// SAFETY: unmapping and closing the mapping created in `FbView::open`.
		unsafe {
			libc::munmap(self.data.cast_mut().cast(), self.capacity);
			libc::close(self.fd);
		}
		#[cfg(windows)]
		// SAFETY: unmapping and closing the view and mapping handle created in `FbView::open`.
		unsafe {
			use windows_sys::Win32::{
				Foundation::CloseHandle,
				System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile},
			};
			UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.data.cast_mut().cast() });
			CloseHandle(self.handle);
		}
	}
}

/// Platform-specific handles of an active [`ShmArena`].
struct PlatformHandles {
	ctl_data:          *mut u8,
	#[cfg(unix)]
	ctl_fd:            libc::c_int,
	#[cfg(unix)]
	ctl_path:          String,
	#[cfg(unix)]
	sock_path:         String,
	#[cfg(unix)]
	listen_fd:         parking_lot::Mutex<libc::c_int>,
	#[cfg(unix)]
	peer_fd:           std::sync::atomic::AtomicI32,
	#[cfg(unix)]
	self_pipe:         [libc::c_int; 2],
	#[cfg(windows)]
	ctl_handle:        *mut c_void,
	#[cfg(windows)]
	host_event:        *mut c_void,
	#[cfg(windows)]
	client_event:      *mut c_void,
	#[cfg(windows)]
	stop_event:        *mut c_void,
	#[cfg(windows)]
	host_event_name:   String,
	#[cfg(windows)]
	client_event_name: String,
	#[cfg(windows)]
	ctl_name:          String,
}

// SAFETY: OS descriptors/handles and shared-memory base pointer are accessed
// across the main thread and the consumer thread using lock-free atomics /
// mutexes.
unsafe impl Send for PlatformHandles {}
// SAFETY: same as `Send`.
unsafe impl Sync for PlatformHandles {}

impl Drop for PlatformHandles {
	fn drop(&mut self) {
		#[cfg(unix)]
		// SAFETY: releasing descriptors and mapping created by `ShmArena::create`.
		unsafe {
			if !self.ctl_data.is_null() {
				libc::munmap(self.ctl_data.cast(), CTL_ARENA_SIZE);
			}
			if self.ctl_fd >= 0 {
				libc::close(self.ctl_fd);
			}
			let listen = *self.listen_fd.lock();
			if listen >= 0 {
				libc::close(listen);
			}
			let peer = self.peer_fd.swap(-1, Ordering::AcqRel);
			if peer >= 0 {
				libc::close(peer);
			}
			for fd in self.self_pipe {
				if fd >= 0 {
					libc::close(fd);
				}
			}
			if let Ok(c) = std::ffi::CString::new(self.ctl_path.as_str()) {
				libc::unlink(c.as_ptr());
			}
			if let Ok(c) = std::ffi::CString::new(self.sock_path.as_str()) {
				libc::unlink(c.as_ptr());
			}
		}
		#[cfg(windows)]
		// SAFETY: releasing Windows handles and view created by `ShmArena::create`.
		unsafe {
			use windows_sys::Win32::{
				Foundation::CloseHandle,
				System::Memory::{MEMORY_MAPPED_VIEW_ADDRESS, UnmapViewOfFile},
			};
			if !self.ctl_data.is_null() {
				UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ctl_data.cast() });
			}
			for h in [self.ctl_handle, self.host_event, self.client_event, self.stop_event] {
				if !h.is_null() {
					CloseHandle(h);
				}
			}
		}
	}
}

/// Client side of one block's shared-memory arena.
pub struct ShmArena {
	id:        u64,
	block:     u64,
	flags:     u32,
	fps:       u32,
	fb_prefix: String,
	handles:   PlatformHandles,
	alive:     AtomicBool,
	stopping:  AtomicBool,
	started:   Instant,
	thread:    parking_lot::Mutex<Option<JoinHandle<()>>>,
}

impl ShmArena {
	/// Allocates a new control arena and OS wake trigger for `block`, starts the
	/// consumer thread, and returns the handle whose [`spec`](Self::spec) goes
	/// into `present.to.shm`.
	///
	/// # Errors
	/// The shared memory or wake trigger cannot be created, or the consumer
	/// thread does not start.
	pub fn create(
		block: u64,
		flags: u32,
		fps: u32,
		heard: flume::Sender<Incoming>,
		wake: Wake,
	) -> Result<Arc<Self>, String> {
		let fps = fps.clamp(1, 240);
		let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
		let pid = std::process::id();
		let (fb_prefix, handles) = create_platform(pid, id)?;

		let arena = Arc::new(Self {
			id,
			block,
			flags,
			fps,
			fb_prefix,
			handles,
			alive: AtomicBool::new(true),
			stopping: AtomicBool::new(false),
			started: Instant::now(),
			thread: parking_lot::Mutex::new(None),
		});

		// Initialize control header before handing `spec()` to ABHost.
		let hdr = arena.header();
		// SAFETY: fresh exclusive arena zero-initialized by the OS; we write the
		// initial header before publishing the path/name to ABHost.
		unsafe {
			let base = arena.handles.ctl_data;
			ptr::write_bytes(base, 0, HEADER_SIZE);
			ptr::write(&raw mut (*base.cast::<ArenaHeader>()).magic, MAGIC);
			ptr::write(&raw mut (*base.cast::<ArenaHeader>()).version, VERSION);
			ptr::write(&raw mut (*base.cast::<ArenaHeader>()).flags, flags);
			ptr::write(&raw mut (*base.cast::<ArenaHeader>()).block_id, block);
			ptr::write(&raw mut (*base.cast::<ArenaHeader>()).ctl_size, CTL_ARENA_SIZE as u32);
			ptr::write(&raw mut (*base.cast::<ArenaHeader>()).fb_max_bytes, DEFAULT_MAX_FB_BYTES);
			ptr::write(&raw mut (*base.cast::<ArenaHeader>()).fb_trim_delay_ms, DEFAULT_TRIM_DELAY_MS);
		}
		hdr.client_pid.store(pid, Ordering::Relaxed);
		hdr.target_fps.store(fps, Ordering::Relaxed);
		hdr.active_window_ms
			.store(DEFAULT_ACTIVE_MS, Ordering::Relaxed);
		hdr.client_sleeping.store(0, Ordering::Relaxed);
		hdr.client_alive.store(1, Ordering::Release);

		let consumer = Arc::clone(&arena);
		let join = Builder::new("web-host-shm", Qos::Interactive)
			.spawn(move || consumer.consume_loop(&heard, &wake))
			.map_err(|e| format!("shm: consumer thread failed to start: {e}"))?;
		*arena.thread.lock() = Some(join);
		Ok(arena)
	}

	/// The JSON `"shm"` target object passed in `present.to`.
	pub fn spec(&self) -> Json {
		#[cfg(unix)]
		{
			json!({
				"version": VERSION,
				"ctl": self.handles.ctl_path,
				"fbPrefix": self.fb_prefix,
				"event": self.handles.sock_path,
				"flags": self.flags,
				"fps": self.fps,
				"activeMs": DEFAULT_ACTIVE_MS,
				"trimMs": DEFAULT_TRIM_DELAY_MS,
			})
		}
		#[cfg(windows)]
		{
			json!({
				"version": VERSION,
				"ctl": self.handles.ctl_name,
				"fbPrefix": self.fb_prefix,
				"hostEvent": self.handles.host_event_name,
				"clientEvent": self.handles.client_event_name,
				"flags": self.flags,
				"fps": self.fps,
				"activeMs": DEFAULT_ACTIVE_MS,
				"trimMs": DEFAULT_TRIM_DELAY_MS,
			})
		}
	}

	/// Its number in this process, never used again: what its events carry.
	pub const fn id(&self) -> u64 {
		self.id
	}

	/// The page state set through it, `None` for what never was. The host
	/// says of none of it for sure that it took effect, and takes nothing
	/// more once the arena closed.
	pub fn staged(&self) -> Staged {
		let hdr = self.header();
		let set = |seq: &AtomicU32| seq.load(Ordering::Acquire) != 0;
		Staged {
			viewport: set(&hdr.viewport_seq).then(|| {
				(
					hdr.desired_width.load(Ordering::Relaxed),
					hdr.desired_height.load(Ordering::Relaxed),
					f64::from(hdr.desired_scale_milli.load(Ordering::Relaxed)) / 1000.0,
				)
			}),
			focused:  set(&hdr.focus_seq).then(|| hdr.focus_value.load(Ordering::Relaxed) != 0),
			muted:    set(&hdr.muted_seq).then(|| hdr.muted_value.load(Ordering::Relaxed) != 0),
		}
	}

	/// Whether the channel is still alive.
	pub fn alive(&self) -> bool {
		self.alive.load(Ordering::Acquire) && !self.stopping.load(Ordering::Acquire)
	}

	/// Whether framebuffer pixels are carried through this arena.
	pub const fn carries_frames(&self) -> bool {
		(self.flags & FLAG_FRAMEBUFFER) != 0
	}

	/// Shared control header reference.
	fn header(&self) -> &ArenaHeader {
		// SAFETY: `ctl_data` is page-aligned and maps `CTL_ARENA_SIZE >=
		// HEADER_SIZE` bytes for the lifetime of `self`.
		unsafe { &*self.handles.ctl_data.cast::<ArenaHeader>() }
	}

	/// Base pointer to the SPSC input ring slots.
	fn input_ring_ptr(&self) -> *mut ShmInputEvent {
		// SAFETY: offset and size are verified within `CTL_ARENA_SIZE`.
		unsafe { self.handles.ctl_data.add(INPUT_RING_OFFSET).cast() }
	}

	/// Base pointer to the UTF-8 IME text ring bytes.
	fn text_ring_ptr(&self) -> *mut u8 {
		// SAFETY: offset and size are verified within `CTL_ARENA_SIZE`.
		unsafe { self.handles.ctl_data.add(TEXT_RING_OFFSET) }
	}

	/// Base pointer to the SPSC audio PCM ring bytes.
	fn audio_ring_ptr(&self) -> *const u8 {
		// SAFETY: offset and size are verified within `CTL_ARENA_SIZE`.
		unsafe { self.handles.ctl_data.add(AUDIO_RING_OFFSET).cast_const() }
	}

	/// Microseconds since this arena started.
	fn now_us(&self) -> u64 {
		self.started.elapsed().as_micros() as u64
	}

	/// Signals the host wake event ONLY if the host is currently sleeping (or
	/// when `force` is set).
	fn signal_host(&self, force: bool) {
		fence(Ordering::SeqCst);
		if !force && self.header().host_sleeping.load(Ordering::Acquire) == 0 {
			return;
		}
		#[cfg(unix)]
		{
			let fd = self.handles.peer_fd.load(Ordering::Acquire);
			if fd >= 0 {
				let byte: u8 = 1;
				// SAFETY: non-blocking 1-byte wake ping to connected Unix socket.
				let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
			}
		}
		#[cfg(windows)]
		{
			use windows_sys::Win32::System::Threading::SetEvent;
			// SAFETY: valid auto-reset event handle.
			unsafe { SetEvent(self.handles.host_event) };
		}
	}

	/// Wakes our own consumer thread (e.g. on shutdown or local input activity).
	fn signal_self(&self) {
		#[cfg(unix)]
		{
			let fd = self.handles.self_pipe[1];
			if fd >= 0 {
				let byte: u8 = 1;
				// SAFETY: non-blocking 1-byte ping to internal self-pipe.
				let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
			}
		}
		#[cfg(windows)]
		{
			use windows_sys::Win32::System::Threading::SetEvent;
			// SAFETY: valid manual-reset stop event handle.
			unsafe { SetEvent(self.handles.stop_event) };
		}
	}

	/// The write index of an open input ring with room for `count` entries.
	/// A full one counts them as dropped and wakes the host to drain it.
	fn input_room(&self, count: u32) -> Option<u64> {
		if !self.alive() || (self.flags & FLAG_INPUT) == 0 {
			return None;
		}
		let hdr = self.header();
		let write_idx = hdr.input_write_idx.load(Ordering::Relaxed);
		let read_idx = hdr.input_read_idx.load(Ordering::Acquire);
		let room = (INPUT_RING_CAPACITY as u64).saturating_sub(write_idx.wrapping_sub(read_idx));
		if room < u64::from(count) {
			hdr.dropped_inputs.fetch_add(count, Ordering::Relaxed);
			self.signal_host(true);
			return None;
		}
		Some(write_idx)
	}

	/// Writes `events` from `write_idx` on, where [`input_room`](Self::input_room)
	/// found room for them, and hands them to the host all at once.
	fn publish_inputs(&self, write_idx: u64, events: &[ShmInputEvent]) {
		let mut next = write_idx;
		for event in events {
			let slot = (next as usize) & (INPUT_RING_CAPACITY - 1);
			// SAFETY: SPSC writer owns `slot` until `input_write_idx` advances
			// with Release ordering.
			unsafe {
				ptr::write(self.input_ring_ptr().add(slot), *event);
			}
			next = next.wrapping_add(1);
		}
		let hdr = self.header();
		hdr.input_write_idx.store(next, Ordering::Release);
		hdr.activity_seq.fetch_add(1, Ordering::Release);
		self.signal_host(false);
	}

	/// Pushes one raw [`ShmInputEvent`] (and optional UTF-8 text payload) into
	/// the lock-free input ring. Returns `false` if the ring is full or closed.
	pub fn push_raw_input(&self, mut event: ShmInputEvent, text: &[u8]) -> bool {
		let Some(write_idx) = self.input_room(1) else {
			return false;
		};
		let hdr = self.header();

		if !text.is_empty() {
			let len = text.len().min(TEXT_RING_BYTES).min(usize::from(u16::MAX));
			let text_write = hdr.text_write_pos.load(Ordering::Relaxed);
			let text_read = hdr.text_read_pos.load(Ordering::Acquire);
			if (TEXT_RING_BYTES as u64).saturating_sub(text_write.wrapping_sub(text_read)) < len as u64
			{
				hdr.dropped_inputs.fetch_add(1, Ordering::Relaxed);
				self.signal_host(true);
				return false;
			}
			let start = (text_write as usize) & (TEXT_RING_BYTES - 1);
			let first = len.min(TEXT_RING_BYTES - start);
			// SAFETY: SPSC writer owns `[text_write .. text_write + len)` inside
			// the text ring.
			unsafe {
				ptr::copy_nonoverlapping(text.as_ptr(), self.text_ring_ptr().add(start), first);
				if len > first {
					ptr::copy_nonoverlapping(
						text.as_ptr().add(first),
						self.text_ring_ptr(),
						len - first,
					);
				}
			}
			hdr.text_write_pos
				.store(text_write.wrapping_add(len as u64), Ordering::Release);
			event.text_offset = start as u32;
			event.text_len = len as u16;
		}

		self.publish_inputs(write_idx, &[event]);
		true
	}

	/// Encodes a platform [`Input`] event (device px divided by `scale`) and
	/// enqueues it into the shared input ring.
	pub fn push_input(&self, input: &Input, scale: f64) -> bool {
		let scale = if scale > 0.0 { scale } else { 1.0 };
		let ts = self.now_us();
		let mods = |held: Held| -> u8 {
			(u8::from(held.shift) * MOD_SHIFT)
				| (u8::from(held.ctrl) * MOD_CTRL)
				| (u8::from(held.alt) * MOD_ALT)
				| (u8::from(held.meta) * MOD_META)
		};
		match input {
			Input::Motion { x, y, held, .. } => self.push_raw_input(
				ShmInputEvent {
					kind: KIND_MOUSE_MOVE,
					modifiers: mods(*held),
					timestamp_us: ts,
					x: x / scale,
					y: y / scale,
					..ShmInputEvent::default()
				},
				&[],
			),
			Input::Button { x, y, button, pressed, clicks, held, .. } => {
				let btn = match button {
					PointerButton::Primary => 1,
					PointerButton::Auxiliary => 2,
					PointerButton::Secondary => 3,
					PointerButton::Back => 4,
					PointerButton::Forward => 5,
				};
				self.push_raw_input(
					ShmInputEvent {
						kind: KIND_MOUSE_BUTTON,
						action: u8::from(*pressed),
						button: btn,
						modifiers: mods(*held),
						clicks: *clicks,
						timestamp_us: ts,
						x: x / scale,
						y: y / scale,
						..ShmInputEvent::default()
					},
					&[],
				)
			},
			Input::Leave => self.push_raw_input(
				ShmInputEvent {
					kind: KIND_LEAVE,
					timestamp_us: ts,
					x: -1.0,
					y: -1.0,
					..ShmInputEvent::default()
				},
				&[],
			),
			Input::Scroll { x, y, dx, dy, held, step } => {
				let (action, flags) = match step {
					WheelStep::Gesture => (0, INPUT_FLAG_PRECISE),
					WheelStep::End => (1, INPUT_FLAG_PRECISE | INPUT_FLAG_STOP),
					WheelStep::Notch => (2, 0),
				};
				let event = ShmInputEvent {
					kind: KIND_WHEEL,
					action,
					modifiers: mods(*held),
					timestamp_us: ts,
					x: x / scale,
					y: y / scale,
					flags,
					..ShmInputEvent::default()
				};
				if *step != WheelStep::End {
					let (dx, dy) = (dx / scale, dy / scale);
					return self.push_raw_input(ShmInputEvent { dx, dy, ..event }, &[]);
				}
				// Published together: the host never drains one end alone.
				let Some(write_idx) = self.input_room(2) else {
					return false;
				};
				let second = ShmInputEvent { modifiers: mods(second_end(*held)), ..event };
				self.publish_inputs(write_idx, &[event, second]);
				true
			},
			Input::Key { code, sym, pressed, text, held } => {
				if let Some(text) = text.as_deref().filter(|t| t.chars().nth(1).is_some()) {
					return if *pressed { self.push_text(text) } else { true };
				}
				self.push_raw_input(
					ShmInputEvent {
						kind: KIND_KEY,
						action: u8::from(*pressed),
						modifiers: mods(*held),
						keycode: *code,
						keysym: *sym,
						timestamp_us: ts,
						..ShmInputEvent::default()
					},
					&[],
				)
			},
			Input::Touch { id, phase, x, y } => {
				let action = match phase {
					TouchPhase::Down => 0,
					TouchPhase::Motion => 1,
					TouchPhase::Up => 2,
				};
				self.push_raw_input(
					ShmInputEvent {
						kind: KIND_TOUCH,
						action,
						clicks: *id as u32,
						timestamp_us: ts,
						x: x / scale,
						y: y / scale,
						..ShmInputEvent::default()
					},
					&[],
				)
			},
		}
	}

	/// Commits UTF-8 IME text directly through the input + text rings.
	pub fn push_text(&self, text: &str) -> bool {
		if text.is_empty() {
			return true;
		}
		self.push_raw_input(
			ShmInputEvent { kind: KIND_TEXT, timestamp_us: self.now_us(), ..ShmInputEvent::default() },
			text.as_bytes(),
		)
	}

	/// Coalesces a viewport resize into the shared header (zero JSON queue lag).
	pub fn set_viewport(&self, width: u32, height: u32, scale: f64) {
		if !self.alive() {
			return;
		}
		let hdr = self.header();
		let scale_milli = (scale.clamp(0.25, 8.0) * 1000.0).round() as u32;
		hdr.desired_width
			.store(width.clamp(1, 16384), Ordering::Relaxed);
		hdr.desired_height
			.store(height.clamp(1, 16384), Ordering::Relaxed);
		hdr.desired_scale_milli
			.store(scale_milli, Ordering::Relaxed);
		hdr.viewport_seq.fetch_add(1, Ordering::Release);
		hdr.activity_seq.fetch_add(1, Ordering::Release);
		self.signal_host(false);
	}

	/// Updates keyboard focus through the shared header.
	pub fn set_focus(&self, focused: bool) {
		if !self.alive() {
			return;
		}
		let hdr = self.header();
		hdr.focus_value.store(u32::from(focused), Ordering::Relaxed);
		hdr.focus_seq.fetch_add(1, Ordering::Release);
		hdr.activity_seq.fetch_add(1, Ordering::Release);
		self.signal_host(false);
	}

	/// Updates page audio mute state through the shared header.
	pub fn set_muted(&self, muted: bool) {
		if !self.alive() {
			return;
		}
		let hdr = self.header();
		hdr.muted_value.store(u32::from(muted), Ordering::Relaxed);
		hdr.muted_seq.fetch_add(1, Ordering::Release);
		hdr.activity_seq.fetch_add(1, Ordering::Release);
		self.signal_host(false);
	}

	/// Fires a display refresh tick through the shared header.
	#[allow(dead_code, reason = "invoked by display-refresh pacing integrations")]
	pub fn tick(&self) {
		if !self.alive() {
			return;
		}
		let hdr = self.header();
		hdr.client_tick_seq.fetch_add(1, Ordering::Release);
		hdr.activity_seq.fetch_add(1, Ordering::Release);
		self.signal_host(false);
	}

	/// Updates the continuous active-window target refresh rate.
	#[allow(dead_code, reason = "invoked when display refresh rate changes")]
	pub fn set_target_fps(&self, fps: u32) {
		if !self.alive() {
			return;
		}
		self
			.header()
			.target_fps
			.store(fps.clamp(1, 240), Ordering::Relaxed);
	}

	/// Returns `(sample_rate, channels)` of the SPSC audio PCM ring.
	#[cfg_attr(
		not(test),
		allow(dead_code, reason = "consumed by audio bridge when host streams PCM")
	)]
	pub fn audio_format(&self) -> (u32, u32) {
		let hdr = self.header();
		(hdr.audio_sample_rate.load(Ordering::Acquire), hdr.audio_channels.load(Ordering::Acquire))
	}

	/// Reads available interleaved `f32` PCM samples from the audio ring into
	/// `out`. Returns the number of `f32` samples read.
	#[cfg_attr(
		not(test),
		allow(dead_code, reason = "consumed by audio bridge when host streams PCM")
	)]
	pub fn read_audio(&self, out: &mut [f32]) -> usize {
		if !self.alive() || out.is_empty() {
			return 0;
		}
		let hdr = self.header();
		let format = hdr.audio_format.load(Ordering::Acquire);
		if format != 0 && format != AUDIO_FORMAT_F32LE {
			return 0;
		}
		let write_pos = hdr.audio_write_pos.load(Ordering::Acquire);
		let read_pos = hdr.audio_read_pos.load(Ordering::Relaxed);
		let avail_bytes = write_pos.wrapping_sub(read_pos) as usize;
		if avail_bytes < size_of::<f32>() {
			return 0;
		}
		let max_bytes = size_of_val(out).min(avail_bytes).min(AUDIO_RING_BYTES);
		let read_bytes = max_bytes - (max_bytes % size_of::<f32>());
		if read_bytes == 0 {
			return 0;
		}
		let dst = out.as_mut_ptr().cast::<u8>();
		let start = (read_pos as usize) & (AUDIO_RING_BYTES - 1);
		let first = read_bytes.min(AUDIO_RING_BYTES - start);
		// SAFETY: SPSC reader reads `[read_pos .. read_pos + read_bytes)`
		// published by Release store.
		unsafe {
			ptr::copy_nonoverlapping(self.audio_ring_ptr().add(start), dst, first);
			if read_bytes > first {
				ptr::copy_nonoverlapping(self.audio_ring_ptr(), dst.add(first), read_bytes - first);
			}
		}
		hdr.audio_read_pos
			.store(read_pos.wrapping_add(read_bytes as u64), Ordering::Release);
		read_bytes / size_of::<f32>()
	}

	/// Cleanly closes the shared arena, wakes the host and consumer thread, and
	/// joins the consumer thread.
	pub fn close(&self) {
		if self.stopping.swap(true, Ordering::AcqRel) {
			return;
		}
		self.alive.store(false, Ordering::Release);
		self.header().client_alive.store(0, Ordering::Release);
		self.signal_host(true);
		self.signal_self();
		if let Some(join) = self.thread.lock().take() {
			let _ = join.join();
		}
	}

	/// Consumer thread: accepts POSIX peer socket, then alternates between an
	/// active-burst loop at `target_fps` and kernel sleep when idle.
	fn consume_loop(&self, heard: &flume::Sender<Incoming>, wake: &Wake) {
		let notify = |event: ShmEvent| {
			if heard
				.send(Incoming::Shm { block: self.block, arena: self.id, event })
				.is_ok()
			{
				wake.wake();
			}
		};
		if !self.accept_peer() {
			self.alive.store(false, Ordering::Release);
			// What was set through it meanwhile has to reach the host otherwise.
			if !self.stopping.load(Ordering::Acquire) {
				notify(ShmEvent::Closed);
			}
			return;
		}
		let hdr = self.header();
		let active_ms = || {
			hdr.active_window_ms
				.load(Ordering::Relaxed)
				.clamp(50, 60_000)
		};
		let frame_period = || {
			let fps = hdr.target_fps.load(Ordering::Relaxed).clamp(1, 240);
			Duration::from_micros(1_000_000 / u64::from(fps))
		};

		let mut fb: Option<FbView> = None;
		let mut last_frame_seq = 0_u64;
		let mut last_cursor_seq = 0_u32;
		let mut last_size: Option<(u32, u32)> = None;
		let mut last_activity_seq = hdr.activity_seq.load(Ordering::Acquire);
		let mut active_until = Instant::now() + Duration::from_millis(u64::from(active_ms()));
		let mut host_seen_alive = false;

		while !self.stopping.load(Ordering::Acquire) {
			let host_alive = hdr.host_alive.load(Ordering::Acquire) != 0;
			if host_alive {
				host_seen_alive = true;
			} else if host_seen_alive {
				self.alive.store(false, Ordering::Release);
				notify(ShmEvent::Closed);
				return;
			}

			let mut activity = false;
			let act_seq = hdr.activity_seq.load(Ordering::Acquire);
			if act_seq != last_activity_seq {
				last_activity_seq = act_seq;
				activity = true;
			}

			// 1. Check for cursor update (even/odd seqlock).
			let cseq = hdr.cursor_seq.load(Ordering::Acquire);
			if cseq != last_cursor_seq && cseq.is_multiple_of(2) {
				let mut buf = [0_u8; 32];
				// SAFETY: copying 32-byte cursor name under seqlock verification.
				unsafe {
					ptr::copy_nonoverlapping(hdr.cursor_name.as_ptr(), buf.as_mut_ptr(), buf.len());
				}
				fence(Ordering::Acquire);
				if hdr.cursor_seq.load(Ordering::Acquire) == cseq {
					last_cursor_seq = cseq;
					activity = true;
					let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
					if let Ok(name) = std::str::from_utf8(&buf[..len])
						&& !name.is_empty()
					{
						notify(ShmEvent::Cursor(name.to_owned()));
					}
				}
			}

			// 2. Check for framebuffer generation switch (grow or deferred trim)
			//    even before reading pixels.
			let fb_gen = hdr.fb_generation.load(Ordering::Acquire);
			if fb_gen > 0 && fb.as_ref().is_none_or(|v| v.generation != fb_gen) {
				let cap = hdr.fb_capacity.load(Ordering::Acquire) as usize;
				if let Some(next) = FbView::open(&self.fb_prefix, fb_gen, cap) {
					fb = Some(next);
					hdr.client_fb_generation.store(fb_gen, Ordering::Release);
					self.signal_host(false);
					activity = true;
				}
			}

			// 3. Check for new frame (even/odd seqlock + dirty-region partial
			//    reads).
			if self.carries_frames()
				&& let Some(view) = &fb
			{
				let fseq = hdr.frame_seq.load(Ordering::Acquire);
				if fseq != last_frame_seq
					&& fseq.is_multiple_of(2)
					&& let Some(frame) = self.read_frame(view, fseq, last_size)
				{
					last_frame_seq = fseq;
					last_size = match &frame {
						ShmFrame::Full { width, height, .. } => Some((*width, *height)),
						ShmFrame::Patch(patch) => Some((patch.width, patch.height)),
					};
					hdr.client_ack_seq.store(fseq, Ordering::Release);
					activity = true;
					notify(ShmEvent::Frame(frame));
				}
			}

			let now = Instant::now();
			if activity {
				active_until = now + Duration::from_millis(u64::from(active_ms()));
			}

			if now < active_until {
				let remaining = active_until.saturating_duration_since(now);
				let wait = frame_period().min(remaining).max(Duration::from_millis(1));
				if !self.wait_event(Some(wait)) {
					self.alive.store(false, Ordering::Release);
					notify(ShmEvent::Closed);
					return;
				}
				continue;
			}

			// Idle: publish sleeping state, double-check all pending sequences,
			// then park in kernel.
			hdr.client_sleeping.store(1, Ordering::SeqCst);
			fence(Ordering::SeqCst);
			let pending = hdr.frame_seq.load(Ordering::Acquire) != last_frame_seq
				|| hdr.cursor_seq.load(Ordering::Acquire) != last_cursor_seq
				|| hdr.activity_seq.load(Ordering::Acquire) != last_activity_seq
				|| (hdr.fb_generation.load(Ordering::Acquire) > 0
					&& fb
						.as_ref()
						.is_none_or(|v| v.generation != hdr.fb_generation.load(Ordering::Acquire)));
			if pending {
				hdr.client_sleeping.store(0, Ordering::Release);
				active_until = Instant::now() + Duration::from_millis(u64::from(active_ms()));
				continue;
			}

			let ok = self.wait_event(None);
			hdr.client_sleeping.store(0, Ordering::Release);
			if !ok {
				self.alive.store(false, Ordering::Release);
				notify(ShmEvent::Closed);
				return;
			}
			active_until = Instant::now() + Duration::from_millis(u64::from(active_ms()));
		}
	}

	/// Reads frame `expected_seq` from `view` under the seqlock, returning
	/// either a full frame (first frame, resize, or dirty overflow) or a
	/// dirty-region [`WebPatch`].
	fn read_frame(
		&self,
		view: &FbView,
		expected_seq: u64,
		last_size: Option<(u32, u32)>,
	) -> Option<ShmFrame> {
		let hdr = self.header();
		hdr.client_reading.store(1, Ordering::Release);
		fence(Ordering::SeqCst);

		// Re-check seqlock before reading metadata and pixels.
		if hdr.frame_seq.load(Ordering::Acquire) != expected_seq {
			hdr.client_reading.store(0, Ordering::Release);
			return None;
		}
		if hdr.fb_generation.load(Ordering::Acquire) != view.generation {
			hdr.client_reading.store(0, Ordering::Release);
			return None;
		}

		let width = hdr.frame_width;
		let height = hdr.frame_height;
		let stride = hdr.frame_stride;
		let format = hdr.pixel_format;
		let dirty_overflow = hdr.dirty_overflow != 0;
		let dirty_count = (hdr.dirty_count as usize).min(MAX_DIRTY_RECTS);
		let mut rects = [ShmRect::default(); MAX_DIRTY_RECTS];
		rects[..dirty_count].copy_from_slice(&hdr.dirty_rects[..dirty_count]);

		let needed = (stride as usize).checked_mul(height as usize)?;
		let bytes = view.bytes();
		if width == 0 || height == 0 || stride < width * 4 || needed > bytes.len() {
			hdr.client_reading.store(0, Ordering::Release);
			return None;
		}

		let is_rgba = match format {
			PIXEL_FORMAT_RGBA8 => true,
			PIXEL_FORMAT_BGRA8 => false,
			_ => {
				hdr.client_reading.store(0, Ordering::Release);
				return None;
			},
		};
		let need_full = dirty_overflow || dirty_count == 0 || last_size != Some((width, height));

		let frame = if need_full {
			let data = bytes[..needed].to_vec();
			ShmFrame::Full { width, height, stride, rgba: is_rgba, data }
		} else {
			let mut regions = Vec::with_capacity(dirty_count);
			for rect in &rects[..dirty_count] {
				if rect.x >= width || rect.y >= height || rect.width == 0 || rect.height == 0 {
					continue;
				}
				let rw = rect.width.min(width - rect.x);
				let rh = rect.height.min(height - rect.y);
				let row_bytes = rw as usize * 4;
				let mut pixels = Vec::with_capacity(row_bytes * rh as usize);
				for row in 0..rh as usize {
					let off = (rect.y as usize + row) * stride as usize + rect.x as usize * 4;
					let src = &bytes[off..off + row_bytes];
					if is_rgba {
						pixels.extend_from_slice(src);
					} else {
						for px in src.as_chunks::<4>().0 {
							pixels.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
						}
					}
				}
				regions.push((WebRect { x: rect.x, y: rect.y, width: rw, height: rh }, pixels));
			}
			ShmFrame::Patch(WebPatch { width, height, regions })
		};

		fence(Ordering::Acquire);
		hdr.client_reading.store(0, Ordering::Release);
		if hdr.frame_seq.load(Ordering::Acquire) != expected_seq {
			// Host started overwriting concurrently; discard and retry on next
			// loop iteration.
			return None;
		}
		Some(frame)
	}

	/// Waits for `ABHost` to connect to the POSIX wake socket (no-op on
	/// Windows).
	fn accept_peer(&self) -> bool {
		#[cfg(windows)]
		{
			true
		}
		#[cfg(unix)]
		{
			let listen_fd = *self.handles.listen_fd.lock();
			if listen_fd < 0 {
				return false;
			}
			let deadline = Instant::now() + Duration::from_secs(10);
			while !self.stopping.load(Ordering::Acquire) {
				let remain = deadline.saturating_duration_since(Instant::now());
				if remain.is_zero() {
					return false;
				}
				let timeout_ms = remain.as_millis().min(200) as libc::c_int;
				let mut fds =
					[libc::pollfd { fd: listen_fd, events: libc::POLLIN, revents: 0 }, libc::pollfd {
						fd:      self.handles.self_pipe[0],
						events:  libc::POLLIN,
						revents: 0,
					}];
				// SAFETY: valid pollfd array of length 2.
				let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
				if ready < 0 {
					let err = std::io::Error::last_os_error();
					if err.kind() == std::io::ErrorKind::Interrupted {
						continue;
					}
					return false;
				}
				if fds[1].revents & libc::POLLIN != 0 {
					return false;
				}
				if fds[0].revents & libc::POLLIN != 0 {
					// SAFETY: accepting connection from ABHost on valid listening
					// Unix socket.
					let peer = unsafe { libc::accept(listen_fd, ptr::null_mut(), ptr::null_mut()) };
					if peer < 0 {
						continue;
					}
					// SAFETY: setting CLOEXEC + NONBLOCK on accepted descriptor.
					unsafe {
						libc::fcntl(peer, libc::F_SETFD, libc::FD_CLOEXEC);
						let fl = libc::fcntl(peer, libc::F_GETFL, 0);
						if fl >= 0 {
							libc::fcntl(peer, libc::F_SETFL, fl | libc::O_NONBLOCK);
						}
					}
					self.handles.peer_fd.store(peer, Ordering::Release);
					// Close listener and unlink both `.sock` and `.ctl` now that
					// both sides hold open fds.
					let mut guard = self.handles.listen_fd.lock();
					if *guard >= 0 {
						// SAFETY: closing listening socket we own.
						unsafe { libc::close(*guard) };
						*guard = -1;
					}
					drop(guard);
					for path in [&self.handles.sock_path, &self.handles.ctl_path] {
						if let Ok(c) = std::ffi::CString::new(path.as_str()) {
							// SAFETY: valid C path string.
							unsafe { libc::unlink(c.as_ptr()) };
						}
					}
					return true;
				}
			}
			false
		}
	}

	/// Waits for a wake event from the host (or stop request), up to `timeout`
	/// (`None` = infinite). Returns `false` if the peer died or `self` is
	/// stopping.
	fn wait_event(&self, timeout: Option<Duration>) -> bool {
		#[cfg(unix)]
		{
			let peer = self.handles.peer_fd.load(Ordering::Acquire);
			if peer < 0 {
				return false;
			}
			let timeout_ms = match timeout {
				Some(d) => d.as_millis().clamp(1, i32::MAX as u128) as libc::c_int,
				None => -1,
			};
			let mut fds =
				[libc::pollfd { fd: peer, events: libc::POLLIN, revents: 0 }, libc::pollfd {
					fd:      self.handles.self_pipe[0],
					events:  libc::POLLIN,
					revents: 0,
				}];
			// SAFETY: valid pollfd array of length 2.
			let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
			if ready < 0 {
				return std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted;
			}
			if fds[1].revents & libc::POLLIN != 0 || self.stopping.load(Ordering::Acquire) {
				return false;
			}
			if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
				return false;
			}
			if fds[0].revents & libc::POLLIN != 0 {
				let mut sink = [0_u8; 64];
				loop {
					// SAFETY: draining non-blocking wake bytes.
					let n = unsafe { libc::read(peer, sink.as_mut_ptr().cast(), sink.len()) };
					if n == 0 {
						return false;
					}
					if n < 0 {
						break;
					}
				}
			}
			true
		}
		#[cfg(windows)]
		{
			use windows_sys::Win32::{
				Foundation::WAIT_OBJECT_0,
				System::Threading::{INFINITE, WaitForMultipleObjects},
			};
			let ms = match timeout {
				Some(d) => d.as_millis().clamp(1, u32::MAX as u128 - 1) as u32,
				None => INFINITE,
			};
			let handles = [self.handles.client_event, self.handles.stop_event];
			// SAFETY: two valid event handles owned by `self`.
			let waited = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, ms) };
			waited != WAIT_OBJECT_0 + 1 && !self.stopping.load(Ordering::Acquire)
		}
	}
}

impl Drop for ShmArena {
	fn drop(&mut self) {
		self.close();
		// The host removes its framebuffer's file with its side of the arena,
		// unless it crashed before the consumer thread got to open it.
		#[cfg(unix)]
		{
			let generation = self.header().fb_generation.load(Ordering::Acquire);
			if generation > 0 {
				let _ = std::fs::remove_file(format!("{}.fb.{generation}", self.fb_prefix));
			}
		}
	}
}

/// Creates the platform shared-memory control object and wake trigger.
fn create_platform(pid: u32, id: u64) -> Result<(String, PlatformHandles), String> {
	#[cfg(unix)]
	{
		// Keep POSIX paths short (< 104 bytes for macOS `sockaddr_un.sun_path`).
		let shm_dir = {
			#[cfg(target_os = "linux")]
			{
				let dev_shm = std::path::Path::new("/dev/shm");
				if dev_shm.is_dir() && is_writable(dev_shm) {
					dev_shm.to_path_buf()
				} else {
					short_temp_dir()
				}
			}
			#[cfg(not(target_os = "linux"))]
			{
				short_temp_dir()
			}
		};
		let sock_dir = short_temp_dir();
		let tag = format!("abshm-{pid}-{id}");
		let ctl_path = shm_dir
			.join(format!("{tag}.ctl"))
			.to_string_lossy()
			.into_owned();
		let fb_prefix = shm_dir.join(&tag).to_string_lossy().into_owned();
		let sock_path = sock_dir
			.join(format!("{tag}.s"))
			.to_string_lossy()
			.into_owned();

		let ctl_c = std::ffi::CString::new(ctl_path.as_str())
			.map_err(|_| String::from("shm: invalid control path"))?;
		// SAFETY: creating private `0600` control arena file.
		let ctl_fd = unsafe {
			libc::open(
				ctl_c.as_ptr(),
				libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC,
				0o600,
			)
		};
		if ctl_fd < 0 {
			return Err(format!(
				"shm: cannot create control arena: {}",
				std::io::Error::last_os_error()
			));
		}
		// SAFETY: sizing valid fd to `CTL_ARENA_SIZE`.
		if unsafe { libc::ftruncate(ctl_fd, CTL_ARENA_SIZE as libc::off_t) } < 0 {
			let err = std::io::Error::last_os_error();
			// SAFETY: cleaning up fd/file on failure.
			unsafe {
				libc::close(ctl_fd);
				libc::unlink(ctl_c.as_ptr());
			}
			return Err(format!("shm: ftruncate control arena failed: {err}"));
		}
		// SAFETY: mapping `CTL_ARENA_SIZE` bytes read/write shared.
		let mapped = unsafe {
			libc::mmap(
				ptr::null_mut(),
				CTL_ARENA_SIZE,
				libc::PROT_READ | libc::PROT_WRITE,
				libc::MAP_SHARED,
				ctl_fd,
				0,
			)
		};
		if mapped == libc::MAP_FAILED {
			let err = std::io::Error::last_os_error();
			// SAFETY: cleaning up fd/file on failure.
			unsafe {
				libc::close(ctl_fd);
				libc::unlink(ctl_c.as_ptr());
			}
			return Err(format!("shm: mmap control arena failed: {err}"));
		}

		// Create listening Unix domain socket for bidirectional event triggers.
		// SAFETY: standard AF_UNIX socket syscall.
		let listen_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
		if listen_fd < 0 {
			let err = std::io::Error::last_os_error();
			// SAFETY: cleaning up mapping/fd on failure.
			unsafe {
				libc::munmap(mapped, CTL_ARENA_SIZE);
				libc::close(ctl_fd);
				libc::unlink(ctl_c.as_ptr());
			}
			return Err(format!("shm: cannot create wake socket: {err}"));
		}
		// SAFETY: setting CLOEXEC on listening socket.
		unsafe { libc::fcntl(listen_fd, libc::F_SETFD, libc::FD_CLOEXEC) };
		let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
		addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
		let path_bytes = sock_path.as_bytes();
		if path_bytes.len() >= addr.sun_path.len() {
			// SAFETY: cleaning up on failure.
			unsafe {
				libc::close(listen_fd);
				libc::munmap(mapped, CTL_ARENA_SIZE);
				libc::close(ctl_fd);
				libc::unlink(ctl_c.as_ptr());
			}
			return Err(format!("shm: wake socket path too long ({sock_path})"));
		}
		for (i, &b) in path_bytes.iter().enumerate() {
			addr.sun_path[i] = b as libc::c_char;
		}
		if let Ok(sc) = std::ffi::CString::new(sock_path.as_str()) {
			// SAFETY: remove any stale path with same name.
			unsafe { libc::unlink(sc.as_ptr()) };
		}
		// SAFETY: binding valid `sockaddr_un`.
		let bound = unsafe {
			libc::bind(
				listen_fd,
				(&raw const addr).cast::<libc::sockaddr>(),
				size_of::<libc::sockaddr_un>() as libc::socklen_t,
			)
		};
		if bound < 0 || unsafe { libc::listen(listen_fd, 1) } < 0 {
			let err = std::io::Error::last_os_error();
			// SAFETY: cleaning up on failure.
			unsafe {
				libc::close(listen_fd);
				libc::munmap(mapped, CTL_ARENA_SIZE);
				libc::close(ctl_fd);
				libc::unlink(ctl_c.as_ptr());
			}
			return Err(format!("shm: cannot bind/listen wake socket: {err}"));
		}

		let mut self_pipe = [-1_i32; 2];
		// SAFETY: creating internal self-pipe for clean shutdown wakeup.
		if unsafe { libc::pipe(self_pipe.as_mut_ptr()) } < 0 {
			let err = std::io::Error::last_os_error();
			// SAFETY: cleaning up on failure.
			unsafe {
				libc::close(listen_fd);
				libc::munmap(mapped, CTL_ARENA_SIZE);
				libc::close(ctl_fd);
				libc::unlink(ctl_c.as_ptr());
			}
			return Err(format!("shm: cannot create self pipe: {err}"));
		}
		for fd in self_pipe {
			// SAFETY: setting CLOEXEC + NONBLOCK on self-pipe ends.
			unsafe {
				libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
				let fl = libc::fcntl(fd, libc::F_GETFL, 0);
				if fl >= 0 {
					libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
				}
			}
		}

		Ok((fb_prefix, PlatformHandles {
			ctl_data: mapped.cast::<u8>(),
			ctl_fd,
			ctl_path,
			sock_path,
			listen_fd: parking_lot::Mutex::new(listen_fd),
			peer_fd: std::sync::atomic::AtomicI32::new(-1),
			self_pipe,
		}))
	}

	#[cfg(windows)]
	{
		use windows_sys::Win32::{
			Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
			System::{
				Memory::{CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE},
				Threading::CreateEventW,
			},
		};
		let fb_prefix = format!("Local\\abshm-{pid}-{id}");
		let ctl_name = format!("{fb_prefix}-ctl");
		let host_event_name = format!("{fb_prefix}-h");
		let client_event_name = format!("{fb_prefix}-c");

		let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
		let ctl_w = wide(&ctl_name);
		let host_w = wide(&host_event_name);
		let client_w = wide(&client_event_name);

		// SAFETY: creating pagefile-backed shared memory mapping of
		// `CTL_ARENA_SIZE` bytes.
		let ctl_handle = unsafe {
			CreateFileMappingW(
				INVALID_HANDLE_VALUE,
				ptr::null(),
				PAGE_READWRITE,
				0,
				CTL_ARENA_SIZE as u32,
				ctl_w.as_ptr(),
			)
		};
		if ctl_handle.is_null() {
			return Err(format!(
				"shm: CreateFileMappingW failed: {}",
				std::io::Error::last_os_error()
			));
		}
		// SAFETY: mapping control arena read/write.
		let view = unsafe { MapViewOfFile(ctl_handle, FILE_MAP_ALL_ACCESS, 0, 0, CTL_ARENA_SIZE) };
		if view.Value.is_null() {
			let err = std::io::Error::last_os_error();
			// SAFETY: closing handle on failure.
			unsafe { CloseHandle(ctl_handle) };
			return Err(format!("shm: MapViewOfFile failed: {err}"));
		}
		// SAFETY: creating two named auto-reset events and one unnamed
		// manual-reset stop event.
		let host_event = unsafe { CreateEventW(ptr::null(), 0, 0, host_w.as_ptr()) };
		let client_event = unsafe { CreateEventW(ptr::null(), 0, 0, client_w.as_ptr()) };
		let stop_event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
		if host_event.is_null() || client_event.is_null() || stop_event.is_null() {
			let err = std::io::Error::last_os_error();
			// SAFETY: closing partially created handles.
			unsafe {
				use windows_sys::Win32::System::Memory::UnmapViewOfFile;
				UnmapViewOfFile(view);
				CloseHandle(ctl_handle);
				for h in [host_event, client_event, stop_event] {
					if !h.is_null() {
						CloseHandle(h);
					}
				}
			}
			return Err(format!("shm: CreateEventW failed: {err}"));
		}

		Ok((fb_prefix, PlatformHandles {
			ctl_data: view.Value.cast::<u8>(),
			ctl_handle,
			host_event,
			client_event,
			stop_event,
			host_event_name,
			client_event_name,
			ctl_name,
		}))
	}
}

/// A short temporary directory so Unix domain socket paths stay well under 104
/// bytes.
#[cfg(unix)]
fn short_temp_dir() -> std::path::PathBuf {
	let dir = std::env::temp_dir();
	if dir.to_string_lossy().len() <= 64 {
		dir
	} else {
		std::path::PathBuf::from("/tmp")
	}
}

/// Whether `dir` is writable by this process.
#[cfg(target_os = "linux")]
fn is_writable(dir: &std::path::Path) -> bool {
	let Ok(c) = std::ffi::CString::new(dir.to_string_lossy().as_ref()) else {
		return false;
	};
	// SAFETY: valid C path string.
	unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn input_and_text_rings_round_trip_and_wrap() {
		let (tx, _rx) = flume::unbounded();
		let arena = ShmArena::create(1, FLAG_INPUT | FLAG_AUDIO, 60, tx, Wake::new(|| {}))
			.expect("shm arena should allocate");

		assert!(arena.push_input(
			&Input::Motion { x: 200.0, y: 100.0, buttons: 0, held: Held::default() },
			2.0,
		));
		assert!(arena.push_text("hello 世界"));

		let hdr = arena.header();
		assert_eq!(hdr.input_write_idx.load(Ordering::Acquire), 2);
		assert_eq!(hdr.input_read_idx.load(Ordering::Acquire), 0);

		// SAFETY: reading the two entries we just wrote.
		let first = unsafe { ptr::read(arena.input_ring_ptr()) };
		let second = unsafe { ptr::read(arena.input_ring_ptr().add(1)) };
		assert_eq!(first.kind, KIND_MOUSE_MOVE);
		assert_eq!(first.x, 100.0);
		assert_eq!(first.y, 50.0);

		assert_eq!(second.kind, KIND_TEXT);
		let mut text = vec![0_u8; usize::from(second.text_len)];
		// SAFETY: reading the text bytes we just wrote at `text_offset`.
		unsafe {
			ptr::copy_nonoverlapping(
				arena.text_ring_ptr().add(second.text_offset as usize),
				text.as_mut_ptr(),
				text.len(),
			);
		}
		assert_eq!(std::str::from_utf8(&text).unwrap(), "hello 世界");

		arena.close();
	}

	#[test]
	fn a_scroll_gesture_ends_twice_without_travel() {
		let (tx, _rx) = flume::unbounded();
		let arena =
			ShmArena::create(1, FLAG_INPUT, 60, tx, Wake::Noop).expect("shm arena should allocate");
		let held = Held::default();
		let step = WheelStep::End;
		let end = Input::Scroll { x: 8.0, y: 4.0, dx: 7.0, dy: 9.0, held, step };
		let hdr = arena.header();
		assert!(arena.push_input(&end, 2.0));
		assert_eq!(hdr.input_write_idx.load(Ordering::Acquire), 2);
		// SAFETY: reading the two entries just written.
		let ends = unsafe { [0, 1].map(|n| ptr::read(arena.input_ring_ptr().add(n))) };
		for end in ends {
			assert_eq!((end.kind, end.x, end.y), (KIND_WHEEL, 4.0, 2.0));
			assert_eq!((end.dx, end.dy), (0.0, 0.0));
			assert_ne!(end.flags & INPUT_FLAG_STOP, 0);
		}
		assert_eq!(ends[0].timestamp_us, ends[1].timestamp_us);
		assert_ne!(ends[0].modifiers, ends[1].modifiers);
		// With room for one, neither goes in.
		let full = INPUT_RING_CAPACITY as u64 - 1;
		hdr.input_write_idx.store(full, Ordering::Release);
		assert!(!arena.push_input(&end, 2.0));
		assert_eq!(hdr.input_write_idx.load(Ordering::Acquire), full);
		assert_eq!(hdr.dropped_inputs.load(Ordering::Relaxed), 2);
		// Nor past a read index the host put ahead of the written one.
		hdr.input_read_idx.store(full + 1, Ordering::Release);
		assert!(!arena.push_input(&end, 2.0));
		assert_eq!(hdr.input_write_idx.load(Ordering::Acquire), full);
		arena.close();
	}

	#[test]
	fn what_was_set_through_an_arena_outlives_its_closing() {
		let (tx, _rx) = flume::unbounded();
		let arena =
			ShmArena::create(1, FLAG_INPUT, 60, tx, Wake::Noop).expect("shm arena should allocate");
		assert_eq!(arena.staged(), Staged::default());
		arena.set_viewport(640, 480, 1.5);
		arena.set_focus(true);
		arena.set_muted(true);
		arena.set_focus(false);
		arena.close();
		arena.set_muted(false);
		assert_eq!(arena.staged(), Staged {
			viewport: Some((640, 480, 1.5)),
			focused:  Some(false),
			muted:    Some(true),
		});
	}

	#[cfg(unix)]
	#[test]
	fn an_arena_leaves_no_file_behind_of_a_host_that_crashed() {
		let (tx, _rx) = flume::unbounded();
		let arena = ShmArena::create(1, FLAG_FRAMEBUFFER, 60, tx, Wake::Noop)
			.expect("shm arena should allocate");
		let framebuffer = std::path::PathBuf::from(format!("{}.fb.2", arena.fb_prefix));
		let control = std::path::PathBuf::from(&arena.handles.ctl_path);
		std::fs::write(&framebuffer, [0; 4]).expect("the host's framebuffer");
		arena.header().fb_generation.store(2, Ordering::Release);
		assert!(control.exists());
		// Its consumer thread holds it until then.
		arena.close();
		drop(arena);
		assert!(!framebuffer.exists() && !control.exists());
	}

	#[test]
	fn audio_ring_wraps_cleanly() {
		let (tx, _rx) = flume::unbounded();
		let arena = ShmArena::create(2, FLAG_AUDIO, 60, tx, Wake::new(|| {}))
			.expect("shm arena should allocate");
		let hdr = arena.header();
		hdr.audio_sample_rate.store(48_000, Ordering::Relaxed);
		hdr.audio_channels.store(2, Ordering::Relaxed);
		hdr.audio_format
			.store(AUDIO_FORMAT_F32LE, Ordering::Relaxed);

		// Simulate host writing samples across the wrap boundary.
		let start = (AUDIO_RING_BYTES - 16) as u64;
		hdr.audio_read_pos.store(start, Ordering::Relaxed);
		hdr.audio_write_pos.store(start, Ordering::Relaxed);

		let samples = [0.25_f32, -0.5, 0.75, -1.0, 0.125, -0.25, 0.5, 1.0];
		let src = bytemuck::cast_slice::<f32, u8>(&samples);
		let off = (start as usize) & (AUDIO_RING_BYTES - 1);
		let first = src.len().min(AUDIO_RING_BYTES - off);
		// SAFETY: writing simulated host PCM bytes into the audio ring.
		unsafe {
			let base = arena.handles.ctl_data.add(AUDIO_RING_OFFSET);
			ptr::copy_nonoverlapping(src.as_ptr(), base.add(off), first);
			ptr::copy_nonoverlapping(src.as_ptr().add(first), base, src.len() - first);
		}
		hdr.audio_write_pos
			.store(start + src.len() as u64, Ordering::Release);

		let mut out = [0.0_f32; 8];
		assert_eq!(arena.read_audio(&mut out), 8);
		assert_eq!(out, samples);
		assert_eq!(arena.audio_format(), (48_000, 2));

		arena.close();
	}

	/// Full end-to-end Rust `ShmArena` ↔ live C++ `ABHost` binary verification
	/// when `ABHOST_BIN` points to a built `ABHost` executable.
	#[test]
	fn live_abhost_round_trip_frames_dirty_patch_and_input() {
		use std::{
			io::{BufReader, Write},
			process::{Command, Stdio},
		};

		use super::super::wire;

		let Ok(bin) = std::env::var("ABHOST_BIN") else {
			return;
		};
		let mut child = Command::new(&bin)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::null())
			.spawn()
			.expect("ABHost must spawn");
		let mut stdin = child.stdin.take().unwrap();
		let mut stdout = BufReader::new(child.stdout.take().unwrap());

		let send = |stdin: &mut std::process::ChildStdin, msg: &Json| {
			let framed = wire::frame(msg).unwrap();
			stdin.write_all(&framed).unwrap();
			stdin.flush().unwrap();
		};
		let recv = |stdout: &mut BufReader<std::process::ChildStdout>| -> wire::Message {
			let bytes = wire::read(stdout).unwrap().expect("expected message");
			wire::decode(&bytes).unwrap().expect("known message")
		};

		// 1. Handshake confirms `shm` capability.
		send(&mut stdin, &wire::hello());
		let wire::Message::Welcome(welcome) = recv(&mut stdout) else {
			panic!("expected welcome");
		};
		assert!(welcome.has("shm"), "ABHost must advertise shm capability");

		// 2. Open block with simple page and resize to 320x240.
		send(
			&mut stdin,
			&wire::request(
				1,
				wire::op(
					"open",
					None,
					json!({ "url": "about:blank", "width": 320, "height": 240, "scale": 1 }),
				),
			),
		);
		let wire::Message::Answer { id: 1, answer: Ok(opened) } = recv(&mut stdout) else {
			panic!("open failed");
		};
		let block = opened["block"].as_u64().unwrap();

		let html = "data:text/html,<!doctype \
		            html><style>body{margin:0;background:white}.b{position:absolute;left:20px;top:\
		            20px;width:40px;height:40px;background:black}.i{position:absolute;left:10px;top:\
		            100px;width:150px;height:24px}</style><div id=b class=b></div><input id=i \
		            class=i>";
		send(&mut stdin, &wire::request(2, wire::op("goto", Some(block), json!({ "url": html }))));
		assert!(matches!(recv(&mut stdout), wire::Message::Answer { id: 2, answer: Ok(_) }));

		// Wait for loaded event.
		let mut next_seq = 0_u64;
		let mut req_id = 3_u64;
		loop {
			let id = req_id;
			req_id += 1;
			send(
				&mut stdin,
				&wire::request(
					id,
					wire::op("events", Some(block), json!({ "after": next_seq, "wait": true })),
				),
			);
			let wire::Message::Answer { answer: Ok(ev), .. } = recv(&mut stdout) else {
				panic!("events failed");
			};
			next_seq = ev["next"].as_u64().unwrap();
			if ev["events"]
				.as_array()
				.is_some_and(|arr| arr.iter().any(|e| e["type"] == "loaded"))
			{
				break;
			}
		}

		// 3. Create Rust `ShmArena` and present the block to it.
		let (heard, incoming) = flume::unbounded();
		let flags = FLAG_FRAMEBUFFER | FLAG_PIXEL_RGBA8 | FLAG_INPUT | FLAG_AUDIO;
		let arena = ShmArena::create(block, flags, 60, heard, Wake::new(|| {})).unwrap();
		let id = req_id;
		req_id += 1;
		send(
			&mut stdin,
			&wire::request(
				id,
				wire::op("present", Some(block), json!({ "to": { "shm": arena.spec() } })),
			),
		);
		let wire::Message::Answer { answer: Ok(_), .. } = recv(&mut stdout) else {
			panic!("present shm failed");
		};

		// 4. Receive initial full frame via Rust consumer thread.
		let deadline = Instant::now() + Duration::from_secs(5);
		let mut got_full = false;
		while Instant::now() < deadline {
			if let Ok(Incoming::Shm {
				event: ShmEvent::Frame(ShmFrame::Full { width, height, rgba, data, .. }),
				..
			}) = incoming.recv_timeout(Duration::from_millis(50))
			{
				assert_eq!((width, height, rgba), (320, 240, true));
				let box_off = (40 * 320 + 40) * 4;
				assert_eq!(&data[box_off..box_off + 3], &[0, 0, 0]);
				got_full = true;
				break;
			}
		}
		assert!(got_full, "did not receive initial full frame from ABHost via Rust ShmArena");

		// 5. Mutate 40x40 box -> expect dirty-region `ShmFrame::Patch` (NOT full
		//    frame!).
		let id = req_id;
		req_id += 1;
		send(
			&mut stdin,
			&wire::request(
				id,
				wire::op(
					"eval",
					Some(block),
					json!({ "function": "() => { document.getElementById('b').style.background = 'rgb(0,255,0)'; document.getElementById('i').focus(); }", "args": [], "world": "page" }),
				),
			),
		);
		assert!(matches!(recv(&mut stdout), wire::Message::Answer { answer: Ok(_), .. }));

		let mut got_patch = false;
		let patch_deadline = Instant::now() + Duration::from_secs(5);
		while Instant::now() < patch_deadline {
			if let Ok(Incoming::Shm { event: ShmEvent::Frame(ShmFrame::Patch(patch)), .. }) =
				incoming.recv_timeout(Duration::from_millis(50))
			{
				assert_eq!((patch.width, patch.height), (320, 240));
				assert!(!patch.regions.is_empty());
				let area: u32 = patch.regions.iter().map(|(r, _)| r.width * r.height).sum();
				assert!(area < 320 * 240 / 2, "expected partial dirty patch, got area {area}");
				got_patch = true;
				break;
			}
		}
		assert!(got_patch, "did not receive dirty-region WebPatch from ABHost via Rust ShmArena");

		// 6. Send UTF-8 text through Rust ShmArena input+text ring (zero JSON
		//    input!).
		assert!(arena.push_text("rust-shm-ok"));
		let text_deadline = Instant::now() + Duration::from_secs(5);
		let mut matched = false;
		while Instant::now() < text_deadline {
			let id = req_id;
			req_id += 1;
			send(
				&mut stdin,
				&wire::request(
					id,
					wire::op(
						"eval",
						Some(block),
						json!({ "function": "() => document.getElementById('i').value", "args": [], "world": "page" }),
					),
				),
			);
			if let wire::Message::Answer { answer: Ok(val), .. } = recv(&mut stdout)
				&& val["value"] == "rust-shm-ok"
			{
				matched = true;
				break;
			}
			std::thread::sleep(Duration::from_millis(20));
		}
		assert!(matched, "text pushed via Rust ShmArena did not reach DOM");

		arena.close();
		drop(stdin);
		assert!(child.wait().unwrap().success());
	}
}
