//! PDF shading patterns (ISO 32000-1 §8.7.4): Types 1–7 (Function, Axial,
//! Radial, Free-Form Gouraud, Lattice-Form Gouraud, Coons Patch, and
//! Tensor-Product Patch).

use stencil_color::Rgba;
use stencil_math::{Affine2, Rect};

use crate::{
	color::ColorSpace,
	error::{PdfError, Result},
	function::PdfFunction,
	object::{Dict, Object, object_to_matrix, object_to_rect},
	xref::XRef,
};

/// Maximum vertices allowed in a decoded mesh shading.
const MAX_MESH_VERTICES: usize = 200_000;

/// Maximum patches decoded from a Type 6 or Type 7 mesh shading.
const MAX_MESH_PATCHES: usize = 4_096;

/// Tessellation grid subdivisions per edge for Coons and Tensor-Product patches
/// (`6 × 6` quads).
const PATCH_STEPS: usize = 6;

/// Maximum gradient stops emitted for Axial (Type 2) and Radial (Type 3)
/// shadings.
const MAX_GRADIENT_STOPS: usize = 64;

/// A 2D colored vertex in a tessellated mesh shading.
#[derive(Clone, Copy, Debug)]
pub struct ShadingVertex {
	/// Position in shading coordinate space `[x, y]`.
	pub pos:   [f32; 2],
	/// Straight-alpha sRGB color at this vertex.
	pub color: Rgba,
}

/// Geometry and color evaluation model of a parsed PDF shading.
#[derive(Clone, Debug)]
pub enum ShadingKind {
	/// Type 1: Function-based shading evaluating `function(x, y)` over `domain`.
	Function {
		/// Domain `[x_min, x_max, y_min, y_max]`.
		domain:      [f32; 4],
		/// Mapping from domain coordinates to target shading space.
		matrix:      Affine2,
		/// 2-input function producing color space components.
		function:    Box<PdfFunction>,
		/// Shading color space.
		color_space: Box<ColorSpace>,
	},
	/// Type 2: Axial (linear) gradient shading between `(x0, y0)` and `(x1,
	/// y1)`.
	Axial {
		/// Line endpoints `[x0, y0, x1, y1]`.
		coords: [f32; 4],
		/// Parametric domain `[t0, t1]`.
		domain: [f32; 2],
		/// Whether to extend beyond start (`[0]`) and end (`[1]`).
		extend: [bool; 2],
		/// Pre-sampled gradient color stops `(offset in 0..=1, color)`.
		stops:  Vec<(f32, Rgba)>,
	},
	/// Type 3: Radial (two-circle) gradient shading between `(x0, y0, r0)` and
	/// `(x1, y1, r1)`.
	Radial {
		/// Circle parameters `[x0, y0, r0, x1, y1, r1]`.
		coords: [f32; 6],
		/// Parametric domain `[t0, t1]`.
		domain: [f32; 2],
		/// Whether to extend beyond start circle (`[0]`) and end circle (`[1]`).
		extend: [bool; 2],
		/// Pre-sampled gradient color stops `(offset in 0..=1, color)`.
		stops:  Vec<(f32, Rgba)>,
	},
	/// Types 4, 5, 6, and 7: Gouraud-shaded triangle mesh (with Coons/Tensor
	/// patches tessellated).
	Mesh {
		/// Mesh vertices in shading space.
		vertices:  Vec<ShadingVertex>,
		/// Triangle index triples into `vertices`.
		triangles: Vec<[u32; 3]>,
	},
}

/// A parsed PDF shading dictionary (or Type 2 shading pattern wrapping one).
#[derive(Clone, Debug)]
pub struct Shading {
	/// Shading type-specific payload.
	pub kind:       ShadingKind,
	/// Optional clipping bounding box in shading space (`/BBox`).
	pub bbox:       Option<Rect>,
	/// Optional background fill color (`/Background`) used when invoked as a
	/// pattern.
	pub background: Option<Rgba>,
	/// Whether anti-aliasing was requested (`/AntiAlias`).
	pub antialias:  bool,
	/// Pattern transformation matrix (`/Matrix` from a wrapping Type 2 Pattern,
	/// or identity).
	pub matrix:     Affine2,
}

impl Shading {
	/// Parses either a Shading dictionary/stream directly or a Type 2 Pattern
	/// dictionary wrapping `/Shading` and `/Matrix`.
	pub fn parse(obj: &Object, resources: Option<&Dict>, xref: &XRef) -> Result<Self> {
		let initial_ref = obj.as_ref();
		let resolved = xref.resolve(obj)?;
		let dict = resolved
			.as_dict()
			.ok_or_else(|| PdfError::InvalidPdf("shading object must be a dict or stream".into()))?;

		// Unwrap a Type 2 Pattern dictionary if present.
		let (shading_resolved, shading_ref, pattern_matrix) =
			if dict.contains_key("Shading") || resolve_i64(dict, "PatternType", xref) == Some(2) {
				let pat_matrix = resolve_matrix(dict, "Matrix", xref).unwrap_or(Affine2::IDENTITY);
				let inner_obj = dict
					.get("Shading")
					.ok_or_else(|| PdfError::InvalidPdf("Type 2 pattern missing /Shading".into()))?;
				let inner_ref = inner_obj.as_ref();
				let inner_resolved = xref.resolve(inner_obj)?;
				(inner_resolved, inner_ref, pat_matrix)
			} else {
				(resolved, initial_ref, Affine2::IDENTITY)
			};

		let (sdict, sstream) = match shading_resolved.as_ref() {
			Object::Dict(d) => (d, None),
			Object::Stream(s) => (&s.dict, Some(s)),
			_ => return Err(PdfError::InvalidPdf("shading must be a dict or stream".into())),
		};

		let shading_type = resolve_i64(sdict, "ShadingType", xref)
			.ok_or_else(|| PdfError::InvalidPdf("shading missing /ShadingType".into()))?;
		let cs_obj = sdict
			.get("ColorSpace")
			.ok_or_else(|| PdfError::InvalidPdf("shading missing /ColorSpace".into()))?;
		let color_space = ColorSpace::parse(cs_obj, resources, xref)?;

		let bbox = resolve_rect(sdict, "BBox", xref);
		let background = resolve_f32_vec(sdict, "Background", xref)?
			.filter(|v| !v.is_empty())
			.map(|comps| color_space.to_rgba(&comps));
		let antialias = sdict
			.get("AntiAlias")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| o.as_bool())
			.unwrap_or(false);

		let kind = match shading_type {
			1 => parse_type1(sdict, color_space, xref)?,
			2 => parse_type2(sdict, &color_space, xref)?,
			3 => parse_type3(sdict, &color_space, xref)?,
			4..=7 => {
				let stream = sstream.ok_or_else(|| {
					PdfError::InvalidPdf(format!("ShadingType {shading_type} must be a stream"))
				})?;
				let bytes = xref.resolve_stream_bytes(stream, shading_ref)?;
				parse_mesh_shading(shading_type, sdict, &bytes, &color_space, xref)?
			},
			other => return Err(PdfError::InvalidPdf(format!("unsupported /ShadingType {other}"))),
		};

		Ok(Self { kind, bbox, background, antialias, matrix: pattern_matrix })
	}
}

fn parse_type1(dict: &Dict, color_space: ColorSpace, xref: &XRef) -> Result<ShadingKind> {
	let domain_vec = resolve_f32_vec(dict, "Domain", xref)?;
	let domain = match domain_vec.as_deref() {
		Some([x0, x1, y0, y1, ..]) => [*x0, *x1, *y0, *y1],
		_ => [0.0, 1.0, 0.0, 1.0],
	};
	let matrix = resolve_matrix(dict, "Matrix", xref).unwrap_or(Affine2::IDENTITY);
	let fn_obj = dict
		.get("Function")
		.ok_or_else(|| PdfError::InvalidPdf("Type 1 shading missing /Function".into()))?;
	let function = parse_shading_function(fn_obj, xref)?;
	Ok(ShadingKind::Function {
		domain,
		matrix,
		function: Box::new(function),
		color_space: Box::new(color_space),
	})
}

fn parse_type2(dict: &Dict, color_space: &ColorSpace, xref: &XRef) -> Result<ShadingKind> {
	let coords_vec = resolve_f32_vec(dict, "Coords", xref)?
		.ok_or_else(|| PdfError::InvalidPdf("Type 2 shading missing /Coords".into()))?;
	if coords_vec.len() < 4 {
		return Err(PdfError::InvalidPdf("Type 2 shading /Coords needs 4 values".into()));
	}
	let coords = [coords_vec[0], coords_vec[1], coords_vec[2], coords_vec[3]];
	let domain = resolve_domain_2(dict, xref)?;
	let extend = resolve_extend(dict, xref)?;
	let fn_obj = dict
		.get("Function")
		.ok_or_else(|| PdfError::InvalidPdf("Type 2 shading missing /Function".into()))?;
	let function = parse_shading_function(fn_obj, xref)?;
	let stops = sample_gradient_stops(domain, &function, color_space);
	Ok(ShadingKind::Axial { coords, domain, extend, stops })
}

fn parse_type3(dict: &Dict, color_space: &ColorSpace, xref: &XRef) -> Result<ShadingKind> {
	let coords_vec = resolve_f32_vec(dict, "Coords", xref)?
		.ok_or_else(|| PdfError::InvalidPdf("Type 3 shading missing /Coords".into()))?;
	if coords_vec.len() < 6 {
		return Err(PdfError::InvalidPdf("Type 3 shading /Coords needs 6 values".into()));
	}
	let coords =
		[coords_vec[0], coords_vec[1], coords_vec[2], coords_vec[3], coords_vec[4], coords_vec[5]];
	let domain = resolve_domain_2(dict, xref)?;
	let extend = resolve_extend(dict, xref)?;
	let fn_obj = dict
		.get("Function")
		.ok_or_else(|| PdfError::InvalidPdf("Type 3 shading missing /Function".into()))?;
	let function = parse_shading_function(fn_obj, xref)?;
	let stops = sample_gradient_stops(domain, &function, color_space);
	Ok(ShadingKind::Radial { coords, domain, extend, stops })
}

fn parse_shading_function(obj: &Object, xref: &XRef) -> Result<PdfFunction> {
	let resolved = xref.resolve(obj)?;
	if let Object::Array(arr) = resolved.as_ref() {
		PdfFunction::parse_array(arr, xref)
	} else {
		PdfFunction::parse(obj, xref)
	}
}

/// Adaptively samples a 1D shading function over `domain` into normalized
/// `(0..=1, Rgba)` stops.
fn sample_gradient_stops(
	domain: [f32; 2],
	function: &PdfFunction,
	color_space: &ColorSpace,
) -> Vec<(f32, Rgba)> {
	let eval_at = |s: f32| -> Rgba {
		let t = domain[0] + s * (domain[1] - domain[0]);
		let comps = function.eval(&[t]);
		color_space.to_rgba(&comps)
	};

	// Start with 16 uniform base intervals so periodic or symmetric curves are
	// not missed.
	const BASE_SEGS: usize = 16;
	let mut raw: Vec<(f32, Rgba)> = Vec::with_capacity(MAX_GRADIENT_STOPS);
	let mut prev_s = 0.0f32;
	let mut prev_c = eval_at(0.0);
	raw.push((prev_s, prev_c));

	for i in 1..=BASE_SEGS {
		let next_s = (i as f32) / (BASE_SEGS as f32);
		let next_c = eval_at(next_s);
		subdivide_stop_interval(prev_s, prev_c, next_s, next_c, 0, &eval_at, &mut raw);
		raw.push((next_s, next_c));
		prev_s = next_s;
		prev_c = next_c;
	}

	// Prune redundant collinear interior stops so linear gradients stay compact.
	let mut simplified = Vec::with_capacity(raw.len());
	simplified.push(raw[0]);
	for i in 1..raw.len() - 1 {
		let (s_prev, c_prev) = *simplified.last().unwrap();
		let (s_cur, c_cur) = raw[i];
		let (s_next, c_next) = raw[i + 1];
		let span = s_next - s_prev;
		if span <= f32::EPSILON {
			continue;
		}
		let alpha = (s_cur - s_prev) / span;
		let interp = lerp_rgba(c_prev, c_next, alpha);
		if color_diff(c_cur, interp) > 0.0015 {
			simplified.push((s_cur, c_cur));
		}
	}
	simplified.push(*raw.last().unwrap());

	// Cap to MAX_GRADIENT_STOPS if a highly oscillatory function produced more.
	if simplified.len() > MAX_GRADIENT_STOPS {
		let last_idx = simplified.len() - 1;
		let mut downsampled = Vec::with_capacity(MAX_GRADIENT_STOPS);
		for i in 0..MAX_GRADIENT_STOPS {
			let idx = i * last_idx / (MAX_GRADIENT_STOPS - 1);
			downsampled.push(simplified[idx]);
		}
		return downsampled;
	}
	simplified
}

fn subdivide_stop_interval(
	s0: f32,
	c0: Rgba,
	s1: f32,
	c1: Rgba,
	depth: u32,
	eval_at: &impl Fn(f32) -> Rgba,
	out: &mut Vec<(f32, Rgba)>,
) {
	if depth >= 3 || out.len() >= MAX_GRADIENT_STOPS * 2 {
		return;
	}
	let sm = f32::midpoint(s0, s1);
	let cm = eval_at(sm);
	let linear_mid = lerp_rgba(c0, c1, 0.5);
	if color_diff(cm, linear_mid) > 0.004 {
		subdivide_stop_interval(s0, c0, sm, cm, depth + 1, eval_at, out);
		out.push((sm, cm));
		subdivide_stop_interval(sm, cm, s1, c1, depth + 1, eval_at, out);
	}
}

fn lerp_rgba(a: Rgba, b: Rgba, t: f32) -> Rgba {
	Rgba::new(
		a.r() + (b.r() - a.r()) * t,
		a.g() + (b.g() - a.g()) * t,
		a.b() + (b.b() - a.b()) * t,
		a.a() + (b.a() - a.a()) * t,
	)
}

fn color_diff(a: Rgba, b: Rgba) -> f32 {
	(a.r() - b.r())
		.abs()
		.max((a.g() - b.g()).abs())
		.max((a.b() - b.b()).abs())
		.max((a.a() - b.a()).abs())
}

// ---------------------------------------------------------------------------
// Mesh shadings: Types 4, 5, 6, and 7 (ISO 32000-1 §8.7.4.5.6–9)
// ---------------------------------------------------------------------------

struct MeshSpec<'a> {
	bits_per_coord: u32,
	bits_per_comp:  u32,
	bits_per_flag:  u32,
	decode:         Vec<(f32, f32)>,
	comp_count:     usize,
	color_space:    &'a ColorSpace,
	function:       Option<PdfFunction>,
}

impl MeshSpec<'_> {
	fn eval_color(&self, comps: &[f32]) -> Rgba {
		if let Some(func) = &self.function {
			let mapped = func.eval(comps);
			self.color_space.to_rgba(&mapped)
		} else {
			self.color_space.to_rgba(comps)
		}
	}
}

fn parse_mesh_shading(
	shading_type: i64,
	dict: &Dict,
	bytes: &[u8],
	color_space: &ColorSpace,
	xref: &XRef,
) -> Result<ShadingKind> {
	let bpc_coord = resolve_i64(dict, "BitsPerCoordinate", xref)
		.ok_or_else(|| PdfError::InvalidPdf("mesh shading missing /BitsPerCoordinate".into()))?;
	if !matches!(bpc_coord, 1 | 2 | 4 | 8 | 12 | 16 | 24 | 32) {
		return Err(PdfError::InvalidPdf(format!("invalid /BitsPerCoordinate {bpc_coord}")));
	}
	let bpc_comp = resolve_i64(dict, "BitsPerComponent", xref)
		.ok_or_else(|| PdfError::InvalidPdf("mesh shading missing /BitsPerComponent".into()))?;
	if !matches!(bpc_comp, 1 | 2 | 4 | 8 | 12 | 16) {
		return Err(PdfError::InvalidPdf(format!("invalid /BitsPerComponent {bpc_comp}")));
	}
	let bits_per_flag = if shading_type == 5 {
		0
	} else {
		let f = resolve_i64(dict, "BitsPerFlag", xref)
			.ok_or_else(|| PdfError::InvalidPdf("mesh shading missing /BitsPerFlag".into()))?;
		if !(1..=8).contains(&f) {
			return Err(PdfError::InvalidPdf(format!("invalid /BitsPerFlag {f}")));
		}
		f as u32
	};

	let function = if let Some(fn_obj) = dict.get("Function") {
		Some(parse_shading_function(fn_obj, xref)?)
	} else {
		None
	};
	let comp_count = if function.is_some() {
		1
	} else {
		color_space.num_components().max(1)
	};

	let decode_vals = resolve_f32_vec(dict, "Decode", xref)?
		.ok_or_else(|| PdfError::InvalidPdf("mesh shading missing /Decode".into()))?;
	let decode: Vec<(f32, f32)> = decode_vals
		.as_chunks::<2>()
		.0
		.iter()
		.map(|c| (c[0], c[1]))
		.collect();
	if decode.len() < 2 + comp_count {
		return Err(PdfError::InvalidPdf("mesh shading /Decode array too short".into()));
	}

	let spec = MeshSpec {
		bits_per_coord: bpc_coord as u32,
		bits_per_comp: bpc_comp as u32,
		bits_per_flag,
		decode,
		comp_count,
		color_space,
		function,
	};

	let (vertices, triangles) = match shading_type {
		4 => decode_type4_mesh(bytes, &spec),
		5 => {
			let vpr = resolve_i64(dict, "VerticesPerRow", xref)
				.and_then(|v| usize::try_from(v).ok())
				.filter(|&v| v >= 2)
				.ok_or_else(|| PdfError::InvalidPdf("Type 5 shading invalid /VerticesPerRow".into()))?;
			decode_type5_mesh(bytes, &spec, vpr)
		},
		6 => decode_type6_mesh(bytes, &spec),
		7 => decode_type7_mesh(bytes, &spec),
		_ => (Vec::new(), Vec::new()),
	};

	Ok(ShadingKind::Mesh { vertices, triangles })
}

struct MeshBitReader<'a> {
	data:     &'a [u8],
	byte_pos: usize,
	buf:      u64,
	bits:     u32,
}

impl<'a> MeshBitReader<'a> {
	const fn new(data: &'a [u8]) -> Self {
		Self { data, byte_pos: 0, buf: 0, bits: 0 }
	}

	fn read_bits(&mut self, count: u32) -> Option<u64> {
		if count == 0 {
			return Some(0);
		}
		while self.bits < count {
			let &b = self.data.get(self.byte_pos)?;
			self.byte_pos += 1;
			self.buf = (self.buf << 8) | u64::from(b);
			self.bits += 8;
		}
		self.bits -= count;
		let mask = if count == 64 {
			u64::MAX
		} else {
			(1u64 << count) - 1
		};
		Some((self.buf >> self.bits) & mask)
	}

	fn read_coord(&mut self, spec: &MeshSpec<'_>) -> Option<[f32; 2]> {
		let max_c = ((1u64 << spec.bits_per_coord) - 1) as f64;
		let rx = self.read_bits(spec.bits_per_coord)?;
		let ry = self.read_bits(spec.bits_per_coord)?;
		let (xmin, xmax) = spec.decode[0];
		let (ymin, ymax) = spec.decode[1];
		let x = f64::from(xmin) + (rx as f64) * f64::from(xmax - xmin) / max_c;
		let y = f64::from(ymin) + (ry as f64) * f64::from(ymax - ymin) / max_c;
		Some([x as f32, y as f32])
	}

	fn read_color_comps(&mut self, spec: &MeshSpec<'_>) -> Option<Vec<f32>> {
		let max_v = ((1u64 << spec.bits_per_comp) - 1) as f64;
		let mut comps = Vec::with_capacity(spec.comp_count);
		for i in 0..spec.comp_count {
			let raw = self.read_bits(spec.bits_per_comp)?;
			let (cmin, cmax) = spec.decode[2 + i];
			let v = f64::from(cmin) + (raw as f64) * f64::from(cmax - cmin) / max_v;
			comps.push(v as f32);
		}
		Some(comps)
	}

	fn read_vertex(&mut self, spec: &MeshSpec<'_>) -> Option<ShadingVertex> {
		let pos = self.read_coord(spec)?;
		let comps = self.read_color_comps(spec)?;
		Some(ShadingVertex { pos, color: spec.eval_color(&comps) })
	}
}

/// Decodes a Type 4 Free-Form Gouraud-Shaded Triangle Mesh (ISO 32000-1
/// §8.7.4.5.6).
fn decode_type4_mesh(bytes: &[u8], spec: &MeshSpec<'_>) -> (Vec<ShadingVertex>, Vec<[u32; 3]>) {
	let mut reader = MeshBitReader::new(bytes);
	let mut vertices = Vec::new();
	let mut triangles = Vec::new();
	let mut last_tri: Option<[u32; 3]> = None;

	while vertices.len() < MAX_MESH_VERTICES {
		let Some(flag) = reader.read_bits(spec.bits_per_flag) else {
			break;
		};
		match flag {
			0 => {
				let Some(v0) = reader.read_vertex(spec) else {
					break;
				};
				// Subsequent two vertices of a free triangle also carry flag fields
				// in the stream.
				if reader.read_bits(spec.bits_per_flag).is_none() {
					break;
				}
				let Some(v1) = reader.read_vertex(spec) else {
					break;
				};
				if reader.read_bits(spec.bits_per_flag).is_none() {
					break;
				}
				let Some(v2) = reader.read_vertex(spec) else {
					break;
				};
				let i0 = vertices.len() as u32;
				vertices.push(v0);
				vertices.push(v1);
				vertices.push(v2);
				let tri = [i0, i0 + 1, i0 + 2];
				triangles.push(tri);
				last_tri = Some(tri);
			},
			1 => {
				let Some(vd) = reader.read_vertex(spec) else {
					break;
				};
				let Some([_, vb, vc]) = last_tri else {
					continue;
				};
				let id = vertices.len() as u32;
				vertices.push(vd);
				let tri = [vb, vc, id];
				triangles.push(tri);
				last_tri = Some(tri);
			},
			2 => {
				let Some(vd) = reader.read_vertex(spec) else {
					break;
				};
				let Some([va, _, vc]) = last_tri else {
					continue;
				};
				let id = vertices.len() as u32;
				vertices.push(vd);
				let tri = [va, vc, id];
				triangles.push(tri);
				last_tri = Some(tri);
			},
			_ => break,
		}
	}
	(vertices, triangles)
}

/// Decodes a Type 5 Lattice-Form Gouraud-Shaded Triangle Mesh (ISO 32000-1
/// §8.7.4.5.7).
fn decode_type5_mesh(
	bytes: &[u8],
	spec: &MeshSpec<'_>,
	vertices_per_row: usize,
) -> (Vec<ShadingVertex>, Vec<[u32; 3]>) {
	let mut reader = MeshBitReader::new(bytes);
	let mut vertices = Vec::new();
	while vertices.len() < MAX_MESH_VERTICES {
		let Some(v) = reader.read_vertex(spec) else {
			break;
		};
		vertices.push(v);
	}
	let rows = vertices.len() / vertices_per_row;
	let mut triangles = Vec::with_capacity(rows.saturating_sub(1) * (vertices_per_row - 1) * 2);
	for r in 0..rows.saturating_sub(1) {
		for c in 0..(vertices_per_row - 1) {
			let v00 = (r * vertices_per_row + c) as u32;
			let v01 = (r * vertices_per_row + c + 1) as u32;
			let v10 = ((r + 1) * vertices_per_row + c) as u32;
			let v11 = ((r + 1) * vertices_per_row + c + 1) as u32;
			triangles.push([v00, v01, v10]);
			triangles.push([v01, v11, v10]);
		}
	}
	(vertices, triangles)
}

type PatchState<const N: usize> = ([[f32; 2]; N], [Vec<f32>; 4]);

/// Decodes and tessellates a Type 6 Coons Patch Mesh (ISO 32000-1 §8.7.4.5.8).
fn decode_type6_mesh(bytes: &[u8], spec: &MeshSpec<'_>) -> (Vec<ShadingVertex>, Vec<[u32; 3]>) {
	let mut reader = MeshBitReader::new(bytes);
	let mut vertices = Vec::new();
	let mut triangles = Vec::new();
	let mut prev: Option<PatchState<12>> = None;

	for _ in 0..MAX_MESH_PATCHES {
		let Some(flag) = reader.read_bits(spec.bits_per_flag) else {
			break;
		};
		let mut pts = [[0.0f32; 2]; 12];
		let mut cols: [Vec<f32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];

		match flag {
			0 => {
				for p in &mut pts {
					let Some(pt) = reader.read_coord(spec) else {
						return (vertices, triangles);
					};
					*p = pt;
				}
				for c in &mut cols {
					let Some(cc) = reader.read_color_comps(spec) else {
						return (vertices, triangles);
					};
					*c = cc;
				}
			},
			1..=3 => {
				let Some((ref prev_pts, ref prev_cols)) = prev else {
					break;
				};
				match flag {
					1 => {
						pts[0..4].copy_from_slice(&prev_pts[3..7]);
						cols[0].clone_from(&prev_cols[1]);
						cols[1].clone_from(&prev_cols[2]);
					},
					2 => {
						pts[0..4].copy_from_slice(&prev_pts[6..10]);
						cols[0].clone_from(&prev_cols[2]);
						cols[1].clone_from(&prev_cols[3]);
					},
					_ => {
						pts[0] = prev_pts[9];
						pts[1] = prev_pts[10];
						pts[2] = prev_pts[11];
						pts[3] = prev_pts[0];
						cols[0].clone_from(&prev_cols[3]);
						cols[1].clone_from(&prev_cols[0]);
					},
				}
				for p in &mut pts[4..12] {
					let Some(pt) = reader.read_coord(spec) else {
						return (vertices, triangles);
					};
					*p = pt;
				}
				for c in &mut cols[2..4] {
					let Some(cc) = reader.read_color_comps(spec) else {
						return (vertices, triangles);
					};
					*c = cc;
				}
			},
			_ => break,
		}

		tessellate_patch(|u, v| eval_coons(&pts, u, v), &cols, spec, &mut vertices, &mut triangles);
		prev = Some((pts, cols));
	}
	(vertices, triangles)
}

/// Decodes and tessellates a Type 7 Tensor-Product Patch Mesh (ISO 32000-1
/// §8.7.4.5.9).
fn decode_type7_mesh(bytes: &[u8], spec: &MeshSpec<'_>) -> (Vec<ShadingVertex>, Vec<[u32; 3]>) {
	let mut reader = MeshBitReader::new(bytes);
	let mut vertices = Vec::new();
	let mut triangles = Vec::new();
	let mut prev: Option<PatchState<16>> = None;

	for _ in 0..MAX_MESH_PATCHES {
		let Some(flag) = reader.read_bits(spec.bits_per_flag) else {
			break;
		};
		let mut pts = [[0.0f32; 2]; 16];
		let mut cols: [Vec<f32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];

		match flag {
			0 => {
				for p in &mut pts {
					let Some(pt) = reader.read_coord(spec) else {
						return (vertices, triangles);
					};
					*p = pt;
				}
				for c in &mut cols {
					let Some(cc) = reader.read_color_comps(spec) else {
						return (vertices, triangles);
					};
					*c = cc;
				}
			},
			1..=3 => {
				let Some((ref prev_pts, ref prev_cols)) = prev else {
					break;
				};
				match flag {
					1 => {
						pts[0..4].copy_from_slice(&prev_pts[3..7]);
						cols[0].clone_from(&prev_cols[1]);
						cols[1].clone_from(&prev_cols[2]);
					},
					2 => {
						pts[0..4].copy_from_slice(&prev_pts[6..10]);
						cols[0].clone_from(&prev_cols[2]);
						cols[1].clone_from(&prev_cols[3]);
					},
					_ => {
						pts[0] = prev_pts[9];
						pts[1] = prev_pts[10];
						pts[2] = prev_pts[11];
						pts[3] = prev_pts[0];
						cols[0].clone_from(&prev_cols[3]);
						cols[1].clone_from(&prev_cols[0]);
					},
				}
				for p in &mut pts[4..16] {
					let Some(pt) = reader.read_coord(spec) else {
						return (vertices, triangles);
					};
					*p = pt;
				}
				for c in &mut cols[2..4] {
					let Some(cc) = reader.read_color_comps(spec) else {
						return (vertices, triangles);
					};
					*c = cc;
				}
			},
			_ => break,
		}

		// Arrange the 16 points into the 4x4 Bézier control grid P[i][j] (i along
		// u, j along v).
		let grid: [[[f32; 2]; 4]; 4] = [
			[pts[0], pts[1], pts[2], pts[3]],
			[pts[11], pts[12], pts[13], pts[4]],
			[pts[10], pts[15], pts[14], pts[5]],
			[pts[9], pts[8], pts[7], pts[6]],
		];
		tessellate_patch(
			|u, v| eval_tensor_product(&grid, u, v),
			&cols,
			spec,
			&mut vertices,
			&mut triangles,
		);
		prev = Some((pts, cols));
	}
	(vertices, triangles)
}

/// Evaluates a Coons patch surface `S(u, v)` from its 12 boundary control
/// points.
fn eval_coons(p: &[[f32; 2]; 12], u: f32, v: f32) -> [f32; 2] {
	let c1 = eval_cubic_bezier(p[0], p[11], p[10], p[9], u);
	let c2 = eval_cubic_bezier(p[3], p[4], p[5], p[6], u);
	let d1 = eval_cubic_bezier(p[0], p[1], p[2], p[3], v);
	let d2 = eval_cubic_bezier(p[9], p[8], p[7], p[6], v);
	let u1 = 1.0 - u;
	let v1 = 1.0 - v;
	[
		v1 * c1[0] + v * c2[0] + u1 * d1[0] + u * d2[0]
			- u1 * v1 * p[0][0]
			- u1 * v * p[3][0]
			- u * v * p[6][0]
			- u * v1 * p[9][0],
		v1 * c1[1] + v * c2[1] + u1 * d1[1] + u * d2[1]
			- u1 * v1 * p[0][1]
			- u1 * v * p[3][1]
			- u * v * p[6][1]
			- u * v1 * p[9][1],
	]
}

/// Evaluates a bicubic tensor-product Bézier patch `S(u, v)`.
fn eval_tensor_product(grid: &[[[f32; 2]; 4]; 4], u: f32, v: f32) -> [f32; 2] {
	let bu = bernstein3(u);
	let bv = bernstein3(v);
	let mut x = 0.0f32;
	let mut y = 0.0f32;
	for i in 0..4 {
		for j in 0..4 {
			let w = bu[i] * bv[j];
			x += w * grid[i][j][0];
			y += w * grid[i][j][1];
		}
	}
	[x, y]
}

fn eval_cubic_bezier(p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], p3: [f32; 2], t: f32) -> [f32; 2] {
	let b = bernstein3(t);
	[
		b[0] * p0[0] + b[1] * p1[0] + b[2] * p2[0] + b[3] * p3[0],
		b[0] * p0[1] + b[1] * p1[1] + b[2] * p2[1] + b[3] * p3[1],
	]
}

fn bernstein3(t: f32) -> [f32; 4] {
	let s = 1.0 - t;
	[s * s * s, 3.0 * t * s * s, 3.0 * t * t * s, t * t * t]
}

/// Tessellates a parametric patch `(u, v) in [0, 1]^2` into a `PATCH_STEPS ×
/// PATCH_STEPS` triangle grid.
fn tessellate_patch(
	eval_pos: impl Fn(f32, f32) -> [f32; 2],
	corner_comps: &[Vec<f32>; 4],
	spec: &MeshSpec<'_>,
	vertices: &mut Vec<ShadingVertex>,
	triangles: &mut Vec<[u32; 3]>,
) {
	let stride = PATCH_STEPS + 1;
	let base = vertices.len() as u32;
	if vertices.len() + stride * stride > MAX_MESH_VERTICES {
		return;
	}
	let mut comps = vec![0.0f32; spec.comp_count];

	for iv in 0..=PATCH_STEPS {
		let v = (iv as f32) / (PATCH_STEPS as f32);
		let v1 = 1.0 - v;
		for iu in 0..=PATCH_STEPS {
			let u = (iu as f32) / (PATCH_STEPS as f32);
			let u1 = 1.0 - u;
			let pos = eval_pos(u, v);
			// Corner colors: c0=(0,0), c1=(0,1), c2=(1,1), c3=(1,0).
			let w0 = u1 * v1;
			let w1 = u1 * v;
			let w2 = u * v;
			let w3 = u * v1;
			for (k, slot) in comps.iter_mut().enumerate().take(spec.comp_count) {
				let c0 = corner_comps[0].get(k).copied().unwrap_or(0.0);
				let c1 = corner_comps[1].get(k).copied().unwrap_or(0.0);
				let c2 = corner_comps[2].get(k).copied().unwrap_or(0.0);
				let c3 = corner_comps[3].get(k).copied().unwrap_or(0.0);
				*slot = w0 * c0 + w1 * c1 + w2 * c2 + w3 * c3;
			}
			let color = spec.eval_color(&comps);
			vertices.push(ShadingVertex { pos, color });
		}
	}

	let stride_u32 = stride as u32;
	for iv in 0..PATCH_STEPS as u32 {
		for iu in 0..PATCH_STEPS as u32 {
			let v00 = base + iv * stride_u32 + iu;
			let v01 = v00 + 1;
			let v10 = v00 + stride_u32;
			let v11 = v10 + 1;
			triangles.push([v00, v01, v10]);
			triangles.push([v01, v11, v10]);
		}
	}
}

// ---------------------------------------------------------------------------
// Dictionary resolution helpers
// ---------------------------------------------------------------------------

fn resolve_i64(dict: &Dict, key: &str, xref: &XRef) -> Option<i64> {
	let obj = dict.get(key)?;
	match obj {
		Object::Reference(_) => xref.resolve(obj).ok()?.as_i64(),
		other => other.as_i64(),
	}
}

fn resolve_f32_vec(dict: &Dict, key: &str, xref: &XRef) -> Result<Option<Vec<f32>>> {
	let Some(obj) = dict.get(key) else {
		return Ok(None);
	};
	let Some(arr) = xref.resolve_array(obj)? else {
		return Ok(None);
	};
	let mut out = Vec::with_capacity(arr.len());
	for item in &arr {
		let val = match item {
			Object::Reference(_) => xref.resolve(item)?.as_f32(),
			other => other.as_f32(),
		};
		if let Some(f) = val {
			out.push(f);
		}
	}
	Ok(Some(out))
}

fn resolve_domain_2(dict: &Dict, xref: &XRef) -> Result<[f32; 2]> {
	Ok(match resolve_f32_vec(dict, "Domain", xref)?.as_deref() {
		Some([t0, t1, ..]) => [*t0, *t1],
		_ => [0.0, 1.0],
	})
}

fn resolve_extend(dict: &Dict, xref: &XRef) -> Result<[bool; 2]> {
	let Some(obj) = dict.get("Extend") else {
		return Ok([false, false]);
	};
	let Some(arr) = xref.resolve_array(obj)? else {
		return Ok([false, false]);
	};
	let b0 = arr
		.first()
		.and_then(|o| xref.resolve(o).ok())
		.and_then(|o| o.as_bool())
		.unwrap_or(false);
	let b1 = arr
		.get(1)
		.and_then(|o| xref.resolve(o).ok())
		.and_then(|o| o.as_bool())
		.unwrap_or(false);
	Ok([b0, b1])
}

fn resolve_rect(dict: &Dict, key: &str, xref: &XRef) -> Option<Rect> {
	let obj = dict.get(key)?;
	let arr = xref.resolve_array(obj).ok()??;
	let resolved: Vec<Object> = arr
		.into_iter()
		.map(|o| match o {
			Object::Reference(_) => xref.resolve(&o).map_or(Object::Null, |a| (*a).clone()),
			other => other,
		})
		.collect();
	object_to_rect(&Object::Array(resolved))
}

fn resolve_matrix(dict: &Dict, key: &str, xref: &XRef) -> Option<Affine2> {
	let obj = dict.get(key)?;
	let arr = xref.resolve_array(obj).ok()??;
	let resolved: Vec<Object> = arr
		.into_iter()
		.map(|o| match o {
			Object::Reference(_) => xref.resolve(&o).map_or(Object::Null, |a| (*a).clone()),
			other => other,
		})
		.collect();
	object_to_matrix(&Object::Array(resolved))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn close(a: f32, b: f32, eps: f32) -> bool {
		(a - b).abs() <= eps
	}

	#[test]
	fn axial_and_radial_stop_sampling_linear_vs_curved() {
		// Linear Type 2 function -> simplifies to just 2 stops.
		let linear = PdfFunction::exponential(vec![0.0, 0.0, 0.0], vec![1.0, 0.0, 0.0], 1.0);
		let stops_lin = sample_gradient_stops([0.0, 1.0], &linear, &ColorSpace::DeviceRgb);
		assert_eq!(stops_lin.len(), 2);
		assert!(close(stops_lin[0].0, 0.0, 1e-6));
		assert!(close(stops_lin[1].0, 1.0, 1e-6));
		assert!(close(stops_lin[1].1.r(), 1.0, 1e-5));

		// Quadratic (N = 3) exponential function -> produces multiple adaptive
		// stops.
		let curved = PdfFunction::exponential(vec![0.0, 0.0, 1.0], vec![1.0, 1.0, 0.0], 3.0);
		let stops_curv = sample_gradient_stops([0.0, 1.0], &curved, &ColorSpace::DeviceRgb);
		assert!(stops_curv.len() >= 8 && stops_curv.len() <= MAX_GRADIENT_STOPS);
		assert!(close(stops_curv.first().unwrap().0, 0.0, 1e-6));
		assert!(close(stops_curv.last().unwrap().0, 1.0, 1e-6));
		// Offsets strictly monotonic
		for w in stops_curv.windows(2) {
			assert!(w[0].0 < w[1].0);
		}
	}

	#[test]
	fn type4_gouraud_free_form_triangle_strip() {
		// 8-bit flag, 8-bit coords (0..255 -> 0..100), 8-bit Gray (0..255 ->
		// 0..1). 3 vertices for flag 0 + 1 vertex for flag 1 -> 2 triangles.
		let stream: Vec<u8> = vec![
			0, 0, 0, 0, // v0: (0, 0), black
			0, 255, 0, 128, // v1: (100, 0), gray
			0, 0, 255, 255, // v2: (0, 100), white
			1, 255, 255, 255, // v3 (shares v1, v2): (100, 100), white
		];
		let spec = MeshSpec {
			bits_per_coord: 8,
			bits_per_comp:  8,
			bits_per_flag:  8,
			decode:         vec![(0.0, 100.0), (0.0, 100.0), (0.0, 1.0)],
			comp_count:     1,
			color_space:    &ColorSpace::DeviceGray,
			function:       None,
		};
		let (verts, tris) = decode_type4_mesh(&stream, &spec);
		assert_eq!(verts.len(), 4);
		assert_eq!(tris, vec![[0, 1, 2], [1, 2, 3]]);
		assert!(close(verts[0].pos[0], 0.0, 1e-4) && close(verts[0].pos[1], 0.0, 1e-4));
		assert!(close(verts[3].pos[0], 100.0, 1e-4) && close(verts[3].pos[1], 100.0, 1e-4));
		assert!(close(verts[2].color.r(), 1.0, 1e-4));
	}

	#[test]
	fn type5_lattice_and_type6_coons_mesh() {
		// Type 5: 2x2 lattice (VerticesPerRow = 2) -> 4 verts, 2 triangles.
		let lattice: Vec<u8> = vec![
			0, 0, 0, // (0,0)
			255, 0, 255, // (10,0)
			0, 255, 255, // (0,10)
			255, 255, 0, // (10,10)
		];
		let spec = MeshSpec {
			bits_per_coord: 8,
			bits_per_comp:  8,
			bits_per_flag:  0,
			decode:         vec![(0.0, 10.0), (0.0, 10.0), (0.0, 1.0)],
			comp_count:     1,
			color_space:    &ColorSpace::DeviceGray,
			function:       None,
		};
		let (verts, tris) = decode_type5_mesh(&lattice, &spec, 2);
		assert_eq!(verts.len(), 4);
		assert_eq!(tris.len(), 2);

		// Type 6: unit square Coons patch (flag 0 + 12 points + 4 gray colors).
		let mut coons = vec![0u8]; // flag 0
		let pts_u8: [(u8, u8); 12] = [
			(0, 0),
			(0, 85),
			(0, 170),
			(0, 255), // D1: left edge (0,0)->(0,1)
			(85, 255),
			(170, 255),
			(255, 255), // C2: top edge
			(255, 170),
			(255, 85),
			(255, 0), // D2: right edge
			(170, 0),
			(85, 0), // C1: bottom edge back to p0
		];
		for (x, y) in pts_u8 {
			coons.push(x);
			coons.push(y);
		}
		coons.extend_from_slice(&[0, 255, 255, 0]);
		let coons_spec = MeshSpec {
			bits_per_coord: 8,
			bits_per_comp:  8,
			bits_per_flag:  8,
			decode:         vec![(0.0, 1.0), (0.0, 1.0), (0.0, 1.0)],
			comp_count:     1,
			color_space:    &ColorSpace::DeviceGray,
			function:       None,
		};
		let (cverts, ctris) = decode_type6_mesh(&coons, &coons_spec);
		assert_eq!(cverts.len(), (PATCH_STEPS + 1) * (PATCH_STEPS + 1));
		assert_eq!(ctris.len(), PATCH_STEPS * PATCH_STEPS * 2);
		// Center vertex of unit square Coons patch should be ~(0.5, 0.5)
		let mid = cverts[(PATCH_STEPS / 2) * (PATCH_STEPS + 1) + (PATCH_STEPS / 2)];
		assert!(close(mid.pos[0], 0.5, 0.02) && close(mid.pos[1], 0.5, 0.02), "mid={mid:?}");
	}
}
