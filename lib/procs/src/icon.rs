//! Native executable icon extraction for desktop Hosts.
//!
//! Reads the bitmap of an executable's primary icon on demand (`Rgba8Premul`)
//! so task-manager rows and details can display real application icons on
//! platforms whose UI doesn't synthesize them out of band.

use std::path::Path;

/// Premultiplied RGBA8 bitmap extracted from an executable's primary icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppIcon {
	/// Bitmap width in pixels.
	pub width:       u32,
	/// Bitmap height in pixels.
	pub height:      u32,
	/// Top-down premultiplied RGBA8 pixels (`width * height * 4` bytes).
	pub rgba_premul: Vec<u8>,
}

/// Extracts the primary application icon bitmap from executable `path`.
///
/// Returns `None` when `path` is empty, relative, UNC/network-backed, missing,
/// has no icon resource, or runs on a target without host extraction.
#[cfg(windows)]
pub fn executable_icon(path: &Path) -> Option<AppIcon> {
	win::executable_icon(path)
}

/// Extracts the primary application icon bitmap from executable `path`.
///
/// Host icon extraction is implemented on Windows only.
#[cfg(not(windows))]
pub const fn executable_icon(path: &Path) -> Option<AppIcon> {
	let _ = path;
	None
}

#[cfg(windows)]
mod win {
	use std::{
		ffi::c_void,
		mem::{size_of, zeroed},
		os::windows::ffi::OsStrExt,
		path::{Component, Path, Prefix},
		ptr::null_mut,
	};

	use windows_sys::Win32::{
		Graphics::Gdi::{
			BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC,
			GetDIBits, GetObjectW, HBITMAP, HDC, ReleaseDC,
		},
		Storage::FileSystem::GetDriveTypeW,
		System::WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
		UI::{
			Shell::ExtractIconExW,
			WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO, PrivateExtractIconsW},
		},
	};

	use super::AppIcon;

	/// Target icon size requested from the shell extractor (fits desktop rows
	/// and the 2x 30px detail/phone badge).
	const ICON_PX: i32 = 64;
	/// Upper bound on extracted icon width and height in pixels.
	const MAX_SIDE: i32 = 256;

	struct IconGuard(HICON);
	impl Drop for IconGuard {
		fn drop(&mut self) {
			if !self.0.is_null() {
				// SAFETY: `self.0` is an owned icon handle created by a shell
				// extraction API.
				unsafe {
					DestroyIcon(self.0);
				}
			}
		}
	}

	struct BitmapGuard(HBITMAP);
	impl Drop for BitmapGuard {
		fn drop(&mut self) {
			if !self.0.is_null() {
				// SAFETY: `self.0` is an owned GDI bitmap handle from
				// `GetIconInfo`.
				unsafe {
					DeleteObject(self.0.cast());
				}
			}
		}
	}

	struct ScreenDc(HDC);
	impl Drop for ScreenDc {
		fn drop(&mut self) {
			if !self.0.is_null() {
				// SAFETY: `self.0` is a screen DC acquired via `GetDC(null_mut())`.
				unsafe {
					ReleaseDC(null_mut(), self.0);
				}
			}
		}
	}

	pub(super) fn executable_icon(path: &Path) -> Option<AppIcon> {
		if path.as_os_str().is_empty()
			|| !path.is_absolute()
			|| !path
				.extension()
				.is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
		{
			return None;
		}
		let Some(Component::Prefix(prefix)) = path.components().next() else {
			return None;
		};
		let (Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)) = prefix.kind() else {
			return None;
		};
		let root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
		// SAFETY: `root` is a NUL-terminated `"X:\\"` volume root path; skip
		// mapped network drives (`DRIVE_REMOTE`) and unbacked roots so the
		// extractor never blocks on network shares.
		let drive_kind = unsafe { GetDriveTypeW(root.as_ptr()) };
		if !matches!(drive_kind, DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK) {
			return None;
		}
		let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
		if wide.contains(&0) {
			return None;
		}
		wide.push(0);

		let icon = extract_hicon(&wide)?;
		// SAFETY: `ICONINFO` contains only plain integer and nullable handle
		// fields.
		let mut info: ICONINFO = unsafe { zeroed() };
		// SAFETY: `icon.0` is a valid live `HICON`.
		if unsafe { GetIconInfo(icon.0, &mut info) } == 0 {
			return None;
		}
		let color_bmp = BitmapGuard(info.hbmColor);
		let mask_bmp = BitmapGuard(info.hbmMask);

		// SAFETY: Passing null asks Win32 for the screen DC; `ScreenDc::Drop`
		// releases it.
		let dc = ScreenDc(unsafe { GetDC(null_mut()) });
		if dc.0.is_null() {
			return None;
		}

		let (width, height, bgra) = if color_bmp.0.is_null() {
			read_mono_icon(dc.0, mask_bmp.0)?
		} else {
			read_color_icon(dc.0, color_bmp.0, mask_bmp.0)?
		};

		if !bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0) {
			return None;
		}

		let mut rgba_premul = Vec::with_capacity(bgra.len());
		for px in bgra.as_chunks::<4>().0 {
			let [b, g, r, a] = *px;
			rgba_premul.extend_from_slice(&[premul(r, a), premul(g, a), premul(b, a), a]);
		}

		Some(AppIcon { width, height, rgba_premul })
	}

	fn extract_hicon(wide_nul: &[u16]) -> Option<IconGuard> {
		let mut hicon: HICON = null_mut();
		let mut icon_id: u32 = 0;
		// SAFETY: `wide_nul` is NUL-terminated; `hicon` and `icon_id` receive at
		// most 1 entry.
		let got = unsafe {
			PrivateExtractIconsW(
				wide_nul.as_ptr(),
				0,
				ICON_PX,
				ICON_PX,
				&mut hicon,
				&mut icon_id,
				1,
				0,
			)
		};
		if got != 0 && got != u32::MAX && !hicon.is_null() {
			return Some(IconGuard(hicon));
		}

		hicon = null_mut();
		// SAFETY: `wide_nul` is NUL-terminated; `hicon` receives at most 1 large
		// icon handle.
		let fallback = unsafe { ExtractIconExW(wide_nul.as_ptr(), 0, &mut hicon, null_mut(), 1) };
		(fallback != 0 && fallback != u32::MAX && !hicon.is_null()).then_some(IconGuard(hicon))
	}

	fn bitmap_size(hbmp: HBITMAP) -> Option<(i32, i32)> {
		if hbmp.is_null() {
			return None;
		}
		// SAFETY: `BITMAP` is plain C data with no destructors.
		let mut bmp: BITMAP = unsafe { zeroed() };
		#[expect(clippy::cast_possible_truncation, reason = "sizeof BITMAP is tiny")]
		let size = size_of::<BITMAP>() as i32;
		// SAFETY: `hbmp` is a valid GDI bitmap and `&raw mut bmp` points to
		// `size` bytes.
		let written = unsafe { GetObjectW(hbmp.cast::<c_void>(), size, (&raw mut bmp).cast()) };
		if written == 0 {
			return None;
		}
		Some((bmp.bmWidth, bmp.bmHeight))
	}

	fn read_dib_bgra(dc: HDC, hbmp: HBITMAP, w: i32, h: i32) -> Option<Vec<u8>> {
		let w_u32 = u32::try_from(w).ok()?;
		let h_u32 = u32::try_from(h).ok()?;
		let len = usize::try_from(w_u32)
			.ok()?
			.checked_mul(usize::try_from(h_u32).ok()?)?
			.checked_mul(4)?;
		let mut pixels = vec![0u8; len];
		// SAFETY: `BITMAPINFO` is plain C data; negative `biHeight` requests
		// top-down rows.
		let mut bmi: BITMAPINFO = unsafe { zeroed() };
		#[expect(clippy::cast_possible_truncation, reason = "sizeof BITMAPINFOHEADER fits u32")]
		{
			bmi.bmiHeader = BITMAPINFOHEADER {
				biSize: size_of::<BITMAPINFOHEADER>() as u32,
				biWidth: w,
				biHeight: -h,
				biPlanes: 1,
				biBitCount: 32,
				biCompression: BI_RGB,
				..bmi.bmiHeader
			};
		}
		// SAFETY: `dc` and `hbmp` are valid handles, and `pixels` matches `w * h
		// * 4` bytes.
		let rows = unsafe {
			GetDIBits(dc, hbmp, 0, h_u32, pixels.as_mut_ptr().cast(), &raw mut bmi, DIB_RGB_COLORS)
		};
		(rows == h).then_some(pixels)
	}

	fn read_color_icon(
		dc: HDC,
		color_bmp: HBITMAP,
		mask_bmp: HBITMAP,
	) -> Option<(u32, u32, Vec<u8>)> {
		let (w, h) = bitmap_size(color_bmp)?;
		if w <= 0 || h <= 0 || w > MAX_SIDE || h > MAX_SIDE {
			return None;
		}
		let mut bgra = read_dib_bgra(dc, color_bmp, w, h)?;
		let has_alpha = bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
		if !has_alpha
			&& !mask_bmp.is_null()
			&& let Some((mw, mh)) = bitmap_size(mask_bmp)
			&& mw == w
			&& mh == h
			&& let Some(mask) = read_dib_bgra(dc, mask_bmp, w, h)
		{
			for (px, mpx) in bgra
				.as_chunks_mut::<4>()
				.0
				.iter_mut()
				.zip(mask.as_chunks::<4>().0)
			{
				let transparent = mpx[0] != 0 || mpx[1] != 0 || mpx[2] != 0;
				px[3] = if transparent { 0 } else { 255 };
			}
		}
		#[expect(clippy::cast_sign_loss, reason = "verified 0 < w <= MAX_SIDE and 0 < h <= MAX_SIDE")]
		Some((w as u32, h as u32, bgra))
	}

	pub(super) fn decode_mono_icon(and_plane: &[u8], xor_plane: &[u8]) -> Option<Vec<u8>> {
		if and_plane.len() != xor_plane.len() || !and_plane.len().is_multiple_of(4) {
			return None;
		}
		let mut bgra = Vec::with_capacity(and_plane.len());
		for (and_px, xor_px) in and_plane
			.as_chunks::<4>()
			.0
			.iter()
			.zip(xor_plane.as_chunks::<4>().0)
		{
			let and_on = and_px[0] != 0;
			let xor_on = xor_px[0] != 0;
			let px = match (and_on, xor_on) {
				(true, false) => [0, 0, 0, 0],
				// Destination-inverting XOR pixels need the painted background
				// to read cleanly; reject so callers fall back to catalog glyphs.
				(true, true) => return None,
				(false, _) => [xor_px[0], xor_px[1], xor_px[2], 255],
			};
			bgra.extend_from_slice(&px);
		}
		Some(bgra)
	}

	fn read_mono_icon(dc: HDC, mask_bmp: HBITMAP) -> Option<(u32, u32, Vec<u8>)> {
		let (w, double_h) = bitmap_size(mask_bmp)?;
		if double_h < 2 || double_h % 2 != 0 {
			return None;
		}
		let h = double_h / 2;
		if w <= 0 || h <= 0 || w > MAX_SIDE || h > MAX_SIDE {
			return None;
		}
		let raw = read_dib_bgra(dc, mask_bmp, w, double_h)?;
		let plane_bytes = raw.len() / 2;
		let (and_plane, xor_plane) = raw.split_at(plane_bytes);
		let bgra = decode_mono_icon(and_plane, xor_plane)?;
		#[expect(clippy::cast_sign_loss, reason = "verified 0 < w <= MAX_SIDE and 0 < h <= MAX_SIDE")]
		Some((w as u32, h as u32, bgra))
	}

	#[expect(clippy::cast_possible_truncation, reason = "(u8 * u8 + 127) / 255 fits in u8")]
	fn premul(ch: u8, alpha: u8) -> u8 {
		((u16::from(ch) * u16::from(alpha) + 127) / 255) as u8
	}
}

#[cfg(test)]
mod tests {
	use super::executable_icon;

	#[cfg(windows)]
	#[test]
	fn extracts_real_windows_executables_as_premultiplied_rgba() {
		let sys_root = std::env::var_os("SystemRoot")
			.map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from);

		let mut extracted = 0;
		for rel in [r"System32\notepad.exe", "explorer.exe", r"System32\cmd.exe"] {
			let exe = sys_root.join(rel);
			if !exe.exists() {
				continue;
			}
			let icon =
				executable_icon(&exe).unwrap_or_else(|| panic!("expected icon for {}", exe.display()));
			assert!(icon.width > 0 && icon.height > 0);
			assert_eq!(icon.rgba_premul.len(), (icon.width * icon.height * 4) as usize);
			assert!(
				icon
					.rgba_premul
					.as_chunks::<4>()
					.0
					.iter()
					.any(|px| px[3] > 0)
			);
			for px in icon.rgba_premul.as_chunks::<4>().0 {
				let a = px[3];
				assert!(px[0] <= a && px[1] <= a && px[2] <= a, "unpremultiplied pixel {px:?}");
			}
			extracted += 1;
		}
		assert!(
			extracted > 0,
			"at least one standard Windows binary exists under {}",
			sys_root.display()
		);
	}

	#[test]
	fn missing_relative_and_non_executable_paths_return_none() {
		use std::path::Path;

		assert_eq!(executable_icon(Path::new("")), None);
		assert_eq!(executable_icon(Path::new("notepad.exe")), None);
		assert_eq!(
			executable_icon(Path::new(r"C:\Windows\System32\definitely_no_such_app_xyz.exe")),
			None
		);
		assert_eq!(executable_icon(Path::new(r"\\server\share\app.exe")), None);

		let dir = std::env::temp_dir();
		let txt = dir.join(format!("stencil_procs_icon_test_{}.txt", std::process::id()));
		std::fs::write(&txt, b"plain text, not an icon").unwrap();
		assert_eq!(executable_icon(&txt), None);
		let _ = std::fs::remove_file(&txt);

		// A valid `.ico` container that `PrivateExtractIconsW` would accept
		// must still be rejected by the `.exe` contract.
		let ico = dir.join(format!("stencil_procs_icon_test_{}.ico", std::process::id()));
		#[rustfmt::skip]
		let minimal_ico: [u8; 70] = [
			0x00, 0x00, 0x01, 0x00, 0x01, 0x00, // ICONDIR: reserved=0, type=1, count=1
			0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x20, 0x00, // 1x1, 32bpp
			0x30, 0x00, 0x00, 0x00, // bytes in resource = 48
			0x16, 0x00, 0x00, 0x00, // offset = 22
			// BITMAPINFOHEADER (40 bytes): width=1, height=2 (XOR+AND), planes=1, 32bpp
			0x28, 0x00, 0x00, 0x00,
			0x01, 0x00, 0x00, 0x00,
			0x02, 0x00, 0x00, 0x00,
			0x01, 0x00, 0x20, 0x00,
			0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00,
			// XOR pixel (BGRA opaque blue) + 4-byte padded AND mask (0)
			0xff, 0x00, 0x00, 0xff,
			0x00, 0x00, 0x00, 0x00,
		];
		std::fs::write(&ico, minimal_ico).unwrap();
		assert_eq!(executable_icon(&ico), None);
		let _ = std::fs::remove_file(&ico);
	}

	#[cfg(windows)]
	#[test]
	fn mono_icon_decoder_handles_transparent_opaque_and_invert_pixels() {
		let and_ok = [255, 255, 255, 0, 0, 0, 0, 0];
		let xor_ok = [0, 0, 0, 0, 10, 20, 30, 0];
		assert_eq!(
			super::win::decode_mono_icon(&and_ok, &xor_ok),
			Some(vec![0, 0, 0, 0, 10, 20, 30, 255])
		);

		let and_inv = [255, 255, 255, 0];
		let xor_inv = [255, 255, 255, 0];
		assert_eq!(super::win::decode_mono_icon(&and_inv, &xor_inv), None);
	}
}
