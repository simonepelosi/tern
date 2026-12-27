//! Point cloud formats:
//! - **XYZ / PTS** (`.xyz`, `.pts`): ASCII whitespace/comma/semicolon-separated
//!   `x y z`, `x y z intensity`, `x y z r g b` (`0..=255` or `0..=1`), `x y z
//!   nx ny nz`, or Leica `x y z intensity r g b` with optional leading
//!   point-count line and `#` / `//` comments.
//! - **PCD** (`.pcd`): Point Cloud Library v0.7 (`DATA ascii`, `DATA binary`,
//!   and `DATA binary_compressed` using pure-Rust LZF decompression over
//!   column-major field layout), unpacking `x`/`y`/`z`, packed `rgb`/`rgba`,
//!   separate `r`/`g`/`b`/`a`, `normal_x`/`y`/`z` (`nx`/`ny`/`nz`), and
//!   `intensity`.
//! - **LAS 1.0–1.4** (`.las`): ASPRS binary `LiDAR` (`LASF`), versions 1.0–1.4
//!   including LAS 1.4 64-bit point counts, point data record formats 0–10,
//!   double-precision scaled coordinates rebased onto their bounding-box center
//!   ([`Mesh::origin`]), 16-bit (and legacy 8-bit) RGB colors on formats
//!   2/3/5/7/8/10, and intensity grayscale fallback on 0/1/4/6/9. Compressed
//!   LAZ files (point format bit `0x80`) are rejected with
//!   [`Error::Unsupported`].

use stencil_color::Rgba8;
use stencil_math::{DVec3, Vec3};

use crate::{
	Error, Input,
	mesh::{Mesh, Part, Primitive, Stats, byte16, unit},
};

/// Upper bound on points loaded from a single untrusted file to prevent OOM.
const MAX_POINTS: usize = 10_000_000;
/// Maximum decompressed payload size for PCD `binary_compressed` (256 MiB).
const MAX_DECOMPRESSED_BYTES: usize = 256 << 20;
/// Maximum number of fields declared in a PCD header.
const MAX_PCD_FIELDS: usize = 256;
/// Maximum byte stride per point in a PCD file.
const MAX_PCD_STRIDE: usize = 4096;
/// Coordinate magnitude above which XYZ/PCD clouds rebase onto `mesh.origin`.
const REBASE_THRESHOLD: f64 = 1e4;

/// Finalizes a point cloud into a [`Mesh`] with a single [`Primitive::Points`]
/// part.
fn finish_cloud(
	positions: Vec<Vec3>,
	normals: Vec<Vec3>,
	colors: Option<Vec<Rgba8>>,
	origin: DVec3,
	skipped: usize,
) -> Mesh {
	let n = positions.len();
	let normals = if normals.len() == n {
		normals
	} else {
		vec![Vec3::ZERO; n]
	};
	let indices: Vec<u32> = (0..n as u32).collect();
	let parts = if n > 0 {
		vec![Part {
			primitive: Primitive::Points,
			range:     0..n as u32,
			material:  None,
			mapped:    false,
			scope:     0,
		}]
	} else {
		Vec::new()
	};
	Mesh {
		positions,
		normals,
		colors,
		indices,
		parts,
		origin,
		stats: Stats { vertices: n, points: n, skipped, ..Stats::default() },
		..Mesh::default()
	}
}

/// Rebases double-precision coordinates onto their bounding-box center when
/// `force_center` is set or any coordinate exceeds [`REBASE_THRESHOLD`].
fn rebase_positions(raw: &[DVec3], force_center: bool) -> (Vec<Vec3>, DVec3) {
	if raw.is_empty() {
		return (Vec::new(), DVec3::ZERO);
	}
	let mut min_p = DVec3::splat(f64::INFINITY);
	let mut max_p = DVec3::splat(f64::NEG_INFINITY);
	let mut max_abs = 0.0_f64;
	for &p in raw {
		min_p = min_p.min(p);
		max_p = max_p.max(p);
		max_abs = max_abs.max(p.x.abs()).max(p.y.abs()).max(p.z.abs());
	}
	let origin =
		if (force_center || max_abs > REBASE_THRESHOLD) && min_p.is_finite() && max_p.is_finite() {
			min_p.midpoint(max_p)
		} else {
			DVec3::ZERO
		};
	let positions = raw.iter().map(|&p| (p - origin).as_vec3()).collect();
	(positions, origin)
}

/// Maps optional intensity samples into opaque grayscale vertex colors.
fn intensities_to_colors(samples: &[Option<f64>]) -> Option<Vec<Rgba8>> {
	let mut min_i = f64::INFINITY;
	let mut max_i = f64::NEG_INFINITY;
	let mut any = false;
	for &s in samples {
		if let Some(v) = s
			&& v.is_finite()
		{
			min_i = min_i.min(v);
			max_i = max_i.max(v);
			any = true;
		}
	}
	if !any {
		return None;
	}
	let span = max_i - min_i;
	let colors = samples
		.iter()
		.map(|&s| {
			let Some(v) = s.filter(|v| v.is_finite()) else {
				return Rgba8([255; 4]);
			};
			let gray = if min_i >= 0.0 && max_i <= 1.0 {
				(v.clamp(0.0, 1.0) * 255.0).round() as u8
			} else if min_i >= 0.0 && max_i <= 255.0 {
				v.clamp(0.0, 255.0).round() as u8
			} else if span > 0.0 {
				(((v - min_i) / span).clamp(0.0, 1.0) * 255.0).round() as u8
			} else {
				200
			};
			Rgba8([gray, gray, gray, 255])
		})
		.collect();
	Some(colors)
}

// ---------------------------------------------------------------------------
// XYZ / PTS
// ---------------------------------------------------------------------------

/// Parses an ASCII XYZ or Leica PTS point cloud into [`Primitive::Points`].
pub fn parse_xyz(bytes: &[u8], input: Input) -> Result<Mesh, Error> {
	let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
	let slice = match input {
		Input::Complete => bytes,
		Input::Partial => bytes
			.iter()
			.rposition(|&b| b == b'\n' || b == b'\r')
			.map_or_default(|end| &bytes[..end]),
	};
	let text = match std::str::from_utf8(slice) {
		Ok(t) => t,
		Err(e) if input == Input::Partial && e.error_len().is_none() => {
			std::str::from_utf8(&slice[..e.valid_up_to()]).unwrap_or("")
		},
		Err(_) => return Err(Error::Malformed("XYZ/PTS file is not valid UTF-8".to_owned())),
	};

	let est = (slice.len() / 24).min(65_536);
	let mut raw_pos: Vec<DVec3> = Vec::with_capacity(est);
	let mut raw_col3: Vec<Option<[f32; 3]>> = Vec::new();
	let mut raw_rgba: Vec<Option<[f32; 4]>> = Vec::new();
	let mut raw_norm: Vec<Option<Vec3>> = Vec::new();
	let mut raw_intensity: Vec<Option<f64>> = Vec::new();

	let mut any_col3 = false;
	let mut any_col3_negative = false;
	let mut any_col3_gt_one = false;
	let mut any_rgba = false;
	let mut any_rgba_gt_one = false;
	let mut any_norm = false;
	let mut any_intensity = false;

	let mut seen_first = false;
	let mut skipped = 0usize;
	let mut tokens: Vec<&str> = Vec::with_capacity(12);

	for raw_line in text.lines() {
		let line = strip_xyz_comment(raw_line);
		if line.is_empty() {
			continue;
		}
		tokens.clear();
		tokens.extend(
			line
				.split(|c: char| c.is_ascii_whitespace() || c == ',' || c == ';')
				.filter(|t| !t.is_empty()),
		);
		if tokens.is_empty() {
			continue;
		}
		// Optional leading point-count line in `.pts` files.
		if !seen_first {
			seen_first = true;
			if tokens.len() == 1 && tokens[0].parse::<u64>().is_ok() {
				continue;
			}
		}
		if raw_pos.len() >= MAX_POINTS {
			skipped += 1;
			continue;
		}
		if tokens.len() < 3 {
			skipped += 1;
			continue;
		}
		let (Ok(x), Ok(y), Ok(z)) =
			(tokens[0].parse::<f64>(), tokens[1].parse::<f64>(), tokens[2].parse::<f64>())
		else {
			skipped += 1;
			continue;
		};
		let p = DVec3::new(x, y, z);
		if !p.is_finite() {
			skipped += 1;
			continue;
		}

		let idx = raw_pos.len();
		raw_pos.push(p);

		let rest = &tokens[3..];
		match rest.len() {
			0 => {},
			// `x y z intensity`, or `x y z intensity classification` (the class
			// is not shown)
			1 | 2 => {
				if let Ok(inten) = rest[0].parse::<f64>()
					&& inten.is_finite()
				{
					any_intensity = true;
					raw_intensity.resize(idx, None);
					raw_intensity.push(Some(inten));
				}
			},
			// `x y z r g b` or `x y z nx ny nz`
			3 => {
				if let (Ok(a), Ok(b), Ok(c)) =
					(rest[0].parse::<f32>(), rest[1].parse::<f32>(), rest[2].parse::<f32>())
					&& a.is_finite()
					&& b.is_finite()
					&& c.is_finite()
				{
					if a < 0.0 || b < 0.0 || c < 0.0 {
						any_col3_negative = true;
					}
					if a > 1.0 || b > 1.0 || c > 1.0 {
						any_col3_gt_one = true;
					}
					any_col3 = true;
					raw_col3.resize(idx, None);
					raw_col3.push(Some([a, b, c]));
				}
			},
			// Leica `.pts`: `x y z intensity r g b`
			4 => {
				if let Ok(inten) = rest[0].parse::<f64>()
					&& inten.is_finite()
				{
					any_intensity = true;
					raw_intensity.resize(idx, None);
					raw_intensity.push(Some(inten));
				}
				if let (Ok(r), Ok(g), Ok(b)) =
					(rest[1].parse::<f32>(), rest[2].parse::<f32>(), rest[3].parse::<f32>())
					&& r.is_finite()
					&& g.is_finite()
					&& b.is_finite()
				{
					if r > 1.0 || g > 1.0 || b > 1.0 {
						any_rgba_gt_one = true;
					}
					any_rgba = true;
					raw_rgba.resize(idx, None);
					raw_rgba.push(Some([r, g, b, f32::NAN]));
				}
			},
			// `x y z intensity r g b a`
			5 => {
				if let (Ok(r), Ok(g), Ok(b), Ok(a)) = (
					rest[1].parse::<f32>(),
					rest[2].parse::<f32>(),
					rest[3].parse::<f32>(),
					rest[4].parse::<f32>(),
				) && r.is_finite()
					&& g.is_finite()
					&& b.is_finite()
					&& a.is_finite()
				{
					if r > 1.0 || g > 1.0 || b > 1.0 || a > 1.0 {
						any_rgba_gt_one = true;
					}
					any_rgba = true;
					raw_rgba.resize(idx, None);
					raw_rgba.push(Some([r, g, b, a]));
				}
			},
			// `x y z r g b nx ny nz` (or `x y z nx ny nz r g b`)
			6 => {
				if let (Ok(a0), Ok(a1), Ok(a2), Ok(b0), Ok(b1), Ok(b2)) = (
					rest[0].parse::<f32>(),
					rest[1].parse::<f32>(),
					rest[2].parse::<f32>(),
					rest[3].parse::<f32>(),
					rest[4].parse::<f32>(),
					rest[5].parse::<f32>(),
				) && a0.is_finite()
					&& a1.is_finite()
					&& a2.is_finite()
					&& b0.is_finite()
					&& b1.is_finite()
					&& b2.is_finite()
				{
					let first_is_normal =
						(a0 < 0.0 || a1 < 0.0 || a2 < 0.0) || (b0 > 1.0 || b1 > 1.0 || b2 > 1.0);
					let (col, nrm) = if first_is_normal {
						([b0, b1, b2], Vec3::new(a0, a1, a2))
					} else {
						([a0, a1, a2], Vec3::new(b0, b1, b2))
					};
					if col[0] > 1.0 || col[1] > 1.0 || col[2] > 1.0 {
						any_rgba_gt_one = true;
					}
					any_rgba = true;
					raw_rgba.resize(idx, None);
					raw_rgba.push(Some([col[0], col[1], col[2], f32::NAN]));
					any_norm = true;
					raw_norm.resize(idx, None);
					raw_norm.push(Some(unit(nrm)));
				}
			},
			// `x y z intensity r g b nx ny nz ...`
			_ => {
				if let (Ok(r), Ok(g), Ok(b)) =
					(rest[1].parse::<f32>(), rest[2].parse::<f32>(), rest[3].parse::<f32>())
					&& r.is_finite()
					&& g.is_finite()
					&& b.is_finite()
				{
					if r > 1.0 || g > 1.0 || b > 1.0 {
						any_rgba_gt_one = true;
					}
					any_rgba = true;
					raw_rgba.resize(idx, None);
					raw_rgba.push(Some([r, g, b, f32::NAN]));
				}
				if rest.len() >= 7
					&& let (Ok(nx), Ok(ny), Ok(nz)) =
						(rest[4].parse::<f32>(), rest[5].parse::<f32>(), rest[6].parse::<f32>())
					&& nx.is_finite()
					&& ny.is_finite()
					&& nz.is_finite()
				{
					any_norm = true;
					raw_norm.resize(idx, None);
					raw_norm.push(Some(unit(Vec3::new(nx, ny, nz))));
				}
			},
		}
	}

	let n = raw_pos.len();
	let (positions, origin) = rebase_positions(&raw_pos, false);

	let normals = if any_norm {
		raw_norm.resize(n, None);
		raw_norm
			.into_iter()
			.map(|v| v.unwrap_or(Vec3::ZERO))
			.collect()
	} else if any_col3 && any_col3_negative {
		raw_col3.resize(n, None);
		raw_col3
			.iter()
			.map(|v| v.map_or(Vec3::ZERO, |[x, y, z]| unit(Vec3::new(x, y, z))))
			.collect()
	} else {
		Vec::new()
	};

	let byte_scale = any_rgba_gt_one || any_col3_gt_one;
	let to_u8 = |v: f32| -> u8 {
		if byte_scale {
			v.clamp(0.0, 255.0).round() as u8
		} else {
			(v.clamp(0.0, 1.0) * 255.0).round() as u8
		}
	};

	let colors = if any_rgba || (any_col3 && !any_col3_negative) {
		raw_rgba.resize(n, None);
		raw_col3.resize(n, None);
		let mut out = Vec::with_capacity(n);
		for i in 0..n {
			if let Some([r, g, b, a]) = raw_rgba[i] {
				let alpha = if a.is_nan() { 255 } else { to_u8(a) };
				out.push(Rgba8([to_u8(r), to_u8(g), to_u8(b), alpha]));
			} else if !any_col3_negative && let Some([r, g, b]) = raw_col3[i] {
				out.push(Rgba8([to_u8(r), to_u8(g), to_u8(b), 255]));
			} else {
				out.push(Rgba8([255; 4]));
			}
		}
		Some(out)
	} else if any_intensity {
		raw_intensity.resize(n, None);
		intensities_to_colors(&raw_intensity)
	} else {
		None
	};

	Ok(finish_cloud(positions, normals, colors, origin, skipped))
}

/// Strips `#` and `//` comments and surrounding whitespace from an XYZ/PTS
/// line.
fn strip_xyz_comment(line: &str) -> &str {
	let line = line.split_once('#').map_or(line, |(b, _)| b);
	let line = line.split_once("//").map_or(line, |(b, _)| b);
	line.trim()
}

// ---------------------------------------------------------------------------
// PCD (Point Cloud Data v0.7)
// ---------------------------------------------------------------------------

/// Returns `true` when `head` starts with a PCD header (`# .PCD` or `FIELDS` +
/// `SIZE` + `TYPE`).
pub fn is_pcd_header(head: &[u8]) -> bool {
	let head = head.strip_prefix(b"\xef\xbb\xbf").unwrap_or(head);
	let text = match std::str::from_utf8(head) {
		Ok(s) => s,
		Err(e) => std::str::from_utf8(&head[..e.valid_up_to()]).unwrap_or(""),
	};
	let mut has_fields = false;
	let mut has_size = false;
	let mut has_type = false;
	for raw_line in text.lines().take(32) {
		let line = raw_line.trim_start();
		if line.starts_with("# .PCD") || line.starts_with("#.PCD") {
			return true;
		}
		if line.starts_with('#') || line.is_empty() {
			continue;
		}
		let kw = line.split_ascii_whitespace().next().unwrap_or("");
		match kw {
			"FIELDS" => has_fields = true,
			"SIZE" => has_size = true,
			"TYPE" => has_type = true,
			"DATA" => break,
			_ => {},
		}
		if has_fields && has_size && has_type {
			return true;
		}
	}
	has_fields && has_size && has_type
}

/// Scalar type of a PCD field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PcdType {
	I,
	U,
	F,
}

/// Encoding declared by the PCD `DATA` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PcdData {
	Ascii,
	Binary,
	BinaryCompressed,
}

/// Semantic role of a PCD field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PcdRole {
	X,
	Y,
	Z,
	Nx,
	Ny,
	Nz,
	Rgb,
	Rgba,
	R,
	G,
	B,
	A,
	Intensity,
	Pad,
	Other,
}

impl PcdRole {
	fn of(name: &str) -> Self {
		match name {
			"x" => Self::X,
			"y" => Self::Y,
			"z" => Self::Z,
			"normal_x" | "nx" => Self::Nx,
			"normal_y" | "ny" => Self::Ny,
			"normal_z" | "nz" => Self::Nz,
			"rgb" => Self::Rgb,
			"rgba" => Self::Rgba,
			"r" | "red" => Self::R,
			"g" | "green" => Self::G,
			"b" | "blue" => Self::B,
			"a" | "alpha" => Self::A,
			"intensity" | "i" => Self::Intensity,
			"_" => Self::Pad,
			_ => Self::Other,
		}
	}
}

/// One column described by `FIELDS` / `SIZE` / `TYPE` / `COUNT`.
#[derive(Clone, Copy, Debug)]
struct PcdField {
	role:        PcdRole,
	size:        usize,
	ty:          PcdType,
	count:       usize,
	/// Byte offset in a row-major `DATA binary` record.
	byte_offset: usize,
	/// Token index in a `DATA ascii` line.
	ascii_index: usize,
}

/// Parsed PCD header.
struct PcdHeader {
	fields:     Vec<PcdField>,
	stride:     usize,
	ascii_cols: usize,
	num_points: usize,
	data_mode:  PcdData,
	data_start: usize,
}

/// Parses a PCD v0.7 point cloud (ASCII, binary, or `binary_compressed`).
pub fn parse_pcd(bytes: &[u8], input: Input) -> Result<Mesh, Error> {
	let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
	let Some(header) = parse_pcd_header(bytes, input)? else {
		return Ok(Mesh::default());
	};
	let payload = &bytes[header.data_start..];
	match header.data_mode {
		PcdData::Ascii => parse_pcd_ascii(&header, payload, input),
		PcdData::Binary => parse_pcd_binary(&header, payload, input),
		PcdData::BinaryCompressed => parse_pcd_compressed(&header, payload, input),
	}
}

/// Reads the ASCII PCD header up through the `DATA ...` line.
fn parse_pcd_header(bytes: &[u8], input: Input) -> Result<Option<PcdHeader>, Error> {
	let mut pos = 0usize;
	let mut names: Vec<String> = Vec::new();
	let mut sizes: Vec<usize> = Vec::new();
	let mut types: Vec<PcdType> = Vec::new();
	let mut counts: Vec<usize> = Vec::new();
	let mut width: Option<u64> = None;
	let mut height: Option<u64> = None;
	let mut points: Option<u64> = None;
	let mut data_mode: Option<PcdData> = None;

	while pos < bytes.len() {
		let rest = &bytes[pos..];
		let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
			return if input == Input::Partial {
				Ok(None)
			} else {
				Err(Error::Truncated)
			};
		};
		let line_bytes = rest[..nl].strip_suffix(b"\r").unwrap_or(&rest[..nl]);
		pos += nl + 1;

		let line = std::str::from_utf8(line_bytes)
			.map_err(|_| Error::Malformed("PCD header is not valid UTF-8".to_owned()))?
			.trim();
		if line.is_empty() || line.starts_with('#') {
			continue;
		}
		let mut parts = line.split_ascii_whitespace();
		let Some(kw) = parts.next() else {
			continue;
		};
		match kw {
			"VERSION" | "VIEWPOINT" => {},
			"FIELDS" => {
				names = parts.map(str::to_owned).collect();
				if names.len() > MAX_PCD_FIELDS {
					return Err(Error::Malformed("PCD header has too many fields".to_owned()));
				}
			},
			"SIZE" => {
				sizes.clear();
				for p in parts {
					let s = p
						.parse::<usize>()
						.map_err(|_| Error::Malformed(format!("invalid PCD SIZE `{p}`")))?;
					if !matches!(s, 1 | 2 | 4 | 8) {
						return Err(Error::Malformed(format!("unsupported PCD SIZE {s}")));
					}
					sizes.push(s);
				}
			},
			"TYPE" => {
				types.clear();
				for p in parts {
					let t = match p {
						"I" => PcdType::I,
						"U" => PcdType::U,
						"F" => PcdType::F,
						_ => return Err(Error::Malformed(format!("unsupported PCD TYPE `{p}`"))),
					};
					types.push(t);
				}
			},
			"COUNT" => {
				counts.clear();
				for p in parts {
					let c = p
						.parse::<usize>()
						.map_err(|_| Error::Malformed(format!("invalid PCD COUNT `{p}`")))?;
					if c == 0 || c > 256 {
						return Err(Error::Malformed(format!("invalid PCD COUNT {c}")));
					}
					counts.push(c);
				}
			},
			"WIDTH" => {
				width = parts.next().and_then(|p| p.parse::<u64>().ok());
			},
			"HEIGHT" => {
				height = parts.next().and_then(|p| p.parse::<u64>().ok());
			},
			"POINTS" => {
				points = parts.next().and_then(|p| p.parse::<u64>().ok());
			},
			"DATA" => {
				let mode = parts
					.next()
					.ok_or_else(|| Error::Malformed("PCD DATA line missing encoding".to_owned()))?;
				data_mode = Some(match mode {
					"ascii" => PcdData::Ascii,
					"binary" => PcdData::Binary,
					"binary_compressed" => PcdData::BinaryCompressed,
					_ => return Err(Error::Unsupported(format!("PCD DATA {mode}"))),
				});
				break;
			},
			_ => {},
		}
	}

	let Some(data_mode) = data_mode else {
		return if input == Input::Partial {
			Ok(None)
		} else {
			Err(Error::Truncated)
		};
	};

	if names.is_empty() || names.len() != sizes.len() || names.len() != types.len() {
		return Err(Error::Malformed("PCD FIELDS/SIZE/TYPE length mismatch".to_owned()));
	}
	if counts.is_empty() {
		counts = vec![1; names.len()];
	} else if counts.len() != names.len() {
		return Err(Error::Malformed("PCD COUNT length mismatch".to_owned()));
	}

	let mut fields = Vec::with_capacity(names.len());
	let mut stride = 0usize;
	let mut ascii_cols = 0usize;
	let (mut has_x, mut has_y, mut has_z) = (false, false, false);
	for i in 0..names.len() {
		if types[i] == PcdType::F && !matches!(sizes[i], 4 | 8) {
			return Err(Error::Malformed(format!("invalid PCD float size {}", sizes[i])));
		}
		let role = PcdRole::of(&names[i]);
		match role {
			PcdRole::X => has_x = true,
			PcdRole::Y => has_y = true,
			PcdRole::Z => has_z = true,
			_ => {},
		}
		let width_bytes = sizes[i]
			.checked_mul(counts[i])
			.ok_or_else(|| Error::Malformed("PCD field size overflow".to_owned()))?;
		fields.push(PcdField {
			role,
			size: sizes[i],
			ty: types[i],
			count: counts[i],
			byte_offset: stride,
			ascii_index: ascii_cols,
		});
		stride = stride
			.checked_add(width_bytes)
			.ok_or_else(|| Error::Malformed("PCD stride overflow".to_owned()))?;
		ascii_cols = ascii_cols
			.checked_add(counts[i])
			.ok_or_else(|| Error::Malformed("PCD column count overflow".to_owned()))?;
	}
	if stride == 0 || stride > MAX_PCD_STRIDE {
		return Err(Error::Malformed(format!("invalid PCD point stride {stride}")));
	}
	if !(has_x && has_y && has_z) {
		return Err(Error::Malformed("PCD header missing x, y or z field".to_owned()));
	}

	let declared = points
		.or_else(|| {
			let w = width?;
			let h = height.unwrap_or(1);
			w.checked_mul(h)
		})
		.ok_or_else(|| Error::Malformed("PCD header missing point count".to_owned()))?;
	if declared > MAX_POINTS as u64 {
		return Err(Error::Malformed(format!("PCD point count {declared} exceeds limit")));
	}

	Ok(Some(PcdHeader {
		fields,
		stride,
		ascii_cols,
		num_points: declared as usize,
		data_mode,
		data_start: pos,
	}))
}

/// Reads an ASCII PCD body.
fn parse_pcd_ascii(header: &PcdHeader, payload: &[u8], input: Input) -> Result<Mesh, Error> {
	let slice = match input {
		Input::Complete => payload,
		Input::Partial => payload
			.iter()
			.rposition(|&b| b == b'\n' || b == b'\r')
			.map_or_default(|end| &payload[..end]),
	};
	let text = match std::str::from_utf8(slice) {
		Ok(t) => t,
		Err(e) if input == Input::Partial && e.error_len().is_none() => {
			std::str::from_utf8(&slice[..e.valid_up_to()]).unwrap_or("")
		},
		Err(_) => return Err(Error::Malformed("PCD ASCII body is not valid UTF-8".to_owned())),
	};

	let mut acc = PcdAccum::new(header, header.num_points.min(slice.len() / 6 + 1));
	let mut tokens: Vec<&str> = Vec::with_capacity(header.ascii_cols);
	let mut rows = 0usize;

	for raw_line in text.lines() {
		if rows >= header.num_points {
			break;
		}
		let line = raw_line.trim();
		if line.is_empty() || line.starts_with('#') {
			continue;
		}
		rows += 1;
		tokens.clear();
		tokens.extend(line.split_ascii_whitespace());
		if tokens.len() < header.ascii_cols {
			acc.skipped += 1;
			continue;
		}
		let mut x = f64::NAN;
		let mut y = f64::NAN;
		let mut z = f64::NAN;
		let mut nx = 0.0_f32;
		let mut ny = 0.0_f32;
		let mut nz = 0.0_f32;
		let mut packed: Option<(u32, bool)> = None;
		let mut sep_rgb = [0.0_f64; 3];
		let mut sep_a = 1.0_f64;
		let mut sep_float = false;
		let mut intensity: Option<f64> = None;

		for f in &header.fields {
			let tok = tokens[f.ascii_index];
			match f.role {
				PcdRole::X => x = tok.parse().unwrap_or(f64::NAN),
				PcdRole::Y => y = tok.parse().unwrap_or(f64::NAN),
				PcdRole::Z => z = tok.parse().unwrap_or(f64::NAN),
				PcdRole::Nx => nx = tok.parse().unwrap_or(0.0),
				PcdRole::Ny => ny = tok.parse().unwrap_or(0.0),
				PcdRole::Nz => nz = tok.parse().unwrap_or(0.0),
				PcdRole::Rgb | PcdRole::Rgba => {
					let bits = parse_pcd_packed_ascii(tok, f.ty);
					if let Some(bits) = bits {
						packed = Some((bits, f.role == PcdRole::Rgba));
					}
				},
				PcdRole::R => {
					sep_rgb[0] = tok.parse().unwrap_or(0.0);
					sep_float |= f.ty == PcdType::F;
				},
				PcdRole::G => {
					sep_rgb[1] = tok.parse().unwrap_or(0.0);
					sep_float |= f.ty == PcdType::F;
				},
				PcdRole::B => {
					sep_rgb[2] = tok.parse().unwrap_or(0.0);
					sep_float |= f.ty == PcdType::F;
				},
				PcdRole::A => {
					sep_a = tok
						.parse()
						.unwrap_or(if f.ty == PcdType::F { 1.0 } else { 255.0 });
					sep_float |= f.ty == PcdType::F;
				},
				PcdRole::Intensity => intensity = tok.parse().ok(),
				PcdRole::Pad | PcdRole::Other => {},
			}
		}

		acc.push_point(
			DVec3::new(x, y, z),
			Vec3::new(nx, ny, nz),
			packed,
			sep_rgb,
			sep_a,
			sep_float,
			intensity,
		);
	}

	if rows == 0 && header.num_points > 0 && input == Input::Complete {
		return Err(Error::Truncated);
	}
	if rows < header.num_points && input == Input::Complete {
		acc.skipped = acc.skipped.saturating_add(header.num_points - rows);
	}
	Ok(acc.finish())
}

/// Decodes a PCD ASCII packed `rgb`/`rgba` token (either float bits when
/// `TYPE F` or integer bits when `TYPE U`/`I`).
fn parse_pcd_packed_ascii(tok: &str, ty: PcdType) -> Option<u32> {
	match ty {
		PcdType::F => tok.parse::<f32>().ok().map(f32::to_bits),
		PcdType::U => tok
			.parse::<u32>()
			.ok()
			.or_else(|| tok.parse::<f32>().ok().map(f32::to_bits)),
		PcdType::I => tok
			.parse::<i32>()
			.ok()
			.map(|v| v as u32)
			.or_else(|| tok.parse::<u32>().ok())
			.or_else(|| tok.parse::<f32>().ok().map(f32::to_bits)),
	}
}

/// Reads a row-major `DATA binary` PCD body.
fn parse_pcd_binary(header: &PcdHeader, payload: &[u8], input: Input) -> Result<Mesh, Error> {
	let avail = payload.len() / header.stride;
	let count = header.num_points.min(avail);
	if count == 0 && header.num_points > 0 {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Truncated)
		};
	}

	let mut acc = PcdAccum::new(header, count);
	if count < header.num_points && input == Input::Complete {
		acc.skipped = acc.skipped.saturating_add(header.num_points - count);
	}

	for i in 0..count {
		let row = &payload[i * header.stride..(i + 1) * header.stride];
		read_pcd_point_bytes(header, &mut acc, |f| row.get(f.byte_offset..f.byte_offset + f.size));
	}
	Ok(acc.finish())
}

/// Reads a `DATA binary_compressed` PCD body (LZF + column-major layout).
fn parse_pcd_compressed(header: &PcdHeader, payload: &[u8], input: Input) -> Result<Mesh, Error> {
	if payload.len() < 8 {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Truncated)
		};
	}
	let compressed_size =
		u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
	let uncompressed_size =
		u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
	if compressed_size > payload.len() - 8 {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Truncated)
		};
	}
	if uncompressed_size > MAX_DECOMPRESSED_BYTES {
		return Err(Error::Malformed(format!(
			"PCD binary_compressed buffer {uncompressed_size} bytes exceeds limit"
		)));
	}

	let decompressed = lzf_decompress(&payload[8..8 + compressed_size], uncompressed_size)?;

	// PCL stores `binary_compressed` column-major (all values of field 0, then
	// all values of field 1, ...). Some writers omit `_` padding fields in the
	// compressed stream while others include them; detect which layout matches.
	let non_pad_stride: usize = header
		.fields
		.iter()
		.filter(|f| f.role != PcdRole::Pad)
		.map(|f| f.size * f.count)
		.sum();
	let skip_pad = header.num_points.checked_mul(header.stride) != Some(decompressed.len())
		&& header.num_points.checked_mul(non_pad_stride) == Some(decompressed.len());
	let effective_stride = if skip_pad {
		non_pad_stride
	} else {
		header.stride
	};
	if effective_stride == 0 {
		return Err(Error::Malformed("PCD binary_compressed has empty stride".to_owned()));
	}
	let count = header.num_points.min(decompressed.len() / effective_stride);
	if count == 0 && header.num_points > 0 {
		return Err(Error::Truncated);
	}

	let mut field_bases = Vec::with_capacity(header.fields.len());
	let mut cursor = 0usize;
	for f in &header.fields {
		if skip_pad && f.role == PcdRole::Pad {
			field_bases.push(None);
		} else {
			field_bases.push(Some(cursor));
			cursor = cursor.saturating_add(count.saturating_mul(f.size * f.count));
		}
	}

	let mut acc = PcdAccum::new(header, count);
	if count < header.num_points && input == Input::Complete {
		acc.skipped = acc.skipped.saturating_add(header.num_points - count);
	}

	for i in 0..count {
		let mut x = f64::NAN;
		let mut y = f64::NAN;
		let mut z = f64::NAN;
		let mut nx = 0.0_f32;
		let mut ny = 0.0_f32;
		let mut nz = 0.0_f32;
		let mut packed: Option<(u32, bool)> = None;
		let mut sep_rgb = [0.0_f64; 3];
		let mut sep_a = 1.0_f64;
		let mut sep_float = false;
		let mut intensity: Option<f64> = None;

		for (fi, f) in header.fields.iter().enumerate() {
			let Some(base) = field_bases[fi] else {
				continue;
			};
			let elem_stride = f.size * f.count;
			let start = base + i * elem_stride;
			let Some(slice) = decompressed.get(start..start + f.size) else {
				continue;
			};
			apply_pcd_field_bytes(
				f,
				slice,
				&mut x,
				&mut y,
				&mut z,
				&mut nx,
				&mut ny,
				&mut nz,
				&mut packed,
				&mut sep_rgb,
				&mut sep_a,
				&mut sep_float,
				&mut intensity,
			);
		}
		acc.push_point(
			DVec3::new(x, y, z),
			Vec3::new(nx, ny, nz),
			packed,
			sep_rgb,
			sep_a,
			sep_float,
			intensity,
		);
	}

	Ok(acc.finish())
}

/// Decodes one row-major binary PCD point using `slice_of` to extract each
/// field's first scalar bytes.
fn read_pcd_point_bytes<'a>(
	header: &PcdHeader,
	acc: &mut PcdAccum,
	slice_of: impl Fn(&PcdField) -> Option<&'a [u8]>,
) {
	let mut x = f64::NAN;
	let mut y = f64::NAN;
	let mut z = f64::NAN;
	let mut nx = 0.0_f32;
	let mut ny = 0.0_f32;
	let mut nz = 0.0_f32;
	let mut packed: Option<(u32, bool)> = None;
	let mut sep_rgb = [0.0_f64; 3];
	let mut sep_a = 1.0_f64;
	let mut sep_float = false;
	let mut intensity: Option<f64> = None;

	for f in &header.fields {
		let Some(slice) = slice_of(f) else {
			continue;
		};
		apply_pcd_field_bytes(
			f,
			slice,
			&mut x,
			&mut y,
			&mut z,
			&mut nx,
			&mut ny,
			&mut nz,
			&mut packed,
			&mut sep_rgb,
			&mut sep_a,
			&mut sep_float,
			&mut intensity,
		);
	}

	acc.push_point(
		DVec3::new(x, y, z),
		Vec3::new(nx, ny, nz),
		packed,
		sep_rgb,
		sep_a,
		sep_float,
		intensity,
	);
}

fn apply_pcd_field_bytes(
	f: &PcdField,
	slice: &[u8],
	x: &mut f64,
	y: &mut f64,
	z: &mut f64,
	nx: &mut f32,
	ny: &mut f32,
	nz: &mut f32,
	packed: &mut Option<(u32, bool)>,
	sep_rgb: &mut [f64; 3],
	sep_a: &mut f64,
	sep_float: &mut bool,
	intensity: &mut Option<f64>,
) {
	match f.role {
		PcdRole::X => *x = read_pcd_scalar(slice, f.ty),
		PcdRole::Y => *y = read_pcd_scalar(slice, f.ty),
		PcdRole::Z => *z = read_pcd_scalar(slice, f.ty),
		PcdRole::Nx => *nx = read_pcd_scalar(slice, f.ty) as f32,
		PcdRole::Ny => *ny = read_pcd_scalar(slice, f.ty) as f32,
		PcdRole::Nz => *nz = read_pcd_scalar(slice, f.ty) as f32,
		PcdRole::Rgb | PcdRole::Rgba => {
			if let Some(&bytes) = slice.first_chunk::<4>() {
				*packed = Some((u32::from_le_bytes(bytes), f.role == PcdRole::Rgba));
			}
		},
		PcdRole::R => {
			sep_rgb[0] = read_pcd_scalar(slice, f.ty);
			*sep_float |= f.ty == PcdType::F;
		},
		PcdRole::G => {
			sep_rgb[1] = read_pcd_scalar(slice, f.ty);
			*sep_float |= f.ty == PcdType::F;
		},
		PcdRole::B => {
			sep_rgb[2] = read_pcd_scalar(slice, f.ty);
			*sep_float |= f.ty == PcdType::F;
		},
		PcdRole::A => {
			*sep_a = read_pcd_scalar(slice, f.ty);
			*sep_float |= f.ty == PcdType::F;
		},
		PcdRole::Intensity => *intensity = Some(read_pcd_scalar(slice, f.ty)),
		PcdRole::Pad | PcdRole::Other => {},
	}
}

/// Reads one little-endian PCD scalar from `slice` as `f64`.
fn read_pcd_scalar(slice: &[u8], ty: PcdType) -> f64 {
	match (ty, slice.len()) {
		(PcdType::I, 1) => slice[0].cast_signed() as f64,
		(PcdType::U, 1) => f64::from(slice[0]),
		(PcdType::I, 2) => f64::from(i16::from_le_bytes([slice[0], slice[1]])),
		(PcdType::U, 2) => f64::from(u16::from_le_bytes([slice[0], slice[1]])),
		(PcdType::I, 4) => f64::from(i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])),
		(PcdType::U, 4) => f64::from(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])),
		(PcdType::F, 4) => f64::from(f32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]])),
		(PcdType::I, 8) => i64::from_le_bytes(*slice.first_chunk::<8>().unwrap_or(&[0; 8])) as f64,
		(PcdType::U, 8) => u64::from_le_bytes(*slice.first_chunk::<8>().unwrap_or(&[0; 8])) as f64,
		(PcdType::F, 8) => f64::from_le_bytes(*slice.first_chunk::<8>().unwrap_or(&[0; 8])),
		_ => f64::NAN,
	}
}

/// Collects decoded PCD points across ASCII, binary, and compressed decoders.
struct PcdAccum {
	has_normals:   bool,
	has_packed:    bool,
	has_sep_rgb:   bool,
	has_sep_alpha: bool,
	has_intensity: bool,
	any_alpha_nz:  bool,
	raw_pos:       Vec<DVec3>,
	normals:       Vec<Vec3>,
	colors:        Vec<Rgba8>,
	intensities:   Vec<Option<f64>>,
	skipped:       usize,
}

impl PcdAccum {
	fn new(header: &PcdHeader, cap: usize) -> Self {
		let has_role = |r: PcdRole| header.fields.iter().any(|f| f.role == r);
		let has_normals = has_role(PcdRole::Nx) && has_role(PcdRole::Ny) && has_role(PcdRole::Nz);
		let has_packed = has_role(PcdRole::Rgb) || has_role(PcdRole::Rgba);
		let has_sep_rgb = has_role(PcdRole::R) && has_role(PcdRole::G) && has_role(PcdRole::B);
		let has_sep_alpha = has_role(PcdRole::A);
		let has_intensity = has_role(PcdRole::Intensity);
		Self {
			has_normals,
			has_packed,
			has_sep_rgb,
			has_sep_alpha,
			has_intensity,
			any_alpha_nz: false,
			raw_pos: Vec::with_capacity(cap),
			normals: if has_normals {
				Vec::with_capacity(cap)
			} else {
				Vec::new()
			},
			colors: if has_packed || has_sep_rgb {
				Vec::with_capacity(cap)
			} else {
				Vec::new()
			},
			intensities: if !has_packed && !has_sep_rgb && has_intensity {
				Vec::with_capacity(cap)
			} else {
				Vec::new()
			},
			skipped: 0,
		}
	}

	fn push_point(
		&mut self,
		pos: DVec3,
		norm: Vec3,
		packed: Option<(u32, bool)>,
		sep_rgb: [f64; 3],
		sep_a: f64,
		sep_float: bool,
		intensity: Option<f64>,
	) {
		if !pos.is_finite() {
			self.skipped += 1;
			return;
		}
		self.raw_pos.push(pos);
		if self.has_normals {
			self.normals.push(if norm.is_finite() {
				unit(norm)
			} else {
				Vec3::ZERO
			});
		}
		if self.has_packed {
			let c = if let Some((bits, has_alpha)) = packed {
				let r = ((bits >> 16) & 0xff) as u8;
				let g = ((bits >> 8) & 0xff) as u8;
				let b = (bits & 0xff) as u8;
				let a = if has_alpha {
					((bits >> 24) & 0xff) as u8
				} else {
					255
				};
				if a != 0 {
					self.any_alpha_nz = true;
				}
				Rgba8([r, g, b, a])
			} else {
				self.any_alpha_nz = true;
				Rgba8([255; 4])
			};
			self.colors.push(c);
		} else if self.has_sep_rgb {
			let conv = |v: f64| -> u8 {
				if sep_float {
					(v.clamp(0.0, 1.0) * 255.0).round() as u8
				} else if v > 255.0 {
					byte16(v)
				} else {
					v.clamp(0.0, 255.0).round() as u8
				}
			};
			let a = if self.has_sep_alpha { conv(sep_a) } else { 255 };
			if a != 0 {
				self.any_alpha_nz = true;
			}
			self
				.colors
				.push(Rgba8([conv(sep_rgb[0]), conv(sep_rgb[1]), conv(sep_rgb[2]), a]));
		} else if self.has_intensity {
			self.intensities.push(intensity);
		}
	}

	fn finish(mut self) -> Mesh {
		let (positions, origin) = rebase_positions(&self.raw_pos, false);
		let colors = if !self.colors.is_empty() {
			// Many PCL writers leave the alpha byte 0 in `rgba` fields; force
			// opaque alpha when every sample has alpha 0.
			if !self.any_alpha_nz {
				for c in &mut self.colors {
					c.0[3] = 255;
				}
			}
			Some(self.colors)
		} else if !self.intensities.is_empty() {
			intensities_to_colors(&self.intensities)
		} else {
			None
		};
		finish_cloud(positions, self.normals, colors, origin, self.skipped)
	}
}

/// Pure-Rust LZF decompressor (matching liblzf / PCL `lzfDecompress`).
///
/// Every input and output index is strictly bounds-checked so corrupt or
/// truncated streams return [`Error::Malformed`] / [`Error::Truncated`]
/// without ever panicking.
fn lzf_decompress(input: &[u8], expected_len: usize) -> Result<Vec<u8>, Error> {
	let mut out = vec![0u8; expected_len];
	let mut ip = 0usize;
	let mut op = 0usize;

	while ip < input.len() {
		let ctrl = input[ip];
		ip += 1;

		if ctrl < 32 {
			// Literal run of `ctrl + 1` bytes.
			let len = usize::from(ctrl) + 1;
			if ip.checked_add(len).is_none_or(|end| end > input.len()) {
				return Err(Error::Truncated);
			}
			if op.checked_add(len).is_none_or(|end| end > out.len()) {
				return Err(Error::Malformed("LZF literal overflows output buffer".to_owned()));
			}
			out[op..op + len].copy_from_slice(&input[ip..ip + len]);
			ip += len;
			op += len;
		} else {
			// Back-reference: length in top 3 bits (+2), offset in low 5 bits +
			// next byte (+1).
			let mut len = usize::from(ctrl >> 5);
			let mut offset = usize::from(ctrl & 0x1f) << 8;
			if len == 7 {
				if ip >= input.len() {
					return Err(Error::Truncated);
				}
				len += usize::from(input[ip]);
				ip += 1;
			}
			if ip >= input.len() {
				return Err(Error::Truncated);
			}
			offset += usize::from(input[ip]) + 1;
			ip += 1;
			len += 2;

			if offset > op {
				return Err(Error::Malformed("LZF back-reference before output start".to_owned()));
			}
			if op.checked_add(len).is_none_or(|end| end > out.len()) {
				return Err(Error::Malformed("LZF back-reference overflows output buffer".to_owned()));
			}
			for src in (op - offset..).take(len) {
				out[op] = out[src];
				op += 1;
			}
		}
	}

	out.truncate(op);
	Ok(out)
}

// ---------------------------------------------------------------------------
// LAS 1.0–1.4
// ---------------------------------------------------------------------------

/// Minimum public header block size for LAS 1.0–1.2.
const LAS_HEADER_MIN: usize = 227;
/// Public header block size for LAS 1.4.
const LAS_HEADER_14: usize = 375;

/// Minimum point record byte length for LAS point data record formats 0..=10.
const fn las_min_record_len(format: u8) -> Option<usize> {
	Some(match format {
		0 => 20,
		1 => 28,
		2 => 26,
		3 => 34,
		4 => 57,
		5 => 63,
		6 => 30,
		7 => 36,
		8 => 38,
		9 => 59,
		10 => 67,
		_ => return None,
	})
}

/// Byte offset of `(R: u16, G: u16, B: u16)` inside a LAS point record, when
/// the format carries RGB colors.
const fn las_rgb_offset(format: u8) -> Option<usize> {
	match format {
		2 => Some(20),
		3 | 5 => Some(28),
		7 | 8 | 10 => Some(30),
		_ => None,
	}
}

/// Parses an ASPRS LAS 1.0–1.4 binary `LiDAR` point cloud (`LASF`).
pub fn parse_las(bytes: &[u8], input: Input) -> Result<Mesh, Error> {
	if bytes.len() < 4 {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Truncated)
		};
	}
	if &bytes[..4] != b"LASF" {
		return Err(Error::Malformed("missing LASF file signature".to_owned()));
	}
	if bytes.len() < LAS_HEADER_MIN {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Truncated)
		};
	}

	let ver_major = bytes[24];
	let ver_minor = bytes[25];
	if ver_major != 1 || ver_minor > 4 {
		return Err(Error::Unsupported(format!("LAS {ver_major}.{ver_minor}")));
	}

	let header_size = usize::from(read_u16_le(bytes, 94));
	if header_size < LAS_HEADER_MIN {
		return Err(Error::Malformed(format!("invalid LAS header size {header_size}")));
	}
	let point_offset = read_u32_le(bytes, 96) as usize;
	let raw_format = bytes[104];
	// Bit 7 (0x80) or bit 6 (0x40) marks LASzip (LAZ) compressed point records.
	if raw_format & 0xc0 != 0 {
		return Err(Error::Unsupported("LAZ compressed point data".to_owned()));
	}
	let Some(min_rec_len) = las_min_record_len(raw_format) else {
		return Err(Error::Unsupported(format!("LAS point format {raw_format}")));
	};

	let record_len = usize::from(read_u16_le(bytes, 105));
	if record_len < min_rec_len {
		return Err(Error::Malformed(format!(
			"LAS point record length {record_len} smaller than format {raw_format} minimum \
			 {min_rec_len}"
		)));
	}

	let legacy_count = u64::from(read_u32_le(bytes, 107));
	let scale = [read_f64_le(bytes, 131), read_f64_le(bytes, 139), read_f64_le(bytes, 147)];
	let offset = [read_f64_le(bytes, 155), read_f64_le(bytes, 163), read_f64_le(bytes, 171)];
	if !scale.iter().all(|v| v.is_finite()) || !offset.iter().all(|v| v.is_finite()) {
		return Err(Error::Malformed("LAS scale or offset is not finite".to_owned()));
	}

	let total_points = if ver_minor >= 4 && header_size >= LAS_HEADER_14 {
		if bytes.len() < LAS_HEADER_14 {
			return if input == Input::Partial {
				Ok(Mesh::default())
			} else {
				Err(Error::Truncated)
			};
		}
		let ext_count = read_u64_le(bytes, 247);
		if ext_count > 0 {
			ext_count
		} else {
			legacy_count
		}
	} else {
		legacy_count
	};

	if total_points > MAX_POINTS as u64 {
		return Err(Error::Malformed(format!("LAS point count {total_points} exceeds limit")));
	}
	let declared = total_points as usize;

	if point_offset < header_size {
		return Err(Error::Malformed(format!(
			"LAS point data offset {point_offset} precedes header end {header_size}"
		)));
	}
	if point_offset > bytes.len() {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Truncated)
		};
	}

	let data = &bytes[point_offset..];
	let avail = data.len() / record_len;
	let count = declared.min(avail);
	if count == 0 && declared > 0 {
		return if input == Input::Partial {
			Ok(Mesh::default())
		} else {
			Err(Error::Truncated)
		};
	}

	let mut skipped = if input == Input::Complete {
		declared - count
	} else {
		0
	};
	let rgb_off = las_rgb_offset(raw_format);

	let mut raw_pos: Vec<DVec3> = Vec::with_capacity(count);
	let mut raw_rgb: Vec<[u16; 3]> = if rgb_off.is_some() {
		Vec::with_capacity(count)
	} else {
		Vec::new()
	};
	let mut raw_intensity: Vec<u16> = Vec::with_capacity(count);
	let mut max_rgb = 0u16;
	let mut max_intensity = 0u16;

	for i in 0..count {
		let rec = &data[i * record_len..(i + 1) * record_len];
		let x = f64::from(read_i32_le(rec, 0)) * scale[0] + offset[0];
		let y = f64::from(read_i32_le(rec, 4)) * scale[1] + offset[1];
		let z = f64::from(read_i32_le(rec, 8)) * scale[2] + offset[2];
		let p = DVec3::new(x, y, z);
		if !p.is_finite() {
			skipped += 1;
			continue;
		}
		raw_pos.push(p);

		let inten = read_u16_le(rec, 12);
		max_intensity = max_intensity.max(inten);
		raw_intensity.push(inten);

		if let Some(off) = rgb_off {
			let r = read_u16_le(rec, off);
			let g = read_u16_le(rec, off + 2);
			let b = read_u16_le(rec, off + 4);
			max_rgb = max_rgb.max(r).max(g).max(b);
			raw_rgb.push([r, g, b]);
		}
	}

	// Center LAS coordinates around their bounding-box midpoint so large UTM
	// coordinates keep full `f32` precision with zero jitter.
	let (positions, origin) = rebase_positions(&raw_pos, true);

	let colors = if rgb_off.is_some() && max_rgb > 0 {
		let shift_16 = max_rgb > 255;
		Some(
			raw_rgb
				.into_iter()
				.map(|[r, g, b]| {
					if shift_16 {
						Rgba8([(r >> 8) as u8, (g >> 8) as u8, (b >> 8) as u8, 255])
					} else {
						Rgba8([r as u8, g as u8, b as u8, 255])
					}
				})
				.collect(),
		)
	} else if max_intensity > 0 {
		Some(
			raw_intensity
				.into_iter()
				.map(|inten| {
					let v = if max_intensity <= 255 {
						inten as u8
					} else {
						((u32::from(inten) * 255) / u32::from(max_intensity)) as u8
					};
					Rgba8([v, v, v, 255])
				})
				.collect(),
		)
	} else {
		None
	};

	Ok(finish_cloud(positions, Vec::new(), colors, origin, skipped))
}

const fn read_u16_le(b: &[u8], at: usize) -> u16 {
	u16::from_le_bytes([b[at], b[at + 1]])
}

const fn read_i32_le(b: &[u8], at: usize) -> i32 {
	i32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

const fn read_u32_le(b: &[u8], at: usize) -> u32 {
	u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

const fn read_u64_le(b: &[u8], at: usize) -> u64 {
	u64::from_le_bytes([
		b[at],
		b[at + 1],
		b[at + 2],
		b[at + 3],
		b[at + 4],
		b[at + 5],
		b[at + 6],
		b[at + 7],
	])
}

const fn read_f64_le(b: &[u8], at: usize) -> f64 {
	f64::from_le_bytes([
		b[at],
		b[at + 1],
		b[at + 2],
		b[at + 3],
		b[at + 4],
		b[at + 5],
		b[at + 6],
		b[at + 7],
	])
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Files, Format, parse as parse_any};

	/// Minimal LZF compressor (literals + simple back-references) for round-trip
	/// testing `binary_compressed` PCD files.
	fn lzf_compress_test(src: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		let mut i = 0usize;
		while i < src.len() {
			// Check for a repeat match at offset 4 (common in column-major
			// floats).
			if i >= 4 && i + 4 <= src.len() && src[i..i + 4] == src[i - 4..i] {
				let mut len = 4usize;
				while len < 9 && i + len < src.len() && src[i + len] == src[i + len - 4] {
					len += 1;
				}
				// Backref: len - 2 in top 3 bits, offset - 1 = 3 in low byte.
				let ctrl = ((len - 2) as u8) << 5;
				out.push(ctrl);
				out.push(3);
				i += len;
			} else {
				let chunk = (src.len() - i).min(32);
				out.push((chunk - 1) as u8);
				out.extend_from_slice(&src[i..i + chunk]);
				i += chunk;
			}
		}
		out
	}

	/// Builds a synthetic LAS 1.2 or 1.4 binary file in memory.
	fn build_las(
		ver_minor: u8,
		point_format: u8,
		record_len: u16,
		scale: [f64; 3],
		offset: [f64; 3],
		records: &[Vec<u8>],
	) -> Vec<u8> {
		let header_size: u16 = if ver_minor >= 4 { 375 } else { 227 };
		let mut buf = vec![0u8; usize::from(header_size)];
		buf[0..4].copy_from_slice(b"LASF");
		buf[24] = 1;
		buf[25] = ver_minor;
		buf[94..96].copy_from_slice(&header_size.to_le_bytes());
		buf[96..100].copy_from_slice(&u32::from(header_size).to_le_bytes());
		buf[104] = point_format;
		buf[105..107].copy_from_slice(&record_len.to_le_bytes());
		if ver_minor >= 4 {
			buf[247..255].copy_from_slice(&(records.len() as u64).to_le_bytes());
		} else {
			buf[107..111].copy_from_slice(&(records.len() as u32).to_le_bytes());
		}
		for (i, s) in scale.iter().enumerate() {
			buf[131 + i * 8..139 + i * 8].copy_from_slice(&s.to_le_bytes());
		}
		for (i, o) in offset.iter().enumerate() {
			buf[155 + i * 8..163 + i * 8].copy_from_slice(&o.to_le_bytes());
		}
		for rec in records {
			buf.extend_from_slice(rec);
		}
		buf
	}

	#[test]
	fn xyz_and_pts_variants() {
		// Plain x y z
		let xyz = b"# comment\n0 0 0\n1 2 3\n";
		let mesh = parse_any(Format::Xyz, xyz, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 2);
		assert_eq!(mesh.parts[0].primitive, Primitive::Points);
		assert_eq!(mesh.positions[1], Vec3::new(1.0, 2.0, 3.0));

		// x y z intensity classification
		let classified = b"0 0 0 10 2\n1 0 0 20 6\n";
		let mesh = parse_any(Format::Xyz, classified, Input::Complete, &Files::default()).unwrap();
		let plain = b"0 0 0 10\n1 0 0 20\n";
		let intensity = parse_any(Format::Xyz, plain, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 2);
		assert!(mesh.colors.is_some());
		assert_eq!(mesh.colors, intensity.colors);

		// x y z r g b (0..255)
		let rgb255 = b"0 0 0 255 0 0\n1 0 0 0 128 255\n";
		let mesh = parse_any(Format::Xyz, rgb255, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.colors.as_ref().unwrap()[0], Rgba8([255, 0, 0, 255]));
		assert_eq!(mesh.colors.as_ref().unwrap()[1], Rgba8([0, 128, 255, 255]));

		// x y z r g b (0..1 floats)
		let rgb01 = b"0 0 0 1.0 0.5 0.0\n1 0 0 0.0 0.0 1.0\n";
		let mesh = parse_any(Format::Xyz, rgb01, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.colors.as_ref().unwrap()[0], Rgba8([255, 128, 0, 255]));
		assert_eq!(mesh.colors.as_ref().unwrap()[1], Rgba8([0, 0, 255, 255]));

		// Leica `.pts` with leading point count + `x y z intensity r g b`
		let pts = b"2\n// scan\n1.0 2.0 3.0 -500 200 100 50\n4.0 5.0 6.0 1000 10 20 30\n";
		let mesh = parse_any(Format::Xyz, pts, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 2);
		assert_eq!(mesh.colors.as_ref().unwrap()[0], Rgba8([200, 100, 50, 255]));
		assert_eq!(mesh.colors.as_ref().unwrap()[1], Rgba8([10, 20, 30, 255]));
	}

	#[test]
	fn pcd_ascii_binary_and_binary_compressed() {
		// ASCII PCD with packed float rgb + normals
		let rgb_f = f32::from_bits(0x00ff_8040);
		let ascii = format!(
			"# .PCD v0.7\nVERSION 0.7\nFIELDS x y z rgb normal_x normal_y normal_z\nSIZE 4 4 4 4 4 4 \
			 4\nTYPE F F F F F F F\nCOUNT 1 1 1 1 1 1 1\nWIDTH 2\nHEIGHT 1\nPOINTS 2\nDATA \
			 ascii\n1.0 2.0 3.0 {rgb_f} 0 0 1\nnan nan nan 0 0 0 0\n"
		);
		assert!(is_pcd_header(ascii.as_bytes()));
		let mesh =
			parse_any(Format::Pcd, ascii.as_bytes(), Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 1);
		assert_eq!(mesh.stats.skipped, 1);
		assert_eq!(mesh.positions[0], Vec3::new(1.0, 2.0, 3.0));
		assert_eq!(mesh.colors.as_ref().unwrap()[0], Rgba8([0xff, 0x80, 0x40, 255]));
		assert!((mesh.normals[0].z - 1.0).abs() < 1e-5);

		// Binary PCD with u32 rgb
		let mut bin = b"VERSION 0.7\nFIELDS x y z rgb\nSIZE 4 4 4 4\nTYPE F F F U\n\
		                WIDTH 2\nHEIGHT 1\nPOINTS 2\nDATA binary\n"
			.to_vec();
		for &(x, y, z, rgb) in
			&[(0.0f32, 1.0f32, 2.0f32, 0x00aa_bbccu32), (3.0, 4.0, 5.0, 0x0011_2233)]
		{
			bin.extend_from_slice(&x.to_le_bytes());
			bin.extend_from_slice(&y.to_le_bytes());
			bin.extend_from_slice(&z.to_le_bytes());
			bin.extend_from_slice(&rgb.to_le_bytes());
		}
		let mesh = parse_any(Format::Pcd, &bin, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 2);
		assert_eq!(mesh.colors.as_ref().unwrap()[0], Rgba8([0xaa, 0xbb, 0xcc, 255]));
		assert_eq!(mesh.colors.as_ref().unwrap()[1], Rgba8([0x11, 0x22, 0x33, 255]));

		// Binary compressed PCD (LZF + column-major)
		let xs = [1.0f32, 1.0, 2.0];
		let ys = [0.0f32, 5.0, 5.0];
		let zs = [3.0f32, 3.0, 3.0];
		let intens = [0.0f32, 0.5, 1.0];
		let mut raw = Vec::new();
		for v in xs {
			raw.extend_from_slice(&v.to_le_bytes());
		}
		for v in ys {
			raw.extend_from_slice(&v.to_le_bytes());
		}
		for v in zs {
			raw.extend_from_slice(&v.to_le_bytes());
		}
		for v in intens {
			raw.extend_from_slice(&v.to_le_bytes());
		}
		let compressed = lzf_compress_test(&raw);
		let mut pcd_c = b"VERSION 0.7\nFIELDS x y z intensity\nSIZE 4 4 4 4\nTYPE F F F F\n\
		                  WIDTH 3\nHEIGHT 1\nPOINTS 3\nDATA binary_compressed\n"
			.to_vec();
		pcd_c.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
		pcd_c.extend_from_slice(&(raw.len() as u32).to_le_bytes());
		pcd_c.extend_from_slice(&compressed);

		let mesh = parse_any(Format::Pcd, &pcd_c, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 3);
		assert_eq!(mesh.positions[2], Vec3::new(2.0, 5.0, 3.0));
		let cols = mesh.colors.as_ref().expect("intensity grayscale");
		assert_eq!(cols[0], Rgba8([0, 0, 0, 255]));
		assert_eq!(cols[2], Rgba8([255, 255, 255, 255]));
	}

	#[test]
	fn las_12_rgb_and_las_14_intensity_with_utm_centering() {
		// LAS 1.2 Format 2 (RGB 16-bit) with large UTM offset
		let mut r0 = vec![0u8; 26];
		r0[0..4].copy_from_slice(&0i32.to_le_bytes());
		r0[4..8].copy_from_slice(&0i32.to_le_bytes());
		r0[8..12].copy_from_slice(&0i32.to_le_bytes());
		r0[20..22].copy_from_slice(&65535u16.to_le_bytes());
		r0[22..24].copy_from_slice(&32768u16.to_le_bytes());
		r0[24..26].copy_from_slice(&0u16.to_le_bytes());

		let mut r1 = vec![0u8; 26];
		r1[0..4].copy_from_slice(&1000i32.to_le_bytes()); // +1.0 m at scale 0.001
		r1[4..8].copy_from_slice(&2000i32.to_le_bytes()); // +2.0 m
		r1[8..12].copy_from_slice(&3000i32.to_le_bytes()); // +3.0 m
		r1[20..22].copy_from_slice(&0u16.to_le_bytes());
		r1[22..24].copy_from_slice(&0u16.to_le_bytes());
		r1[24..26].copy_from_slice(&65535u16.to_le_bytes());

		let las12 =
			build_las(2, 2, 26, [0.001, 0.001, 0.001], [500_000.0, 4_500_000.0, 100.0], &[r0, r1]);
		let mesh = parse_any(Format::Las, &las12, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 2);
		assert_eq!(mesh.parts[0].primitive, Primitive::Points);
		// Centered at UTM midpoint so f32 delta is exact.
		assert!((mesh.origin.x - 500_000.5).abs() < 1e-6);
		let delta = mesh.positions[1] - mesh.positions[0];
		assert!((delta.x - 1.0).abs() < 1e-5);
		assert!((delta.y - 2.0).abs() < 1e-5);
		assert!((delta.z - 3.0).abs() < 1e-5);
		let cols = mesh.colors.as_ref().unwrap();
		assert_eq!(cols[0], Rgba8([255, 128, 0, 255]));
		assert_eq!(cols[1], Rgba8([0, 0, 255, 255]));

		// LAS 1.4 Format 6 (64-bit count, intensity grayscale fallback)
		let mut p0 = vec![0u8; 30];
		p0[12..14].copy_from_slice(&1000u16.to_le_bytes());
		let mut p1 = vec![0u8; 30];
		p1[0..4].copy_from_slice(&100i32.to_le_bytes());
		p1[12..14].copy_from_slice(&4000u16.to_le_bytes());
		let las14 = build_las(4, 6, 30, [0.01, 0.01, 0.01], [0.0, 0.0, 0.0], &[p0, p1]);
		let mesh = parse_any(Format::Las, &las14, Input::Complete, &Files::default()).unwrap();
		assert_eq!(mesh.stats.points, 2);
		let cols = mesh.colors.as_ref().unwrap();
		assert_eq!(cols[0].0[0], 63);
		assert_eq!(cols[1], Rgba8([255, 255, 255, 255]));
	}

	#[test]
	fn laz_and_corrupt_truncated_point_clouds() {
		// LAZ bit 0x80 rejected cleanly with Error::Unsupported.
		let laz = build_las(2, 0x82, 26, [0.01; 3], [0.0; 3], &[]);
		assert!(matches!(
			parse_any(Format::Las, &laz, Input::Complete, &Files::default()),
			Err(Error::Unsupported(_))
		));

		// Truncated / empty / corrupt LAS
		assert!(matches!(
			parse_any(Format::Las, b"", Input::Complete, &Files::default()),
			Err(Error::Truncated)
		));
		assert!(matches!(
			parse_any(Format::Las, b"LASFshort", Input::Complete, &Files::default()),
			Err(Error::Truncated)
		));
		assert!(matches!(
			parse_any(Format::Las, b"NOPE1234", Input::Complete, &Files::default()),
			Err(Error::Malformed(_))
		));

		// Truncated / empty / corrupt PCD
		assert!(matches!(
			parse_any(Format::Pcd, b"", Input::Complete, &Files::default()),
			Err(Error::Truncated)
		));
		assert!(matches!(
			parse_any(
				Format::Pcd,
				b"FIELDS x y z\nSIZE 4 4 4\nTYPE F F F\nPOINTS 5\nDATA binary\nshort",
				Input::Complete,
				&Files::default()
			),
			Err(Error::Truncated)
		));
		// Corrupt LZF back-reference before output start
		let mut bad_lzf =
			b"FIELDS x y z\nSIZE 4 4 4\nTYPE F F F\nPOINTS 1\nDATA binary_compressed\n".to_vec();
		bad_lzf.extend_from_slice(&2u32.to_le_bytes());
		bad_lzf.extend_from_slice(&12u32.to_le_bytes());
		bad_lzf.extend_from_slice(&[0x20, 0x05]); // backref at op == 0!
		assert!(matches!(
			parse_any(Format::Pcd, &bad_lzf, Input::Complete, &Files::default()),
			Err(Error::Malformed(_))
		));

		// Empty / corrupt XYZ
		assert!(matches!(
			parse_any(Format::Xyz, b"", Input::Complete, &Files::default()),
			Err(Error::Empty)
		));
		assert!(matches!(
			parse_any(Format::Xyz, b"not numbers here\n", Input::Complete, &Files::default()),
			Err(Error::Empty)
		));
	}
}
