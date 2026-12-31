//! PDF color spaces (ISO 32000-1 §8.6) and conversions to sRGB [`Rgba`].

use std::sync::Arc;

use stencil_color::{ColorSpace as _, Lab, LinearSrgb, Rgba, Srgb, XyzD50, XyzD65};
use stencil_math::{DMat3, DVec3};

use crate::{
	error::{PdfError, Result},
	function::PdfFunction,
	object::{Dict, Object},
	xref::XRef,
};

/// Maximum recursion depth when resolving nested or resource-aliased color
/// spaces.
const MAX_CS_DEPTH: usize = 16;

/// D50 reference white used by [`stencil_color::Lab`] /
/// [`stencil_color::XyzD50`].
const D50_WHITE: [f64; 3] = [0.3457 / 0.3585, 1.0, (1.0 - 0.3457 - 0.3585) / 0.3585];

/// Default D65 reference white.
const D65_WHITE_DEFAULT: [f64; 3] = [0.950_47, 1.0, 1.088_83];

/// Helper to construct a 3×3 matrix from row vectors.
const fn mat3_rows(rows: [DVec3; 3]) -> DMat3 {
	DMat3::from_cols(
		DVec3::new(rows[0].x, rows[1].x, rows[2].x),
		DVec3::new(rows[0].y, rows[1].y, rows[2].y),
		DVec3::new(rows[0].z, rows[1].z, rows[2].z),
	)
}

/// Bradford cone-response matrix (`M_BFD`).
const BRADFORD_FWD: DMat3 = mat3_rows([
	DVec3::new(0.8951, 0.2664, -0.1614),
	DVec3::new(-0.7502, 1.7135, 0.0367),
	DVec3::new(0.0389, -0.0685, 1.0296),
]);

/// Inverse Bradford cone-response matrix (`M_BFD^-1`).
const BRADFORD_INV: DMat3 = mat3_rows([
	DVec3::new(0.986_992_905_466_712_3, -0.147_054_256_420_990_13, 0.159_962_651_663_731_25),
	DVec3::new(0.432_305_269_723_394_56, 0.518_360_271_536_777_6, 0.049_291_228_212_855_6),
	DVec3::new(-0.008_528_664_575_177_328, 0.040_042_821_654_084_87, 0.968_486_695_787_550_2),
]);

/// A PDF color space (ISO 32000-1 §8.6).
#[derive(Clone, Debug)]
pub enum ColorSpace {
	/// `/DeviceGray` (1 component in `0..=1`).
	DeviceGray,
	/// `/DeviceRGB` (3 components in `0..=1`).
	DeviceRgb,
	/// `/DeviceCMYK` (4 components in `0..=1`).
	DeviceCmyk,
	/// `/CalGray` CIE-based single-component calibrated gray space.
	CalGray {
		/// Tristimulus values `[Xw, Yw, Zw]` of the diffuse white point.
		white_point: [f64; 3],
		/// Tristimulus values `[Xb, Yb, Zb]` of the diffuse black point.
		black_point: [f64; 3],
		/// Power-law gamma exponent (default `1.0`).
		gamma:       f64,
	},
	/// `/CalRGB` CIE-based 3-component calibrated RGB space.
	CalRgb {
		/// Tristimulus values `[Xw, Yw, Zw]` of the diffuse white point.
		white_point: [f64; 3],
		/// Tristimulus values `[Xb, Yb, Zb]` of the diffuse black point.
		black_point: [f64; 3],
		/// Per-channel gamma exponents `[GR, GG, GB]` (default `[1, 1, 1]`).
		gamma:       [f64; 3],
		/// Linear transformation matrix `[Xa, Ya, Za, Xb, Yb, Zb, Xc, Yc, Zc]`.
		matrix:      [f64; 9],
	},
	/// `/Lab` CIE 1976 L*a*b* space.
	Lab {
		/// Tristimulus values `[Xw, Yw, Zw]` of the diffuse white point.
		white_point: [f64; 3],
		/// Tristimulus values `[Xb, Yb, Zb]` of the diffuse black point.
		black_point: [f64; 3],
		/// Ranges `[a_min, a_max, b_min, b_max]` (default `[-100, 100, -100,
		/// 100]`).
		range:       [f64; 4],
	},
	/// `/Indexed` palette color space (`0..=hival` mapped into `base`).
	Indexed {
		/// Underlying base color space.
		base:   Box<Self>,
		/// Maximum valid palette index (`0..=255`).
		hival:  u8,
		/// Packed lookup table of `(hival + 1) * base.num_components()` bytes.
		lookup: Vec<u8>,
	},
	/// `/Separation` single-colorant spot color space.
	Separation {
		/// Colorant name (e.g. `"All"`, `"None"`, or a spot ink name).
		name:      Arc<str>,
		/// Alternate color space used for rendering.
		alternate: Box<Self>,
		/// Tint transform mapping `[0, 1]` to alternate space components.
		tint:      PdfFunction,
	},
	/// `/DeviceN` multi-colorant spot color space.
	DeviceN {
		/// Colorant names (one per component).
		names:     Vec<Arc<str>>,
		/// Alternate color space used for rendering.
		alternate: Box<Self>,
		/// Tint transform mapping `names.len()` tints to alternate space
		/// components.
		tint:      PdfFunction,
	},
	/// `/ICCBased` color space with `n` components and an alternate fallback
	/// space.
	IccBased {
		/// Number of color components (`1`, `3`, or `4`).
		n:         usize,
		/// Alternate or default device color space used for evaluation.
		alternate: Box<Self>,
	},
	/// `/Pattern` color space, optionally with an underlying color space for
	/// uncolored tiling patterns.
	Pattern {
		/// Underlying color space for uncolored (`PaintType 2`) tiling patterns.
		base: Option<Box<Self>>,
	},
}

impl ColorSpace {
	/// Parses a PDF color space object (name, inline abbreviation, resource
	/// name, or array).
	pub fn parse(obj: &Object, resources: Option<&Dict>, xref: &XRef) -> Result<Self> {
		Self::parse_inner(obj, resources, xref, 0)
	}

	fn parse_inner(
		obj: &Object,
		resources: Option<&Dict>,
		xref: &XRef,
		depth: usize,
	) -> Result<Self> {
		if depth > MAX_CS_DEPTH {
			return Err(PdfError::InvalidPdf("color space definition nesting too deep".into()));
		}
		let resolved = xref.resolve(obj)?;
		match resolved.as_ref() {
			Object::Name(name) => Self::parse_name(name.as_ref(), resources, xref, depth),
			Object::Array(arr) => Self::parse_array(arr, resources, xref, depth),
			_ => Err(PdfError::InvalidPdf("color space must be a name or array".into())),
		}
	}

	fn parse_name(name: &str, resources: Option<&Dict>, xref: &XRef, depth: usize) -> Result<Self> {
		// Check DefaultGray / DefaultRGB / DefaultCMYK overrides only at top
		// level.
		if depth == 0
			&& let Some(res) = resources
		{
			let override_key = match name {
				"DeviceGray" | "G" => Some("DefaultGray"),
				"DeviceRGB" | "RGB" => Some("DefaultRGB"),
				"DeviceCMYK" | "CMYK" => Some("DefaultCMYK"),
				_ => None,
			};
			if let Some(key) = override_key
				&& let Some(cs_obj) = lookup_resource_cs(res, key, xref)?
			{
				return Self::parse_inner(&cs_obj, resources, xref, depth + 1);
			}
		}

		match name {
			"DeviceGray" | "G" => Ok(Self::DeviceGray),
			"DeviceRGB" | "RGB" => Ok(Self::DeviceRgb),
			"DeviceCMYK" | "CMYK" => Ok(Self::DeviceCmyk),
			"Pattern" => Ok(Self::Pattern { base: None }),
			other => {
				if let Some(res) = resources
					&& let Some(cs_obj) = lookup_resource_cs(res, other, xref)?
				{
					return Self::parse_inner(&cs_obj, resources, xref, depth + 1);
				}
				Err(PdfError::InvalidPdf(format!("unknown color space /{other}")))
			},
		}
	}

	fn parse_array(
		arr: &[Object],
		resources: Option<&Dict>,
		xref: &XRef,
		depth: usize,
	) -> Result<Self> {
		let first = arr
			.first()
			.ok_or_else(|| PdfError::InvalidPdf("empty color space array".into()))?;
		let first_resolved = xref.resolve(first)?;
		let family = first_resolved
			.as_name()
			.ok_or_else(|| PdfError::InvalidPdf("color space array must start with a name".into()))?;

		match family {
			"DeviceGray" | "G" => Ok(Self::DeviceGray),
			"DeviceRGB" | "RGB" => Ok(Self::DeviceRgb),
			"DeviceCMYK" | "CMYK" => Ok(Self::DeviceCmyk),
			"CalGray" => {
				let dict = arr
					.get(1)
					.and_then(|o| xref.resolve_dict(o).ok().flatten())
					.unwrap_or_default();
				let white_point =
					resolve_f64_fixed::<3>(&dict, "WhitePoint", xref)?.unwrap_or(D65_WHITE_DEFAULT);
				let black_point =
					resolve_f64_fixed::<3>(&dict, "BlackPoint", xref)?.unwrap_or([0.0; 3]);
				let gamma = dict
					.get("Gamma")
					.and_then(|o| xref.resolve(o).ok())
					.and_then(|o| o.as_f64())
					.unwrap_or(1.0);
				Ok(Self::CalGray { white_point, black_point, gamma })
			},
			"CalRGB" => {
				let dict = arr
					.get(1)
					.and_then(|o| xref.resolve_dict(o).ok().flatten())
					.unwrap_or_default();
				let white_point =
					resolve_f64_fixed::<3>(&dict, "WhitePoint", xref)?.unwrap_or(D65_WHITE_DEFAULT);
				let black_point =
					resolve_f64_fixed::<3>(&dict, "BlackPoint", xref)?.unwrap_or([0.0; 3]);
				let gamma = resolve_f64_fixed::<3>(&dict, "Gamma", xref)?.unwrap_or([1.0, 1.0, 1.0]);
				let matrix = resolve_f64_fixed::<9>(&dict, "Matrix", xref)?
					.unwrap_or([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]);
				Ok(Self::CalRgb { white_point, black_point, gamma, matrix })
			},
			"Lab" => {
				let dict = arr
					.get(1)
					.and_then(|o| xref.resolve_dict(o).ok().flatten())
					.unwrap_or_default();
				let white_point =
					resolve_f64_fixed::<3>(&dict, "WhitePoint", xref)?.unwrap_or(D50_WHITE);
				let black_point =
					resolve_f64_fixed::<3>(&dict, "BlackPoint", xref)?.unwrap_or([0.0; 3]);
				let mut range = [-100.0, 100.0, -100.0, 100.0];
				if let Some(bounds) = resolve_f64_fixed::<4>(&dict, "Range", xref)? {
					// Defaults and image decoding need ordered, finite f32 bounds
					// per axis.
					for i in [0, 2] {
						let (lo, hi) = (bounds[i], bounds[i + 1]);
						if (lo as f32).is_finite() && (hi as f32).is_finite() {
							range[i] = lo.min(hi);
							range[i + 1] = lo.max(hi);
						}
					}
				}
				Ok(Self::Lab { white_point, black_point, range })
			},
			"Indexed" | "I" => {
				if arr.len() < 4 {
					return Err(PdfError::InvalidPdf("Indexed color space requires 4 elements".into()));
				}
				let base = Box::new(Self::parse_inner(&arr[1], resources, xref, depth + 1)?);
				let hival = xref.resolve(&arr[2])?.as_i64().unwrap_or(255).clamp(0, 255) as u8;
				let lookup_ref = arr[3].as_ref();
				let lookup_obj = xref.resolve(&arr[3])?;
				let lookup = match lookup_obj.as_ref() {
					Object::String(bytes) => bytes.clone(),
					Object::Stream(stream) => xref.resolve_stream_bytes(stream, lookup_ref)?,
					_ => {
						return Err(PdfError::InvalidPdf(
							"Indexed lookup table must be a string or stream".into(),
						));
					},
				};
				Ok(Self::Indexed { base, hival, lookup })
			},
			"Separation" => {
				if arr.len() < 4 {
					return Err(PdfError::InvalidPdf(
						"Separation color space requires 4 elements".into(),
					));
				}
				let name: Arc<str> = xref.resolve(&arr[1])?.as_name().unwrap_or("All").into();
				let alternate = Box::new(Self::parse_inner(&arr[2], resources, xref, depth + 1)?);
				let tint = PdfFunction::parse(&arr[3], xref)?;
				Ok(Self::Separation { name, alternate, tint })
			},
			"DeviceN" => {
				if arr.len() < 4 {
					return Err(PdfError::InvalidPdf(
						"DeviceN color space requires at least 4 elements".into(),
					));
				}
				let names_arr = xref
					.resolve_array(&arr[1])?
					.ok_or_else(|| PdfError::InvalidPdf("DeviceN names must be an array".into()))?;
				let mut names = Vec::with_capacity(names_arr.len());
				for item in &names_arr {
					let n = xref.resolve(item)?.as_name().unwrap_or("None").to_owned();
					names.push(Arc::from(n));
				}
				if names.is_empty() {
					names.push(Arc::from("None"));
				}
				let alternate = Box::new(Self::parse_inner(&arr[2], resources, xref, depth + 1)?);
				let tint = PdfFunction::parse(&arr[3], xref)?;
				Ok(Self::DeviceN { names, alternate, tint })
			},
			"ICCBased" => {
				let stream_obj = arr
					.get(1)
					.ok_or_else(|| PdfError::InvalidPdf("ICCBased color space missing stream".into()))?;
				let resolved_icc = xref.resolve(stream_obj)?;
				let dict = resolved_icc
					.as_dict()
					.ok_or_else(|| PdfError::InvalidPdf("ICCBased entry must be a stream".into()))?;
				let n = dict
					.get("N")
					.and_then(|o| xref.resolve(o).ok())
					.and_then(|o| o.as_i64())
					.unwrap_or(3)
					.clamp(1, 4) as usize;
				let alternate = if let Some(alt_obj) = dict.get("Alternate") {
					Self::parse_inner(alt_obj, resources, xref, depth + 1)
						.unwrap_or_else(|_| default_space_for_n(n))
				} else {
					default_space_for_n(n)
				};
				Ok(Self::IccBased { n, alternate: Box::new(alternate) })
			},
			"Pattern" => {
				let base = if let Some(base_obj) = arr.get(1) {
					Some(Box::new(Self::parse_inner(base_obj, resources, xref, depth + 1)?))
				} else {
					None
				};
				Ok(Self::Pattern { base })
			},
			other => Err(PdfError::InvalidPdf(format!("unsupported color space family /{other}"))),
		}
	}

	/// Number of numeric components expected for colors in this space.
	pub fn num_components(&self) -> usize {
		match self {
			Self::DeviceGray
			| Self::CalGray { .. }
			| Self::Indexed { .. }
			| Self::Separation { .. } => 1,
			Self::DeviceRgb | Self::CalRgb { .. } | Self::Lab { .. } => 3,
			Self::DeviceCmyk => 4,
			Self::DeviceN { names, .. } => names.len().max(1),
			Self::IccBased { n, .. } => *n,
			Self::Pattern { base } => base.as_ref().map_or(0, |b| b.num_components()),
		}
	}

	/// Default initial color components in this color space (ISO 32000-1 §8.6).
	pub fn default_color(&self) -> Vec<f32> {
		match self {
			Self::DeviceGray | Self::CalGray { .. } | Self::Indexed { .. } => vec![0.0],
			Self::DeviceRgb | Self::CalRgb { .. } => vec![0.0, 0.0, 0.0],
			Self::DeviceCmyk => vec![0.0, 0.0, 0.0, 1.0],
			Self::Lab { range, .. } => vec![
				0.0,
				0.0_f32.clamp(range[0] as f32, range[1] as f32),
				0.0_f32.clamp(range[2] as f32, range[3] as f32),
			],
			Self::Separation { .. } => vec![1.0],
			Self::DeviceN { names, .. } => vec![1.0; names.len().max(1)],
			Self::IccBased { n, alternate } => {
				if alternate.num_components() == *n {
					alternate.default_color()
				} else {
					vec![0.0; *n]
				}
			},
			Self::Pattern { base } => base.as_ref().map_or_else(Vec::new, |b| b.default_color()),
		}
	}

	/// Default `[min, max]` component domain for component `index` (used by
	/// `Indexed` and image `/Decode`).
	pub(crate) fn component_range(&self, index: usize) -> (f32, f32) {
		match self {
			Self::Lab { range, .. } => match index {
				0 => (0.0, 100.0),
				1 => (range[0] as f32, range[1] as f32),
				2 => (range[2] as f32, range[3] as f32),
				_ => (0.0, 1.0),
			},
			Self::IccBased { alternate, .. } => alternate.component_range(index),
			_ => (0.0, 1.0),
		}
	}

	/// Converts color components in this space to straight-alpha sRGB [`Rgba`].
	pub fn to_rgba(&self, components: &[f32]) -> Rgba {
		match self {
			Self::DeviceGray => {
				let g = components.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
				Rgba::new(g, g, g, 1.0)
			},
			Self::DeviceRgb => {
				let r = components.first().copied().unwrap_or(0.0).clamp(0.0, 1.0);
				let g = components.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0);
				let b = components.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0);
				Rgba::new(r, g, b, 1.0)
			},
			Self::DeviceCmyk => {
				let c = components.first().copied().unwrap_or(0.0);
				let m = components.get(1).copied().unwrap_or(0.0);
				let y = components.get(2).copied().unwrap_or(0.0);
				let k = components.get(3).copied().unwrap_or(1.0);
				let [r, g, b] = cmyk_to_srgb(c, m, y, k);
				Rgba::new(r, g, b, 1.0)
			},
			Self::CalGray { white_point, gamma, .. } => {
				let a = f64::from(components.first().copied().unwrap_or(0.0).clamp(0.0, 1.0));
				let ag = a.powf(*gamma);
				let xyz = [white_point[0] * ag, white_point[1] * ag, white_point[2] * ag];
				let srgb = adapt_xyz_to_d65(xyz, *white_point).to::<Srgb>();
				Rgba::from_srgb(srgb, 1.0).clamp()
			},
			Self::CalRgb { white_point, gamma, matrix, .. } => {
				let a =
					f64::from(components.first().copied().unwrap_or(0.0).clamp(0.0, 1.0)).powf(gamma[0]);
				let b =
					f64::from(components.get(1).copied().unwrap_or(0.0).clamp(0.0, 1.0)).powf(gamma[1]);
				let c =
					f64::from(components.get(2).copied().unwrap_or(0.0).clamp(0.0, 1.0)).powf(gamma[2]);
				// PDF Matrix is `[Xa Ya Za Xb Yb Zb Xc Yc Zc]` (column-major).
				let x = matrix[0] * a + matrix[3] * b + matrix[6] * c;
				let y = matrix[1] * a + matrix[4] * b + matrix[7] * c;
				let z = matrix[2] * a + matrix[5] * b + matrix[8] * c;
				let srgb = adapt_xyz_to_d65([x, y, z], *white_point).to::<Srgb>();
				Rgba::from_srgb(srgb, 1.0).clamp()
			},
			Self::Lab { white_point, range, .. } => {
				let l = f64::from(components.first().copied().unwrap_or(0.0)).clamp(0.0, 100.0);
				let a = f64::from(components.get(1).copied().unwrap_or(0.0)).clamp(range[0], range[1]);
				let b = f64::from(components.get(2).copied().unwrap_or(0.0)).clamp(range[2], range[3]);
				let xyz_d50 = XyzD50::from(Lab([l, a, b]));
				let srgb = if is_close_white(*white_point, D50_WHITE) {
					xyz_d50.to::<Srgb>()
				} else {
					let xyz = [
						xyz_d50.0[0] / D50_WHITE[0] * white_point[0],
						xyz_d50.0[1] / D50_WHITE[1] * white_point[1],
						xyz_d50.0[2] / D50_WHITE[2] * white_point[2],
					];
					adapt_xyz_to_d65(xyz, *white_point).to::<Srgb>()
				};
				Rgba::from_srgb(srgb, 1.0).clamp()
			},
			Self::Indexed { base, hival, lookup } => {
				let idx = components
					.first()
					.copied()
					.unwrap_or(0.0)
					.round()
					.clamp(0.0, f32::from(*hival)) as usize;
				let n = base.num_components().max(1);
				let start = idx * n;
				let mut mapped = [0.0f32; 8];
				let count = n.min(mapped.len());
				for (i, slot) in mapped.iter_mut().enumerate().take(count) {
					let byte = lookup.get(start + i).copied().unwrap_or(0);
					let (lo, hi) = base.component_range(i);
					*slot = lo + (f32::from(byte) / 255.0) * (hi - lo);
				}
				base.to_rgba(&mapped[..count])
			},
			Self::Separation { name, alternate, tint } => {
				if name.as_ref() == "None" {
					return Rgba::TRANSPARENT;
				}
				let t = components.first().copied().unwrap_or(1.0).clamp(0.0, 1.0);
				let alt = tint.eval(&[t]);
				alternate.to_rgba(&alt)
			},
			Self::DeviceN { names, alternate, tint } => {
				if names.iter().all(|n| n.as_ref() == "None") {
					return Rgba::TRANSPARENT;
				}
				let mut clamped = Vec::with_capacity(names.len());
				for i in 0..names.len() {
					clamped.push(components.get(i).copied().unwrap_or(1.0).clamp(0.0, 1.0));
				}
				let alt = tint.eval(&clamped);
				alternate.to_rgba(&alt)
			},
			Self::IccBased { alternate, .. } => alternate.to_rgba(components),
			Self::Pattern { base } => {
				if let Some(b) = base
					&& !components.is_empty()
				{
					b.to_rgba(components)
				} else {
					Rgba::BLACK
				}
			},
		}
	}

	/// Returns `true` if this is a `/Pattern` color space.
	pub const fn is_pattern(&self) -> bool {
		matches!(self, Self::Pattern { .. })
	}

	/// Returns the underlying color space for an uncolored `/Pattern` space, if
	/// any.
	pub fn pattern_base(&self) -> Option<&Self> {
		match self {
			Self::Pattern { base } => base.as_deref(),
			_ => None,
		}
	}
}

/// Converts CMYK ink densities (`0..=1`) to sRGB `[r, g, b]` (`0..=1`) using
/// PDF.js's high-accuracy polynomial US Web Coated SWOP v2 approximation.
pub fn cmyk_to_srgb(c: f32, m: f32, y: f32, k: f32) -> [f32; 3] {
	let c = f64::from(c.clamp(0.0, 1.0));
	let m = f64::from(m.clamp(0.0, 1.0));
	let y = f64::from(y.clamp(0.0, 1.0));
	let k = f64::from(k.clamp(0.0, 1.0));

	let r = 255.0
		+ c * (-4.387_332_384_609_988 * c
			+ 54.486_151_941_891_76 * m
			+ 18.822_905_021_653_02 * y
			+ 212.256_624_516_395_85 * k
			- 285.233_102_613_700_4)
		+ m * (1.714_976_347_736_213_4 * m
			- 5.609_673_690_404_731_5 * y
			- 17.873_870_861_415_444 * k
			- 5.497_006_427_196_366)
		+ y * (-2.521_734_013_168_303_3 * y - 21.248_923_337_353_073 * k + 17.511_927_084_181_3)
		- k * (21.861_221_474_636_05 * k + 189.481_808_359_227_47);

	let g = 255.0
		+ c * (8.841_041_422_036_149 * c
			+ 60.118_027_045_597_366 * m
			+ 6.871_425_592_049_007 * y
			+ 31.159_100_130_055_922 * k
			- 79.297_084_481_654_8)
		+ m * (-15.310_361_306_967_817 * m + 17.575_251_261_109_482 * y + 131.352_509_124_939_76 * k
			- 190.945_330_258_895_1)
		+ y * (4.444_339_102_852_739 * y + 9.863_286_149_340_5 * k - 24.867_415_825_558_78)
		- k * (20.737_325_471_181_034 * k + 187.804_537_097_195_78);

	let b = 255.0
		+ c * (0.884_252_243_000_329_6 * c + 8.078_677_503_112_928 * m + 30.899_783_097_037_29 * y
			- 0.238_832_386_891_789_34 * k
			- 14.183_576_799_673_286)
		+ m * (10.495_932_734_320_72 * m + 63.023_784_947_540_52 * y + 50.606_957_656_360_734 * k
			- 112.238_842_537_192_48)
		+ y * (0.032_960_411_148_732_17 * y + 115.603_844_496_466_41 * k - 193.582_093_568_615_05)
		- k * (22.338_168_073_098_86 * k + 180.126_139_747_083_67);

	[
		(r / 255.0).clamp(0.0, 1.0) as f32,
		(g / 255.0).clamp(0.0, 1.0) as f32,
		(b / 255.0).clamp(0.0, 1.0) as f32,
	]
}

/// Chromatically adapts a CIE XYZ tristimulus triple from `src_white` to D65
/// using Bradford adaptation.
fn adapt_xyz_to_d65(xyz: [f64; 3], src_white: [f64; 3]) -> XyzD65 {
	if src_white.iter().any(|&w| !w.is_finite() || w <= 1e-6) {
		return XyzD65(xyz);
	}
	let dst_white = LinearSrgb([1.0, 1.0, 1.0]).to_xyz().0;
	if is_close_white(src_white, dst_white) {
		return XyzD65(xyz);
	}
	let src_cone = BRADFORD_FWD * DVec3::from(src_white);
	let dst_cone = BRADFORD_FWD * DVec3::from(dst_white);
	if src_cone.x.abs() < 1e-9 || src_cone.y.abs() < 1e-9 || src_cone.z.abs() < 1e-9 {
		return XyzD65(xyz);
	}
	let xyz_cone = BRADFORD_FWD * DVec3::from(xyz);
	let adapted = DVec3::new(
		xyz_cone.x * (dst_cone.x / src_cone.x),
		xyz_cone.y * (dst_cone.y / src_cone.y),
		xyz_cone.z * (dst_cone.z / src_cone.z),
	);
	XyzD65((BRADFORD_INV * adapted).to_array())
}

fn is_close_white(a: [f64; 3], b: [f64; 3]) -> bool {
	(a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3 && (a[2] - b[2]).abs() < 1e-3
}

const fn default_space_for_n(n: usize) -> ColorSpace {
	match n {
		1 => ColorSpace::DeviceGray,
		4 => ColorSpace::DeviceCmyk,
		_ => ColorSpace::DeviceRgb,
	}
}

fn lookup_resource_cs(resources: &Dict, name: &str, xref: &XRef) -> Result<Option<Object>> {
	let Some(cs_dict_obj) = resources.get("ColorSpace") else {
		return Ok(None);
	};
	let Some(cs_dict) = xref.resolve_dict(cs_dict_obj)? else {
		return Ok(None);
	};
	Ok(cs_dict.get(name).cloned())
}

fn resolve_f64_fixed<const N: usize>(
	dict: &Dict,
	key: &str,
	xref: &XRef,
) -> Result<Option<[f64; N]>> {
	let Some(obj) = dict.get(key) else {
		return Ok(None);
	};
	let Some(arr) = xref.resolve_array(obj)? else {
		return Ok(None);
	};
	if arr.len() < N {
		return Ok(None);
	}
	let mut out = [0.0f64; N];
	for i in 0..N {
		let val = match &arr[i] {
			Object::Reference(_) => xref.resolve(&arr[i])?.as_f64(),
			other => other.as_f64(),
		};
		let Some(v) = val else {
			return Ok(None);
		};
		out[i] = v;
	}
	Ok(Some(out))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn close(a: f32, b: f32, eps: f32) -> bool {
		(a - b).abs() <= eps
	}

	#[test]
	fn device_and_cmyk_conversions() {
		assert_eq!(ColorSpace::DeviceGray.to_rgba(&[0.5]), Rgba::new(0.5, 0.5, 0.5, 1.0));
		assert_eq!(ColorSpace::DeviceRgb.to_rgba(&[1.0, 0.25, 0.0]), Rgba::new(1.0, 0.25, 0.0, 1.0));

		// Pure white CMYK -> [1, 1, 1]
		let white = cmyk_to_srgb(0.0, 0.0, 0.0, 0.0);
		assert!(close(white[0], 1.0, 1e-4));
		assert!(close(white[1], 1.0, 1e-4));
		assert!(close(white[2], 1.0, 1e-4));

		// Process cyan -> low red, high green/blue
		let cyan = cmyk_to_srgb(1.0, 0.0, 0.0, 0.0);
		assert!(cyan[0] < 0.05 && cyan[1] > 0.65 && cyan[2] > 0.85, "cyan={cyan:?}");

		// Rich black CMYK -> near zero
		let black = cmyk_to_srgb(1.0, 1.0, 1.0, 1.0);
		assert!(black[0] < 0.05 && black[1] < 0.05 && black[2] < 0.05, "black={black:?}");
	}

	fn parse_lab(range: [f64; 4]) -> ColorSpace {
		let pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
		let xref = XRef::parse(Arc::from(pdf.as_slice()), "").unwrap();
		let mut dict = Dict::new();
		dict.insert("WhitePoint", Object::Array(D50_WHITE.map(Object::Real).into()));
		dict.insert("Range", Object::Array(range.map(Object::Real).into()));
		let obj = Object::Array(vec![Object::Name("Lab".into()), Object::Dict(dict)]);
		ColorSpace::parse(&obj, None, &xref).unwrap()
	}

	#[test]
	fn lab_ranges_clamp_each_axis_regardless_of_endpoint_order() {
		let reference = parse_lab([-100.0, 100.0, -100.0, 100.0]);
		let in_range = [50.0, 25.0, -15.0];
		for range in
			[[10.0, 40.0, -30.0, -5.0], [40.0, 10.0, -30.0, -5.0], [10.0, 40.0, -5.0, -30.0], [
				40.0, 10.0, -5.0, -30.0,
			]] {
			let lab = parse_lab(range);
			assert_eq!(lab.default_color(), [0.0, 10.0, -5.0]);
			assert_eq!(lab.to_rgba(&in_range), reference.to_rgba(&in_range));
			assert_eq!(lab.to_rgba(&[50.0, 80.0, -80.0]), reference.to_rgba(&[50.0, 40.0, -30.0]));
		}
	}

	#[test]
	fn lab_non_finite_bounds_reset_only_the_affected_axis() {
		let reference = parse_lab([-100.0, 100.0, -100.0, 100.0]);
		let a = parse_lab([f64::NAN, 20.0, -30.0, -5.0]);
		assert_eq!(a.default_color(), [0.0, 0.0, -5.0]);
		assert_eq!(a.to_rgba(&[50.0, 120.0, -80.0]), reference.to_rgba(&[50.0, 100.0, -30.0]));

		let b = parse_lab([10.0, 40.0, -20.0, f64::MAX]);
		assert_eq!(b.default_color(), [0.0, 10.0, 0.0]);
		assert_eq!(b.to_rgba(&[50.0, 80.0, -120.0]), reference.to_rgba(&[50.0, 40.0, -100.0]));
	}

	#[test]
	fn lab_and_cal_rgb_and_cal_gray_white_and_black() {
		let lab_d50 = ColorSpace::Lab {
			white_point: D50_WHITE,
			black_point: [0.0; 3],
			range:       [-100.0, 100.0, -100.0, 100.0],
		};
		let w = lab_d50.to_rgba(&[100.0, 0.0, 0.0]);
		assert!(close(w.r(), 1.0, 1e-3) && close(w.g(), 1.0, 1e-3) && close(w.b(), 1.0, 1e-3));
		let blk = lab_d50.to_rgba(&[0.0, 0.0, 0.0]);
		assert!(close(blk.r(), 0.0, 1e-3) && close(blk.g(), 0.0, 1e-3) && close(blk.b(), 0.0, 1e-3));

		// Lab with D65 white point should also map L*=100, a*=0, b*=0 to sRGB
		// white.
		let lab_d65 = ColorSpace::Lab {
			white_point: D65_WHITE_DEFAULT,
			black_point: [0.0; 3],
			range:       [-100.0, 100.0, -100.0, 100.0],
		};
		let w65 = lab_d65.to_rgba(&[100.0, 0.0, 0.0]);
		assert!(close(w65.r(), 1.0, 2e-3) && close(w65.g(), 1.0, 2e-3) && close(w65.b(), 1.0, 2e-3));

		// CalGray with D50 white adapts to neutral white at 1.0 and mid-gray at
		// 0.5^2.2 -> sRGB.
		let cal_gray =
			ColorSpace::CalGray { white_point: D50_WHITE, black_point: [0.0; 3], gamma: 2.2 };
		let cw = cal_gray.to_rgba(&[1.0]);
		assert!(close(cw.r(), 1.0, 2e-3) && close(cw.g(), 1.0, 2e-3) && close(cw.b(), 1.0, 2e-3));

		// CalRGB with sRGB primaries matrix (column-major)
		let cal_rgb = ColorSpace::CalRgb {
			white_point: D65_WHITE_DEFAULT,
			black_point: [0.0; 3],
			gamma:       [2.2, 2.2, 2.2],
			matrix:      [
				0.4124, 0.2126, 0.0193, // X_r, Y_r, Z_r
				0.3576, 0.7152, 0.1192, // X_g, Y_g, Z_g
				0.1805, 0.0722, 0.9505, // X_b, Y_b, Z_b
			],
		};
		let red = cal_rgb.to_rgba(&[1.0, 0.0, 0.0]);
		assert!(red.r() > 0.98 && red.g() < 0.05 && red.b() < 0.05, "red={red:?}");
	}

	#[test]
	fn indexed_and_separation_and_pattern() {
		let indexed = ColorSpace::Indexed {
			base:   Box::new(ColorSpace::DeviceRgb),
			hival:  1,
			lookup: vec![255, 0, 0, 0, 128, 255],
		};
		assert_eq!(indexed.num_components(), 1);
		let c0 = indexed.to_rgba(&[0.0]);
		assert!(close(c0.r(), 1.0, 1e-4) && close(c0.g(), 0.0, 1e-4));
		let c1 = indexed.to_rgba(&[1.0]);
		assert!(
			close(c1.r(), 0.0, 1e-4) && close(c1.g(), 128.0 / 255.0, 1e-4) && close(c1.b(), 1.0, 1e-4)
		);

		let sep_none = ColorSpace::Separation {
			name:      Arc::from("None"),
			alternate: Box::new(ColorSpace::DeviceGray),
			tint:      PdfFunction::identity(),
		};
		assert_eq!(sep_none.to_rgba(&[1.0]), Rgba::TRANSPARENT);

		let sep_spot = ColorSpace::Separation {
			name:      Arc::from("PANTONE 185 C"),
			alternate: Box::new(ColorSpace::DeviceRgb),
			tint:      PdfFunction::exponential(vec![1.0, 1.0, 1.0], vec![0.8, 0.0, 0.2], 1.0),
		};
		assert_eq!(sep_spot.default_color(), vec![1.0]);
		let full = sep_spot.to_rgba(&[1.0]);
		assert!(
			close(full.r(), 0.8, 1e-5) && close(full.g(), 0.0, 1e-5) && close(full.b(), 0.2, 1e-5)
		);
		let half = sep_spot.to_rgba(&[0.5]);
		assert!(
			close(half.r(), 0.9, 1e-5) && close(half.g(), 0.5, 1e-5) && close(half.b(), 0.6, 1e-5)
		);

		let pat = ColorSpace::Pattern { base: Some(Box::new(ColorSpace::DeviceRgb)) };
		assert!(pat.is_pattern());
		assert!(pat.pattern_base().is_some());
		assert_eq!(pat.num_components(), 3);
	}
}
