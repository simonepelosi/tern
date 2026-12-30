//! Hardware-assisted Windows Media Foundation video backend.
//!
//! Dynamically loads `mfplat.dll` and `mfreadwrite.dll` at run time via
//! `libloading` and drives `IMFSourceReader` through its documented COM vtable
//! layout, requesting `MFVideoFormat_RGB32` video frames (with Media Foundation
//! video processing enabled for GPU/YUV→RGB conversion) and
//! optional `MFAudioFormat_Float` audio samples pushed to
//! [`stencil_platform::audio::AudioSink`].

use std::{
	ffi::c_void,
	ops::Deref,
	os::windows::ffi::OsStrExt,
	path::{Path, PathBuf},
	ptr,
	sync::Arc,
	time::{Duration, Instant},
};

use libloading::Library;
use parking_lot::Mutex;
use stencil_image::Bitmap;
use stencil_platform::audio::{AudioSink, open_sink};
use stencil_thread::{Builder, Qos, Wake};

use super::{
	VideoBackend, VideoFrame, VideoInfo, VideoState, materialize_path, notify_wake,
	premul_rgba_bytes_to_bitmap,
};
use crate::{AvError, MediaSource, Result};

/// `MF_VERSION` for Windows Vista+ (`(2 << 16) | 0x0070`).
const MF_VERSION: u32 = 0x0002_0070;
/// `MFSTARTUP_LITE`.
const MFSTARTUP_LITE: u32 = 1;

/// `MF_SOURCE_READER_ANY_STREAM`.
const ANY_STREAM: u32 = 0xffff_fffe;
/// `MF_SOURCE_READER_ALL_STREAMS`.
const ALL_STREAMS: u32 = 0xffff_fffe;
/// `MF_SOURCE_READER_MEDIASOURCE`.
const MEDIASOURCE: u32 = 0xffff_ffff;

/// `MF_SOURCE_READERF_ENDOFSTREAM`.
const FLAG_END_OF_STREAM: u32 = 0x0000_0002;
/// `MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED`.
const FLAG_CURRENT_MEDIA_TYPE_CHANGED: u32 = 0x0000_0020;

/// COM GUID matching the Windows `GUID` ABI layout.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Guid {
	d1: u32,
	d2: u16,
	d3: u16,
	d4: [u8; 8],
}

impl Guid {
	const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
		Self { d1, d2, d3, d4 }
	}
}

/// `GUID_NULL`.
const GUID_NULL: Guid = Guid::new(0, 0, 0, [0; 8]);
/// `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING`.
const MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING: Guid =
	Guid::new(0xfb39_4f3d, 0xccf1, 0x42ee, [0xbb, 0xb3, 0xf9, 0xb8, 0x45, 0xd5, 0x68, 0x1d]);
/// `MF_MT_MAJOR_TYPE`.
const MF_MT_MAJOR_TYPE: Guid =
	Guid::new(0x48eb_a18e, 0xf8c9, 0x4687, [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f]);
/// `MF_MT_SUBTYPE`.
const MF_MT_SUBTYPE: Guid =
	Guid::new(0xf7e3_4c9a, 0x42e8, 0x4714, [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5]);
/// `MF_MT_FRAME_SIZE`.
const MF_MT_FRAME_SIZE: Guid =
	Guid::new(0x1652_c33d, 0xd6b2, 0x4012, [0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d]);
/// `MF_MT_FRAME_RATE`.
const MF_MT_FRAME_RATE: Guid =
	Guid::new(0xc459_a2e8, 0x3d2c, 0x4e44, [0xb1, 0x32, 0xfe, 0xe5, 0x15, 0x6c, 0x7b, 0xb0]);
/// `MF_MT_DEFAULT_STRIDE`.
const MF_MT_DEFAULT_STRIDE: Guid =
	Guid::new(0x644b_4e48, 0x1e02, 0x4516, [0xb0, 0xeb, 0xc0, 0x1c, 0xa9, 0xd4, 0x9a, 0xc6]);
/// `MF_MT_AUDIO_NUM_CHANNELS`.
const MF_MT_AUDIO_NUM_CHANNELS: Guid =
	Guid::new(0x37e4_8bf5, 0x645e, 0x4c5b, [0x89, 0xde, 0xad, 0xa9, 0xe2, 0x9b, 0x69, 0x6a]);
/// `MF_MT_AUDIO_SAMPLES_PER_SECOND`.
const MF_MT_AUDIO_SAMPLES_PER_SECOND: Guid =
	Guid::new(0x5fae_eae7, 0x0290, 0x4c31, [0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d, 0x9d, 0xba]);
/// `MF_PD_DURATION` (in 100-nanosecond ticks).
const MF_PD_DURATION: Guid =
	Guid::new(0x6c99_0d33, 0xbb8e, 0x477a, [0x85, 0x98, 0x0d, 0x5d, 0x96, 0xfc, 0xd8, 0x8a]);
/// `MFMediaType_Video`.
const MF_MEDIA_TYPE_VIDEO: Guid =
	Guid::new(0x7364_6976, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);
/// `MFMediaType_Audio`.
const MF_MEDIA_TYPE_AUDIO: Guid =
	Guid::new(0x7364_7561, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);
/// `MFVideoFormat_RGB32` (BGRX/BGRA 32-bit).
const MF_VIDEO_FORMAT_RGB32: Guid =
	Guid::new(0x0000_0016, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);
/// `MFAudioFormat_Float` (32-bit IEEE float PCM).
const MF_AUDIO_FORMAT_FLOAT: Guid =
	Guid::new(0x0000_0003, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71]);

/// Minimal `PROPVARIANT` layout for `VT_EMPTY` / `VT_I8` / `VT_UI8`.
#[repr(C)]
#[derive(Clone, Copy)]
struct PropVariant {
	vt:  u16,
	r1:  u16,
	r2:  u16,
	r3:  u16,
	val: i64,
	#[cfg(target_pointer_width = "64")]
	pad: u64,
}

impl PropVariant {
	const fn empty() -> Self {
		Self {
			vt: 0,
			r1: 0,
			r2: 0,
			r3: 0,
			val: 0,
			#[cfg(target_pointer_width = "64")]
			pad: 0,
		}
	}

	const fn i64(val: i64) -> Self {
		Self {
			vt: 20, // VT_I8
			r1: 0,
			r2: 0,
			r3: 0,
			val,
			#[cfg(target_pointer_width = "64")]
			pad: 0,
		}
	}
}

/// RAII wrapper around a raw COM interface pointer that calls
/// `IUnknown::Release` on drop.
struct ComPtr(*mut c_void);

impl ComPtr {
	fn new(ptr: *mut c_void) -> Option<Self> {
		(!ptr.is_null()).then_some(Self(ptr))
	}

	fn as_ptr(&self) -> *mut c_void {
		self.0
	}

	/// Reads slot `index` from the object's vtable.
	///
	/// # Safety
	/// `self.0` must point to a valid COM object whose vtable has at least
	/// `index + 1` entries.
	unsafe fn vtable_entry(&self, index: usize) -> *const c_void {
		// SAFETY: every COM object begins with a pointer to its vtable pointer
		// array.
		let vtbl = unsafe { *(self.0.cast::<*const *const c_void>()) };
		// SAFETY: caller guarantees `index` is within the interface's vtable.
		unsafe { *vtbl.add(index) }
	}
}

impl Drop for ComPtr {
	fn drop(&mut self) {
		if !self.0.is_null() {
			// SAFETY: slot 2 of every COM vtable is `IUnknown::Release`.
			let release: unsafe extern "system" fn(*mut c_void) -> u32 =
				unsafe { std::mem::transmute(self.vtable_entry(2)) };
			// SAFETY: `self.0` is an owned COM reference being released once on
			// drop.
			unsafe {
				release(self.0);
			}
		}
	}
}

/// Helper calls on `IMFAttributes` / `IMFMediaType` / `IMFSample` (all inherit
/// `IMFAttributes`).
impl ComPtr {
	fn attr_set_u32(&self, key: &Guid, value: u32) -> i32 {
		// SAFETY: slot 21 of `IMFAttributes` is `SetUINT32`.
		let f: unsafe extern "system" fn(*mut c_void, *const Guid, u32) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(21)) };
		// SAFETY: `self.0` is a valid `IMFAttributes` pointer and `key` is a
		// valid `Guid`.
		unsafe { f(self.0, key, value) }
	}

	fn attr_set_guid(&self, key: &Guid, value: &Guid) -> i32 {
		// SAFETY: slot 24 of `IMFAttributes` is `SetGUID`.
		let f: unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(24)) };
		// SAFETY: `self.0` is a valid `IMFAttributes` pointer and both GUIDs are
		// valid.
		unsafe { f(self.0, key, value) }
	}

	fn attr_get_u32(&self, key: &Guid) -> Option<u32> {
		// SAFETY: slot 7 of `IMFAttributes` is `GetUINT32`.
		let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut u32) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(7)) };
		let mut out = 0u32;
		// SAFETY: `self.0` is a valid `IMFAttributes` pointer and `out` is
		// writable.
		let hr = unsafe { f(self.0, key, &raw mut out) };
		(hr >= 0).then_some(out)
	}

	fn attr_get_u64(&self, key: &Guid) -> Option<u64> {
		// SAFETY: slot 8 of `IMFAttributes` is `GetUINT64`.
		let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut u64) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(8)) };
		let mut out = 0u64;
		// SAFETY: `self.0` is a valid `IMFAttributes` pointer and `out` is
		// writable.
		let hr = unsafe { f(self.0, key, &raw mut out) };
		(hr >= 0).then_some(out)
	}

	fn attr_get_guid(&self, key: &Guid) -> Option<Guid> {
		// SAFETY: slot 10 of `IMFAttributes` is `GetGUID`.
		let f: unsafe extern "system" fn(*mut c_void, *const Guid, *mut Guid) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(10)) };
		let mut out = GUID_NULL;
		// SAFETY: `self.0` is a valid `IMFAttributes` pointer and `out` is
		// writable.
		let hr = unsafe { f(self.0, key, &raw mut out) };
		(hr >= 0).then_some(out)
	}

	fn reader_set_stream_selection(&self, stream_index: u32, selected: bool) -> i32 {
		// SAFETY: slot 4 of `IMFSourceReader` is `SetStreamSelection`.
		let f: unsafe extern "system" fn(*mut c_void, u32, i32) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(4)) };
		// SAFETY: `self.0` is a valid `IMFSourceReader`.
		unsafe { f(self.0, stream_index, i32::from(selected)) }
	}

	fn reader_get_native_media_type(&self, stream_index: u32, type_index: u32) -> Option<ComPtr> {
		// SAFETY: slot 5 of `IMFSourceReader` is `GetNativeMediaType`.
		let f: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(5)) };
		let mut out: *mut c_void = ptr::null_mut();
		// SAFETY: `self.0` is a valid `IMFSourceReader` and `out` is writable.
		let hr = unsafe { f(self.0, stream_index, type_index, &raw mut out) };
		(hr >= 0).then(|| ComPtr::new(out)).flatten()
	}

	fn reader_get_current_media_type(&self, stream_index: u32) -> Option<ComPtr> {
		// SAFETY: slot 6 of `IMFSourceReader` is `GetCurrentMediaType`.
		let f: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(6)) };
		let mut out: *mut c_void = ptr::null_mut();
		// SAFETY: `self.0` is a valid `IMFSourceReader` and `out` is writable.
		let hr = unsafe { f(self.0, stream_index, &raw mut out) };
		(hr >= 0).then(|| ComPtr::new(out)).flatten()
	}

	fn reader_set_current_media_type(&self, stream_index: u32, media_type: &ComPtr) -> i32 {
		// SAFETY: slot 7 of `IMFSourceReader` is `SetCurrentMediaType`.
		let f: unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut c_void) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(7)) };
		// SAFETY: `self.0` is a valid `IMFSourceReader` and `media_type` is a
		// valid `IMFMediaType`.
		unsafe { f(self.0, stream_index, ptr::null_mut(), media_type.as_ptr()) }
	}

	fn reader_set_current_position(&self, hns: i64) -> i32 {
		// SAFETY: slot 8 of `IMFSourceReader` is `SetCurrentPosition`.
		let f: unsafe extern "system" fn(*mut c_void, *const Guid, *const PropVariant) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(8)) };
		let pos = PropVariant::i64(hns.max(0));
		// SAFETY: `self.0` is a valid `IMFSourceReader` and `GUID_NULL` / `pos`
		// are valid.
		unsafe { f(self.0, &GUID_NULL, &pos) }
	}

	fn reader_read_sample(
		&self,
		stream_index: u32,
	) -> std::result::Result<(u32, u32, i64, Option<ComPtr>), i32> {
		// SAFETY: slot 9 of `IMFSourceReader` is `ReadSample`.
		let f: unsafe extern "system" fn(
			*mut c_void,
			u32,
			u32,
			*mut u32,
			*mut u32,
			*mut i64,
			*mut *mut c_void,
		) -> i32 = unsafe { std::mem::transmute(self.vtable_entry(9)) };
		let mut actual_stream = 0u32;
		let mut flags = 0u32;
		let mut timestamp = 0i64;
		let mut sample: *mut c_void = ptr::null_mut();
		// SAFETY: `self.0` is a valid `IMFSourceReader` and all out-pointers are
		// writable.
		let hr = unsafe {
			f(
				self.0,
				stream_index,
				0,
				&raw mut actual_stream,
				&raw mut flags,
				&raw mut timestamp,
				&raw mut sample,
			)
		};
		if hr < 0 {
			Err(hr)
		} else {
			Ok((actual_stream, flags, timestamp, ComPtr::new(sample)))
		}
	}

	fn reader_get_presentation_duration_secs(&self) -> Option<f64> {
		// SAFETY: slot 12 of `IMFSourceReader` is `GetPresentationAttribute`.
		let f: unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut PropVariant) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(12)) };
		let mut pv = PropVariant::empty();
		// SAFETY: `self.0` is a valid `IMFSourceReader` and `pv` is writable.
		let hr = unsafe { f(self.0, MEDIASOURCE, &MF_PD_DURATION, &raw mut pv) };
		if hr >= 0 && (pv.vt == 20 || pv.vt == 21) && pv.val > 0 {
			Some(pv.val as f64 / 10_000_000.0)
		} else {
			None
		}
	}

	fn sample_convert_to_contiguous_buffer(&self) -> Option<ComPtr> {
		// SAFETY: slot 41 of `IMFSample` is `ConvertToContiguousBuffer`.
		let f: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(41)) };
		let mut buf: *mut c_void = ptr::null_mut();
		// SAFETY: `self.0` is a valid `IMFSample` and `buf` is writable.
		let hr = unsafe { f(self.0, &raw mut buf) };
		(hr >= 0).then(|| ComPtr::new(buf)).flatten()
	}

	fn buffer_with_bytes<R>(&self, f_cb: impl FnOnce(&[u8]) -> R) -> Option<R> {
		// SAFETY: slot 3 of `IMFMediaBuffer` is `Lock`, slot 4 is `Unlock`.
		let lock: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(3)) };
		// SAFETY: slot 4 of `IMFMediaBuffer` is `Unlock`.
		let unlock: unsafe extern "system" fn(*mut c_void) -> i32 =
			unsafe { std::mem::transmute(self.vtable_entry(4)) };
		let mut ptr_data: *mut u8 = ptr::null_mut();
		let mut max_len = 0u32;
		let mut cur_len = 0u32;
		// SAFETY: `self.0` is a valid `IMFMediaBuffer` and out-pointers are
		// writable.
		let hr = unsafe { lock(self.0, &raw mut ptr_data, &raw mut max_len, &raw mut cur_len) };
		if hr < 0 || ptr_data.is_null() {
			return None;
		}
		// SAFETY: buffer is locked and contains `cur_len` readable bytes.
		let slice = unsafe { std::slice::from_raw_parts(ptr_data, cur_len as usize) };
		let out = f_cb(slice);
		// SAFETY: matching unlock for the successful lock above.
		unsafe {
			unlock(self.0);
		}
		Some(out)
	}
}

/// Loaded Media Foundation DLLs and resolved entry points.
struct MfLibs {
	_mfplat:      Library,
	_mfreadwrite: Library,
	startup:      unsafe extern "system" fn(u32, u32) -> i32,
	shutdown:     unsafe extern "system" fn() -> i32,
	create_attrs: unsafe extern "system" fn(*mut *mut c_void, u32) -> i32,
	create_type:  unsafe extern "system" fn(*mut *mut c_void) -> i32,
	create_rdr:   unsafe extern "system" fn(*const u16, *mut c_void, *mut *mut c_void) -> i32,
}

impl MfLibs {
	fn load() -> Result<Self> {
		// SAFETY: loading standard Windows system Media Foundation DLLs.
		let mfplat = unsafe { Library::new("mfplat.dll") }
			.map_err(|err| AvError::Backend(format!("mfplat.dll unavailable: {err}")))?;
		// SAFETY: loading standard Windows system Media Foundation DLL.
		let mfreadwrite = unsafe { Library::new("mfreadwrite.dll") }
			.map_err(|err| AvError::Backend(format!("mfreadwrite.dll unavailable: {err}")))?;

		// SAFETY: symbol names and signatures match Windows SDK `mfapi.h` /
		// `mfreadwrite.h`.
		let (startup, shutdown, create_attrs, create_type, create_rdr) = unsafe {
			let startup: unsafe extern "system" fn(u32, u32) -> i32 = *mfplat
				.get(b"MFStartup\0")
				.map_err(|e| AvError::Backend(format!("MFStartup missing: {e}")))?;
			let shutdown: unsafe extern "system" fn() -> i32 = *mfplat
				.get(b"MFShutdown\0")
				.map_err(|e| AvError::Backend(format!("MFShutdown missing: {e}")))?;
			let create_attrs: unsafe extern "system" fn(*mut *mut c_void, u32) -> i32 = *mfplat
				.get(b"MFCreateAttributes\0")
				.map_err(|e| AvError::Backend(format!("MFCreateAttributes missing: {e}")))?;
			let create_type: unsafe extern "system" fn(*mut *mut c_void) -> i32 = *mfplat
				.get(b"MFCreateMediaType\0")
				.map_err(|e| AvError::Backend(format!("MFCreateMediaType missing: {e}")))?;
			let create_rdr: unsafe extern "system" fn(
				*const u16,
				*mut c_void,
				*mut *mut c_void,
			) -> i32 = *mfreadwrite
				.get(b"MFCreateSourceReaderFromURL\0")
				.map_err(|e| AvError::Backend(format!("MFCreateSourceReaderFromURL missing: {e}")))?;
			(startup, shutdown, create_attrs, create_type, create_rdr)
		};

		Ok(Self {
			_mfplat: mfplat,
			_mfreadwrite: mfreadwrite,
			startup,
			shutdown,
			create_attrs,
			create_type,
			create_rdr,
		})
	}
}

/// Media Foundation started on its [`MfLibs`]: shuts it down when dropped,
/// then unloads the DLLs, so whatever is declared before it in
/// [`MfContext`] is released first.
struct MfSession(MfLibs);

impl MfSession {
	/// Runs `MFStartup` on `libs`.
	///
	/// # Errors
	///
	/// [`AvError::Backend`] when `MFStartup` fails.
	fn start(libs: MfLibs) -> Result<Self> {
		// SAFETY: initializing Media Foundation for this worker.
		let hr = unsafe { (libs.startup)(MF_VERSION, MFSTARTUP_LITE) };
		if hr < 0 {
			return Err(AvError::Backend(format!("MFStartup failed (HRESULT {hr:#x})")));
		}
		Ok(Self(libs))
	}
}

impl Deref for MfSession {
	type Target = MfLibs;

	fn deref(&self) -> &MfLibs {
		&self.0
	}
}

impl Drop for MfSession {
	fn drop(&mut self) {
		// SAFETY: balanced with the successful `MFStartup` in `start`.
		unsafe {
			(self.0.shutdown)();
		}
	}
}

/// Returns whether Media Foundation should be attempted for `source`.
pub fn should_try(source: &MediaSource) -> bool {
	if let Some(ext) = source.extension()
		&& ext == "avi"
	{
		return false;
	}
	if let MediaSource::Bytes { data, .. } = source
		&& data.len() >= 12
		&& &data[0..4] == b"RIFF"
		&& &data[8..12] == b"AVI "
	{
		return false;
	}
	true
}

/// Decoded RGBA frame stored in shared state.
struct RgbaFrameData {
	width:    u32,
	height:   u32,
	pixels:   Arc<[u8]>,
	pts_secs: f64,
}

/// Shared state between the public handle and Media Foundation worker thread.
struct SharedState {
	playing:       bool,
	position_secs: f64,
	duration_secs: Option<f64>,
	volume:        f32,
	muted:         bool,
	rate:          f32,
	looping:       bool,
	ended:         bool,
	ready:         bool,
	info:          VideoInfo,
	frame_seq:     u64,
	latest_frame:  Option<RgbaFrameData>,
}

/// Commands sent to the Windows Media Foundation worker thread.
enum Cmd {
	Play,
	Pause,
	Seek(f64),
	StepFrame(i32),
	SetVolume(f32),
	SetMuted(bool),
	SetRate(f32),
	SetLooping(bool),
}

/// Windows Media Foundation video backend.
pub struct WindowsVideoBackend {
	shared: Arc<Mutex<SharedState>>,
	/// Closing it stops the worker, which must never be joined: releasing
	/// Media Foundation can block for as long as a codec or driver does.
	cmd_tx: flume::Sender<Cmd>,
}

impl WindowsVideoBackend {
	/// Opens `source` with Media Foundation, configures RGB32 output, and
	/// decodes frame 0.
	pub fn open(source: &MediaSource, headless: bool, wake: Option<Wake>) -> Result<Self> {
		let (path, temp_file) = materialize_path(source)?;
		let (init_tx, init_rx) = flume::bounded::<Result<Arc<Mutex<SharedState>>>>(1);
		let (cmd_tx, cmd_rx) = flume::unbounded::<Cmd>();

		Builder::new("av-win-video", Qos::User)
			.spawn(move || {
				run_worker(path, headless, wake, init_tx, cmd_rx);
				// Windows cannot delete the file while the reader has it open.
				drop(temp_file);
			})
			.map_err(|err| {
				AvError::Backend(format!("failed to spawn Media Foundation thread: {err}"))
			})?;

		let shared = init_rx.recv().map_err(|_| {
			AvError::Backend("Media Foundation worker terminated during open".to_string())
		})??;
		Ok(Self { shared, cmd_tx })
	}
}

impl VideoBackend for WindowsVideoBackend {
	fn play(&self) {
		let _ = self.cmd_tx.send(Cmd::Play);
	}

	fn pause(&self) {
		let _ = self.cmd_tx.send(Cmd::Pause);
	}

	fn seek(&self, secs: f64) {
		let _ = self.cmd_tx.send(Cmd::Seek(secs));
	}

	fn step_frame(&self, delta: i32) {
		let _ = self.cmd_tx.send(Cmd::StepFrame(delta));
	}

	fn set_volume(&self, volume: f32) {
		let _ = self.cmd_tx.send(Cmd::SetVolume(volume));
	}

	fn set_muted(&self, muted: bool) {
		let _ = self.cmd_tx.send(Cmd::SetMuted(muted));
	}

	fn set_rate(&self, rate: f32) {
		let _ = self.cmd_tx.send(Cmd::SetRate(rate));
	}

	fn set_looping(&self, looping: bool) {
		let _ = self.cmd_tx.send(Cmd::SetLooping(looping));
	}

	fn state(&self) -> VideoState {
		let s = self.shared.lock();
		VideoState {
			playing:       s.playing,
			position_secs: s.position_secs,
			duration_secs: s.duration_secs,
			volume:        s.volume,
			muted:         s.muted,
			rate:          s.rate,
			looping:       s.looping,
			ended:         s.ended,
			ready:         s.ready,
			info:          s.info.clone(),
		}
	}

	fn latest_frame(&self) -> Option<(u64, VideoFrame)> {
		let s = self.shared.lock();
		let frame = s.latest_frame.as_ref()?;
		Some((s.frame_seq, VideoFrame::Rgba {
			width:    frame.width,
			height:   frame.height,
			pixels:   Arc::clone(&frame.pixels),
			pts_secs: frame.pts_secs,
		}))
	}

	fn copy_frame_rgba(&self) -> Option<Bitmap> {
		let (w, h, pixels) = {
			let s = self.shared.lock();
			let f = s.latest_frame.as_ref()?;
			(f.width, f.height, Arc::clone(&f.pixels))
		};
		premul_rgba_bytes_to_bitmap(w, h, &pixels)
	}
}

/// Active Media Foundation reader context owned by the worker thread.
struct MfContext {
	reader:         ComPtr,
	/// Concrete zero-based stream index of the selected video stream (matched
	/// against `actual_stream` returned by `ReadSample(ANY_STREAM)`).
	video_stream:   u32,
	/// Concrete zero-based stream index of the selected audio stream, if any.
	audio_stream:   Option<u32>,
	width:          u32,
	height:         u32,
	default_stride: i32,
	info:           VideoInfo,
	audio_sink:     Option<Box<dyn AudioSink>>,
	/// Last: Media Foundation shuts down once the reader and the audio sink
	/// are released.
	_mf:            MfSession,
}

/// Finds the concrete zero-based stream indices of the first video and first
/// audio streams in `reader`. `IMFSourceReader::ReadSample(ANY_STREAM)` always
/// reports a concrete numeric stream index in `actual_stream`, never the
/// `MF_SOURCE_READER_FIRST_*_STREAM` pseudo-constants (`0xffff_fffc`/`d`).
fn find_stream_indices(reader: &ComPtr) -> (Option<u32>, Option<u32>) {
	let mut video = None;
	let mut audio = None;
	for index in 0..64u32 {
		let Some(native) = reader.reader_get_native_media_type(index, 0) else {
			break;
		};
		match native.attr_get_guid(&MF_MT_MAJOR_TYPE) {
			Some(major) if major == MF_MEDIA_TYPE_VIDEO && video.is_none() => video = Some(index),
			Some(major) if major == MF_MEDIA_TYPE_AUDIO && audio.is_none() => audio = Some(index),
			_ => {},
		}
		if video.is_some() && audio.is_some() {
			break;
		}
	}
	(video, audio)
}

/// Initializes Media Foundation, opens `path` in `IMFSourceReader`, configures
/// RGB32 video and optional float PCM audio, and decodes the initial video
/// frame.
fn setup_mf(path: &Path, headless: bool) -> Result<(MfContext, Option<RgbaFrameData>)> {
	// Moved into the context, or dropped (shutting down) when a step fails.
	let libs = MfSession::start(MfLibs::load()?)?;
	let mut attrs_ptr: *mut c_void = ptr::null_mut();
	// SAFETY: creating an `IMFAttributes` container for source reader
	// configuration.
	let hr = unsafe { (libs.create_attrs)(&raw mut attrs_ptr, 1) };
	let attrs = if hr >= 0 {
		ComPtr::new(attrs_ptr)
	} else {
		None
	};
	if let Some(a) = &attrs {
		a.attr_set_u32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
	}

	let wide: Vec<u16> = path
		.as_os_str()
		.encode_wide()
		.chain(std::iter::once(0))
		.collect();
	let mut reader_ptr: *mut c_void = ptr::null_mut();
	// SAFETY: `wide` is null-terminated UTF-16, `attrs` is valid or null,
	// `reader_ptr` is writable.
	let hr = unsafe {
		(libs.create_rdr)(
			wide.as_ptr(),
			attrs.as_ref().map_or(ptr::null_mut(), ComPtr::as_ptr),
			&raw mut reader_ptr,
		)
	};
	let reader = if hr >= 0 {
		ComPtr::new(reader_ptr)
	} else {
		None
	}
	.ok_or_else(|| {
		AvError::Backend(format!("MFCreateSourceReaderFromURL failed (HRESULT {hr:#x})"))
	})?;

	// Deselect every stream first so extra subtitle/metadata/secondary tracks
	// are never emitted by `ReadSample(ANY_STREAM)`, then resolve concrete
	// zero-based indices for the first video and first audio streams.
	reader.reader_set_stream_selection(ALL_STREAMS, false);
	let (found_video, found_audio) = find_stream_indices(&reader);
	let video_stream = found_video.ok_or(AvError::NoVideoTrack)?;

	// Inspect native video type to read codec name.
	let native_video = reader
		.reader_get_native_media_type(video_stream, 0)
		.ok_or(AvError::NoVideoTrack)?;
	let video_codec = native_video
		.attr_get_guid(&MF_MT_SUBTYPE)
		.map(mf_guid_codec_name)
		.unwrap_or_else(|| "Video".to_string());

	// Request RGB32 output on the video stream.
	let mut rgb_type_ptr: *mut c_void = ptr::null_mut();
	// SAFETY: creating an `IMFMediaType` for RGB32 negotiation.
	let hr = unsafe { (libs.create_type)(&raw mut rgb_type_ptr) };
	let rgb_type = if hr >= 0 {
		ComPtr::new(rgb_type_ptr)
	} else {
		None
	}
	.ok_or_else(|| AvError::Backend(format!("MFCreateMediaType failed (HRESULT {hr:#x})")))?;
	rgb_type.attr_set_guid(&MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO);
	rgb_type.attr_set_guid(&MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_RGB32);
	let hr = reader.reader_set_current_media_type(video_stream, &rgb_type);
	if hr < 0 {
		return Err(AvError::Backend(format!(
			"Media Foundation RGB32 negotiation failed (HRESULT {hr:#x})"
		)));
	}
	reader.reader_set_stream_selection(video_stream, true);

	let current_video = reader
		.reader_get_current_media_type(video_stream)
		.ok_or_else(|| AvError::Backend("failed to query current video media type".to_string()))?;
	let (width, height) =
		unpack_u64_pair(current_video.attr_get_u64(&MF_MT_FRAME_SIZE).unwrap_or(0));
	if width == 0 || height == 0 {
		return Err(AvError::Backend("Media Foundation reported zero video dimensions".to_string()));
	}
	let (fps_num, fps_den) =
		unpack_u64_pair(current_video.attr_get_u64(&MF_MT_FRAME_RATE).unwrap_or(0));
	let fps = if fps_num > 0 && fps_den > 0 {
		(fps_num as f32 / fps_den as f32).clamp(1.0, 240.0)
	} else {
		30.0
	};
	let default_stride = current_video
		.attr_get_u32(&MF_MT_DEFAULT_STRIDE)
		.map_or((width * 4) as i32, |v| v as i32);

	// Configure optional audio stream to 32-bit float PCM.
	let mut has_audio = false;
	let mut audio_codec = None;
	let mut audio_stream = None;
	let mut audio_sink = None;
	if let Some(audio_idx) = found_audio
		&& let Some(native_audio) = reader.reader_get_native_media_type(audio_idx, 0)
	{
		audio_codec = native_audio
			.attr_get_guid(&MF_MT_SUBTYPE)
			.map(mf_guid_codec_name);
		let mut pcm_type_ptr: *mut c_void = ptr::null_mut();
		// SAFETY: creating `IMFMediaType` for float PCM audio negotiation.
		if unsafe { (libs.create_type)(&raw mut pcm_type_ptr) } >= 0
			&& let Some(pcm_type) = ComPtr::new(pcm_type_ptr)
		{
			pcm_type.attr_set_guid(&MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_AUDIO);
			pcm_type.attr_set_guid(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_FLOAT);
			if reader.reader_set_current_media_type(audio_idx, &pcm_type) >= 0 {
				reader.reader_set_stream_selection(audio_idx, true);
				if let Some(cur_audio) = reader.reader_get_current_media_type(audio_idx) {
					let sample_rate = cur_audio
						.attr_get_u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
						.unwrap_or(48_000);
					let channels = cur_audio
						.attr_get_u32(&MF_MT_AUDIO_NUM_CHANNELS)
						.unwrap_or(2)
						.clamp(1, 8) as u16;
					let sink = open_sink(sample_rate, channels, headless);
					has_audio = true;
					audio_sink = Some(sink);
					audio_stream = Some(audio_idx);
				}
			}
		}
	}

	let duration_secs = reader.reader_get_presentation_duration_secs();
	let info = VideoInfo {
		width,
		height,
		fps,
		duration_secs,
		codec: video_codec,
		audio_codec,
		has_audio,
		backend: "Media Foundation",
	};

	let mut ctx = MfContext {
		_mf: libs,
		reader,
		video_stream,
		audio_stream,
		width,
		height,
		default_stride,
		info,
		audio_sink,
	};

	// Decode frame 0 immediately so the viewer shows a crisp first frame
	// while paused.
	let first_frame = ctx.read_next_video_frame()?;
	Ok((ctx, first_frame))
}

impl MfContext {
	fn refresh_video_format(&mut self) {
		if let Some(cur) = self.reader.reader_get_current_media_type(self.video_stream) {
			let (w, h) = unpack_u64_pair(cur.attr_get_u64(&MF_MT_FRAME_SIZE).unwrap_or(0));
			if w > 0 && h > 0 {
				self.width = w;
				self.height = h;
				self.info.width = w;
				self.info.height = h;
			}
			if let Some(stride) = cur.attr_get_u32(&MF_MT_DEFAULT_STRIDE) {
				self.default_stride = stride as i32;
			}
		}
	}

	/// Reads samples until the next video frame is produced (or EOS).
	fn read_next_video_frame(&mut self) -> Result<Option<RgbaFrameData>> {
		loop {
			let (_, flags, ts_hns, sample) = self
				.reader
				.reader_read_sample(self.video_stream)
				.map_err(|hr| AvError::Decode(format!("ReadSample failed (HRESULT {hr:#x})")))?;
			if flags & FLAG_CURRENT_MEDIA_TYPE_CHANGED != 0 {
				self.refresh_video_format();
			}
			if flags & FLAG_END_OF_STREAM != 0 {
				return Ok(None);
			}
			if let Some(sample) = sample
				&& let Some(frame) = self.decode_video_sample(&sample, ts_hns)
			{
				return Ok(Some(frame));
			}
		}
	}

	fn decode_video_sample(&self, sample: &ComPtr, ts_hns: i64) -> Option<RgbaFrameData> {
		let buf = sample.sample_convert_to_contiguous_buffer()?;
		let width = self.width as usize;
		let height = self.height as usize;
		let row_bytes = width.checked_mul(4)?;
		let stride_abs = self.default_stride.unsigned_abs() as usize;
		let stride = if stride_abs >= row_bytes {
			stride_abs
		} else {
			row_bytes
		};
		let bottom_up = self.default_stride < 0;

		let min_bytes = height
			.checked_sub(1)
			.and_then(|rows| rows.checked_mul(stride))
			.and_then(|off| off.checked_add(row_bytes))?;
		let pixels = buf.buffer_with_bytes(|src| {
			// Guard against truncated or non-video buffers so a bad sample
			// never publishes a partially zeroed (black-flashing) frame.
			if src.len() < min_bytes {
				return None;
			}
			let mut out = vec![0u8; row_bytes * height];
			for y in 0..height {
				let src_y = if bottom_up { height - 1 - y } else { y };
				let start = src_y * stride;
				let src_row = &src[start..start + row_bytes];
				let dst_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
				for (s, d) in src_row
					.as_chunks::<4>()
					.0
					.iter()
					.zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
				{
					// MFVideoFormat_RGB32 is BGRX (alpha byte is undefined -> force
					// opaque 255).
					d[0] = s[2];
					d[1] = s[1];
					d[2] = s[0];
					d[3] = 255;
				}
			}
			Some(Arc::<[u8]>::from(out))
		})??;

		let pts_secs = (ts_hns.max(0) as f64) / 10_000_000.0;
		Some(RgbaFrameData { width: self.width, height: self.height, pixels, pts_secs })
	}

	fn push_audio_sample(&mut self, sample: &ComPtr, gain: f32) {
		let Some(sink) = self.audio_sink.as_mut() else {
			return;
		};
		let Some(buf) = sample.sample_convert_to_contiguous_buffer() else {
			return;
		};
		let _ = buf.buffer_with_bytes(|bytes| {
			let samples: Vec<f32> = bytes
				.as_chunks::<4>()
				.0
				.iter()
				.map(|&c| f32::from_le_bytes(c) * gain)
				.collect();
			if !samples.is_empty() {
				let _ = sink.write_f32(&samples);
			}
		});
	}
}

/// Worker loop driving Media Foundation sample reads, pacing, seeking, and
/// audio output, until the backend closes `cmd_rx`.
fn run_worker(
	path: PathBuf,
	headless: bool,
	wake: Option<Wake>,
	init_tx: flume::Sender<Result<Arc<Mutex<SharedState>>>>,
	cmd_rx: flume::Receiver<Cmd>,
) {
	let (mut ctx, first_frame) = match setup_mf(&path, headless) {
		Ok(pair) => pair,
		Err(err) => {
			let _ = init_tx.send(Err(err));
			return;
		},
	};

	let first_pts = first_frame.as_ref().map_or(0.0, |f| f.pts_secs);
	let shared = Arc::new(Mutex::new(SharedState {
		playing:       false,
		position_secs: first_pts,
		duration_secs: ctx.info.duration_secs,
		volume:        1.0,
		muted:         headless,
		rate:          1.0,
		looping:       false,
		ended:         false,
		ready:         true,
		info:          ctx.info.clone(),
		frame_seq:     u64::from(first_frame.is_some()),
		latest_frame:  first_frame,
	}));

	if init_tx.send(Ok(Arc::clone(&shared))).is_err() {
		return;
	}
	notify_wake(wake.as_ref());

	let mut playing = false;
	let mut volume = 1.0f32;
	let mut muted = headless;
	let mut rate = 1.0f32;
	let mut looping = false;
	let mut wall_origin = Instant::now();
	let mut pts_origin = first_pts;
	let mut last_pts = first_pts;

	while !cmd_rx.is_disconnected() {
		let cmd = if playing {
			cmd_rx.try_recv().ok()
		} else {
			let Ok(cmd) = cmd_rx.recv() else { break };
			Some(cmd)
		};

		if let Some(cmd) = cmd {
			match cmd {
				Cmd::Play => {
					let was_ended = shared.lock().ended;
					if was_ended {
						let _ = ctx.reader.reader_set_current_position(0);
						last_pts = 0.0;
					}
					playing = true;
					wall_origin = Instant::now();
					pts_origin = last_pts;
					{
						let mut s = shared.lock();
						s.playing = true;
						s.ended = false;
					}
					notify_wake(wake.as_ref());
				},
				Cmd::Pause => {
					playing = false;
					if let Some(sink) = ctx.audio_sink.as_mut() {
						sink.flush();
					}
					shared.lock().playing = false;
					notify_wake(wake.as_ref());
				},
				Cmd::Seek(secs) => {
					let target = ctx
						.info
						.duration_secs
						.map_or_else(|| secs.max(0.0), |dur| secs.clamp(0.0, dur));
					let hns = (target * 10_000_000.0).round() as i64;
					if let Some(sink) = ctx.audio_sink.as_mut() {
						sink.flush();
					}
					let _ = ctx.reader.reader_set_current_position(hns);
					if let Ok(Some(frame)) = ctx.read_next_video_frame() {
						last_pts = frame.pts_secs;
						publish_frame(&shared, frame, wake.as_ref());
					} else {
						last_pts = target;
						shared.lock().position_secs = target;
						notify_wake(wake.as_ref());
					}
					shared.lock().ended = false;
					wall_origin = Instant::now();
					pts_origin = last_pts;
				},
				Cmd::StepFrame(delta) => {
					playing = false;
					shared.lock().playing = false;
					if delta > 0 {
						for _ in 0..delta {
							match ctx.read_next_video_frame() {
								Ok(Some(frame)) => {
									last_pts = frame.pts_secs;
									publish_frame(&shared, frame, wake.as_ref());
								},
								_ => break,
							}
						}
					} else {
						let step = f64::from(delta) / f64::from(ctx.info.fps.max(1.0));
						let target = (last_pts + step).max(0.0);
						let hns = (target * 10_000_000.0).round() as i64;
						let _ = ctx.reader.reader_set_current_position(hns);
						if let Ok(Some(frame)) = ctx.read_next_video_frame() {
							last_pts = frame.pts_secs;
							publish_frame(&shared, frame, wake.as_ref());
						}
					}
				},
				Cmd::SetVolume(v) => {
					volume = v;
					shared.lock().volume = v;
					notify_wake(wake.as_ref());
				},
				Cmd::SetMuted(m) => {
					muted = headless || m;
					shared.lock().muted = muted;
					notify_wake(wake.as_ref());
				},
				Cmd::SetRate(r) => {
					pts_origin = last_pts;
					wall_origin = Instant::now();
					rate = r;
					shared.lock().rate = r;
					notify_wake(wake.as_ref());
				},
				Cmd::SetLooping(enabled) => {
					looping = enabled;
					shared.lock().looping = enabled;
				},
			}
			continue;
		}

		if !playing {
			continue;
		}

		let stream_query = if ctx.audio_stream.is_some() {
			ANY_STREAM
		} else {
			ctx.video_stream
		};
		match ctx.reader.reader_read_sample(stream_query) {
			Ok((actual_stream, flags, ts_hns, sample)) => {
				if flags & FLAG_CURRENT_MEDIA_TYPE_CHANGED != 0 && actual_stream == ctx.video_stream {
					ctx.refresh_video_format();
				}
				if flags & FLAG_END_OF_STREAM != 0 {
					// Only the video stream ending ends playback: an audio
					// track that finishes slightly earlier must not cut off
					// the remaining video frames.
					if actual_stream != ctx.video_stream {
						continue;
					}
					if looping {
						let _ = ctx.reader.reader_set_current_position(0);
						last_pts = 0.0;
						pts_origin = 0.0;
						wall_origin = Instant::now();
					} else {
						playing = false;
						let mut s = shared.lock();
						s.playing = false;
						s.ended = true;
						if let Some(dur) = s.duration_secs {
							s.position_secs = dur;
						}
						drop(s);
						notify_wake(wake.as_ref());
					}
					continue;
				}
				let Some(sample) = sample else {
					continue;
				};
				if actual_stream == ctx.video_stream {
					if let Some(frame) = ctx.decode_video_sample(&sample, ts_hns) {
						let target_wall = ((frame.pts_secs - pts_origin) / f64::from(rate)).max(0.0);
						let elapsed = wall_origin.elapsed().as_secs_f64();
						if target_wall > elapsed {
							let wait = Duration::from_secs_f64((target_wall - elapsed).min(0.25));
							if let Ok(Cmd::Pause) = cmd_rx.recv_timeout(wait) {
								playing = false;
								shared.lock().playing = false;
								notify_wake(wake.as_ref());
								continue;
							}
						}
						last_pts = frame.pts_secs;
						publish_frame(&shared, frame, wake.as_ref());
					}
				} else if Some(actual_stream) == ctx.audio_stream && !muted {
					ctx.push_audio_sample(&sample, volume);
				}
			},
			Err(_) => {
				playing = false;
				shared.lock().playing = false;
				notify_wake(wake.as_ref());
			},
		}
	}
}

fn publish_frame(shared: &Arc<Mutex<SharedState>>, frame: RgbaFrameData, wake: Option<&Wake>) {
	let mut s = shared.lock();
	s.position_secs = frame.pts_secs;
	s.info.width = frame.width;
	s.info.height = frame.height;
	s.frame_seq = s.frame_seq.saturating_add(1);
	s.latest_frame = Some(frame);
	drop(s);
	notify_wake(wake);
}

const fn unpack_u64_pair(packed: u64) -> (u32, u32) {
	((packed >> 32) as u32, packed as u32)
}

fn mf_guid_codec_name(guid: Guid) -> String {
	let bytes = guid.d1.to_le_bytes();
	match &bytes {
		b"H264" | b"AVC1" | b"avc1" => "H.264".to_string(),
		b"HEVC" | b"HVC1" | b"hvc1" => "HEVC".to_string(),
		b"AV01" | b"av01" => "AV1".to_string(),
		b"VP90" => "VP9".to_string(),
		b"VP80" => "VP8".to_string(),
		b"MJPG" => "MJPEG".to_string(),
		b"WMV3" | b"WVC1" => "WMV".to_string(),
		_ if guid.d1 == 0x0000_1610 => "AAC".to_string(),
		_ if guid.d1 == 0x0000_0055 => "MP3".to_string(),
		_ if guid.d1 == 0x0000_0001 || guid.d1 == 0x0000_0003 => "PCM".to_string(),
		_ => {
			let ascii: String = bytes
				.iter()
				.filter(|&&b| b.is_ascii_graphic())
				.map(|&b| b as char)
				.collect();
			if ascii.len() == 4 {
				ascii
			} else {
				"Media Foundation".to_string()
			}
		},
	}
}
