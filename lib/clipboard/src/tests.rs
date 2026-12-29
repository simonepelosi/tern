use super::dib_to_png;

fn push32(v: u32, out: &mut Vec<u8>) {
	out.extend_from_slice(&v.to_le_bytes());
}

fn push16(v: u16, out: &mut Vec<u8>) {
	out.extend_from_slice(&v.to_le_bytes());
}

/// 2x2 bottom-up BGRA pixel array: memory rows are [red, green] (bottom)
/// then [blue, white] (top), all with alpha 0xff.
const PIXELS_2X2: [u8; 16] = [
	0x00, 0x00, 0xff, 0xff, // (0,1) red
	0x00, 0xff, 0x00, 0xff, // (1,1) green
	0xff, 0x00, 0x00, 0xff, // (0,0) blue
	0xff, 0xff, 0xff, 0xff, // (1,0) white
];

/// `CF_DIB` as Qt's clipboard writer emits it for 32-bit content: a plain
/// `BITMAPINFOHEADER` with `BI_BITFIELDS` compression and three DWORD
/// masks between header and pixels.
fn qt_cf_dib(width: u32, height: u32, pixels_bgra: &[u8], compression: u32) -> Vec<u8> {
	let mut d = Vec::with_capacity(52 + pixels_bgra.len());
	push32(40, &mut d); // biSize
	push32(width, &mut d);
	push32(height, &mut d); // positive: bottom-up
	push16(1, &mut d); // biPlanes
	push16(32, &mut d); // biBitCount
	push32(compression, &mut d);
	push32(pixels_bgra.len() as u32, &mut d); // biSizeImage
	push32(0, &mut d); // biXPelsPerMeter
	push32(0, &mut d); // biYPelsPerMeter
	push32(0, &mut d); // biClrUsed
	push32(0, &mut d); // biClrImportant
	if compression == 3 {
		push32(0x00ff_0000, &mut d); // red mask
		push32(0x0000_ff00, &mut d); // green mask
		push32(0x0000_00ff, &mut d); // blue mask
	}
	d.extend_from_slice(pixels_bgra);
	d
}

/// A V5 header with embedded BGRA masks and no masks after the header.
fn pixpin_dibv5(width: u32, height: u32, pixels_bgra: &[u8]) -> Vec<u8> {
	let mut d = Vec::with_capacity(124 + pixels_bgra.len());
	push32(124, &mut d); // bV5Size
	push32(width, &mut d);
	push32(height, &mut d);
	push16(1, &mut d); // bV5Planes
	push16(32, &mut d); // bV5BitCount
	push32(3, &mut d); // bV5Compression = BI_BITFIELDS
	push32(0, &mut d); // bV5SizeImage
	push32(0, &mut d); // bV5XPelsPerMeter
	push32(0, &mut d); // bV5YPelsPerMeter
	push32(0, &mut d); // bV5ClrUsed
	push32(0, &mut d); // bV5ClrImportant
	push32(0x00ff_0000, &mut d); // bV5RedMask
	push32(0x0000_ff00, &mut d); // bV5GreenMask
	push32(0x0000_00ff, &mut d); // bV5BlueMask
	push32(0xff00_0000, &mut d); // bV5AlphaMask
	push32(0x7352_4742, &mut d); // bV5CSType = LCS_sRGB
	d.extend_from_slice(&[0u8; 36]); // bV5Endpoints
	push32(0, &mut d); // bV5GammaRed
	push32(0, &mut d); // bV5GammaGreen
	push32(0, &mut d); // bV5GammaBlue
	push32(4, &mut d); // bV5Intent = LCS_GM_IMAGES
	push32(0, &mut d); // bV5ProfileData
	push32(0, &mut d); // bV5ProfileSize
	push32(0, &mut d); // bV5Reserved
	assert_eq!(d.len(), 124);
	d.extend_from_slice(pixels_bgra);
	d
}

fn decode_pixels(png: &[u8]) -> (u32, u32, Vec<[u8; 4]>) {
	let img = stencil_image::decode(stencil_image::Format::Png, png, stencil_image::Limits::NONE)
		.expect("fallback output must be valid PNG");
	(img.width, img.height, bytemuck::allocation::cast_vec(img.pixels))
}

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

#[test]
fn decodes_qt_cf_dib_with_bitfields_masks() {
	let dib = qt_cf_dib(2, 2, &PIXELS_2X2, 3);
	let png = dib_to_png(&dib).expect("BI_BITFIELDS CF_DIB must decode");
	let (w, h, px) = decode_pixels(&png);
	assert_eq!((w, h), (2, 2));
	// Row order flipped versus the bottom-up pixel array; BGRA -> RGBA.
	assert_eq!(px, vec![BLUE, WHITE, RED, GREEN]);
}

#[test]
fn decodes_pixpin_dibv5_with_embedded_masks() {
	let dib = pixpin_dibv5(2, 2, &PIXELS_2X2);
	let png = dib_to_png(&dib).expect("V5 BI_BITFIELDS DIB must decode");
	let (w, h, px) = decode_pixels(&png);
	assert_eq!((w, h), (2, 2));
	assert_eq!(px, vec![BLUE, WHITE, RED, GREEN]);
}

#[test]
fn decodes_plain_bi_rgb_dib() {
	// The common "copy image" payload: BI_RGB, 32-bit, no masks. The
	// fourth byte is unused per the DIB contract — zero it to prove the
	// decode still yields opaque pixels.
	let mut pixels = PIXELS_2X2;
	for alpha in pixels.iter_mut().skip(3).step_by(4) {
		*alpha = 0;
	}
	let dib = qt_cf_dib(2, 2, &pixels, 0);
	let png = dib_to_png(&dib).expect("BI_RGB CF_DIB must decode");
	let (w, h, px) = decode_pixels(&png);
	assert_eq!((w, h), (2, 2));
	assert_eq!(px, vec![BLUE, WHITE, RED, GREEN]);
}

#[test]
fn rejects_malformed_dib() {
	assert!(dib_to_png(&[0u8; 12]).is_err(), "short buffer must not decode");
	let mut oversized_header = qt_cf_dib(2, 2, &PIXELS_2X2, 3);
	oversized_header[0..4].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
	assert!(dib_to_png(&oversized_header).is_err(), "header size beyond buffer must not decode");
}
