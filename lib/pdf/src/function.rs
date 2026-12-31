//! PDF function objects (ISO 32000-1 §7.10): Sampled (Type 0), Exponential
//! Interpolation (Type 2), Stitching (Type 3), and PostScript Calculator (Type
//! 4).

use crate::{
	error::{PdfError, Result},
	object::{Dict, Object},
	xref::XRef,
};

/// Maximum nesting depth when parsing recursive (Type 3 stitching) functions.
const MAX_PARSE_DEPTH: usize = 32;
/// Count every materialized child, including repeated indirect references.
const MAX_FUNCTION_NODES: usize = 4096;

/// Maximum total samples allowed in a Type 0 sampled function table.
const MAX_SAMPLED_VALUES: usize = 16 * 1024 * 1024;

/// Maximum execution steps for a Type 4 PostScript calculator invocation.
const MAX_PS_STEPS: usize = 100_000;
/// Procedure calls can nest more deeply than the literal blocks in the source.
const MAX_PS_DEPTH: usize = 64;

/// Maximum operand stack depth for a Type 4 PostScript calculator invocation.
const MAX_PS_STACK: usize = 1024;

/// A parsed PDF function mapping `m` real inputs to `n` real outputs.
#[derive(Clone, Debug)]
pub struct PdfFunction {
	domain:   Vec<(f32, f32)>,
	range:    Option<Vec<(f32, f32)>>,
	out_dims: usize,
	kind:     FunctionKind,
}

#[derive(Clone, Debug)]
enum FunctionKind {
	/// Built-in `/Identity` pass-through function.
	Identity,
	/// Type 0: N-dimensional sampled lookup table with multilinear
	/// interpolation.
	Sampled {
		size:   Vec<usize>,
		stride: Vec<usize>,
		encode: Vec<(f32, f32)>,
		/// Pre-decoded sample values in row-major order (`i_0` varying fastest),
		/// length `product(size) * out_dims`.
		table:  Vec<f32>,
	},
	/// Type 2: Exponential interpolation `C0 + x^N * (C1 - C0)`.
	Exponential { c0: Vec<f32>, c1: Vec<f32>, n: f32 },
	/// Type 3: Piecewise stitching of 1-input sub-functions.
	Stitching { functions: Vec<PdfFunction>, bounds: Vec<f32>, encode: Vec<(f32, f32)> },
	/// Type 4: PostScript Calculator subset VM.
	PostScript {
		/// Block pool; index 0 is the top-level program block.
		blocks: Vec<Vec<PsInstr>>,
	},
	/// Composite array of scalar functions evaluated in parallel (used by
	/// shadings).
	Composite(Vec<PdfFunction>),
}

impl PdfFunction {
	/// Parses a PDF function object (Type 0, 2, 3, or 4, or `/Identity`).
	pub fn parse(obj: &Object, xref: &XRef) -> Result<Self> {
		Self::parse_inner(obj, xref, 0, &mut { MAX_FUNCTION_NODES })
	}

	/// Creates an identity pass-through function (used in unit tests).
	#[cfg(test)]
	pub(crate) fn identity() -> Self {
		Self {
			domain:   vec![(0.0, 1.0)],
			range:    None,
			out_dims: 1,
			kind:     FunctionKind::Identity,
		}
	}

	/// Creates a Type 2 exponential interpolation function on `[0, 1]`.
	#[cfg(test)]
	pub(crate) fn exponential(c0: Vec<f32>, c1: Vec<f32>, n: f32) -> Self {
		let out_dims = c0.len().max(c1.len()).max(1);
		Self {
			domain: vec![(0.0, 1.0)],
			range: None,
			out_dims,
			kind: FunctionKind::Exponential { c0, c1, n },
		}
	}

	/// Combines an array of functions sharing the same input domain into a
	/// single multi-output function (ISO 32000-1 §8.7.4.5.2 shading `/Function`
	/// arrays).
	pub(crate) fn from_array(functions: Vec<Self>) -> Result<Self> {
		if functions.is_empty() {
			return Err(PdfError::InvalidPdf("empty function array".into()));
		}
		if functions.len() == 1 {
			return Ok(functions.into_iter().next().unwrap());
		}
		let domain = functions[0].domain.clone();
		let out_dims = functions.iter().map(Self::output_count).sum();
		Ok(Self { domain, range: None, out_dims, kind: FunctionKind::Composite(functions) })
	}

	/// Parses a shading `/Function` array. Its elements share one node budget,
	/// so a long array cannot multiply the limit.
	pub(crate) fn parse_array(objs: &[Object], xref: &XRef) -> Result<Self> {
		let mut remaining = MAX_FUNCTION_NODES;
		if objs.len() > remaining {
			return Err(PdfError::InvalidPdf("too many PDF functions".into()));
		}
		let mut functions = Vec::with_capacity(objs.len());
		for obj in objs {
			functions.push(Self::parse_inner(obj, xref, 0, &mut remaining)?);
		}
		Self::from_array(functions)
	}

	fn parse_inner(obj: &Object, xref: &XRef, depth: usize, remaining: &mut usize) -> Result<Self> {
		*remaining = remaining
			.checked_sub(1)
			.ok_or_else(|| PdfError::InvalidPdf("too many PDF functions".into()))?;
		if depth > MAX_PARSE_DEPTH {
			return Err(PdfError::InvalidPdf("PDF function nesting too deep".into()));
		}
		let obj_ref = obj.as_ref();
		let resolved = xref.resolve(obj)?;
		if let Some(name) = resolved.as_name() {
			if name == "Identity" {
				return Ok(Self {
					domain:   vec![(0.0, 1.0)],
					range:    None,
					out_dims: 1,
					kind:     FunctionKind::Identity,
				});
			}
			return Err(PdfError::InvalidPdf(format!("unsupported named function /{name}")));
		}

		let (dict, stream) = match resolved.as_ref() {
			Object::Dict(d) => (d, None),
			Object::Stream(s) => (&s.dict, Some(s)),
			_ => return Err(PdfError::InvalidPdf("function object must be a dict or stream".into())),
		};

		let func_type = dict
			.get("FunctionType")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| o.as_i64())
			.ok_or_else(|| PdfError::InvalidPdf("function missing /FunctionType".into()))?;

		let domain = resolve_pairs(dict, "Domain", xref)?
			.filter(|d| !d.is_empty())
			.ok_or_else(|| PdfError::InvalidPdf("function missing /Domain".into()))?;
		let range = resolve_pairs(dict, "Range", xref)?;

		match func_type {
			0 => {
				let stream = stream.ok_or_else(|| {
					PdfError::InvalidPdf("Type 0 sampled function must be a stream".into())
				})?;
				let bytes = xref.resolve_stream_bytes(stream, obj_ref)?;
				Self::parse_type0(dict, domain, range, &bytes, xref)
			},
			2 => Self::parse_type2(dict, domain, range, xref),
			3 => Self::parse_type3(dict, domain, range, xref, depth, remaining),
			4 => {
				let stream = stream.ok_or_else(|| {
					PdfError::InvalidPdf("Type 4 PostScript function must be a stream".into())
				})?;
				let bytes = xref.resolve_stream_bytes(stream, obj_ref)?;
				Self::parse_type4(domain, range, &bytes)
			},
			other => Err(PdfError::InvalidPdf(format!("unsupported /FunctionType {other}"))),
		}
	}

	fn parse_type0(
		dict: &Dict,
		domain: Vec<(f32, f32)>,
		range: Option<Vec<(f32, f32)>>,
		bytes: &[u8],
		xref: &XRef,
	) -> Result<Self> {
		let range = range
			.filter(|r| !r.is_empty())
			.ok_or_else(|| PdfError::InvalidPdf("Type 0 function missing /Range".into()))?;
		let m = domain.len();
		let n = range.len();

		let size_vals = resolve_i64_array(dict, "Size", xref)?
			.ok_or_else(|| PdfError::InvalidPdf("Type 0 function missing /Size".into()))?;
		if size_vals.len() < m {
			return Err(PdfError::InvalidPdf("Type 0 /Size shorter than /Domain".into()));
		}
		let mut size = Vec::with_capacity(m);
		let mut stride = Vec::with_capacity(m);
		let mut total_points: usize = 1;
		for &s in size_vals.iter().take(m) {
			let s = usize::try_from(s)
				.ok()
				.filter(|&v| v > 0)
				.ok_or_else(|| PdfError::InvalidPdf("Type 0 /Size entry must be >= 1".into()))?;
			stride.push(total_points);
			total_points = total_points
				.checked_mul(s)
				.ok_or_else(|| PdfError::InvalidPdf("Type 0 /Size overflow".into()))?;
			size.push(s);
		}
		let total_values = total_points
			.checked_mul(n)
			.filter(|&v| v <= MAX_SAMPLED_VALUES)
			.ok_or_else(|| PdfError::InvalidPdf("Type 0 sample table too large".into()))?;

		let bps = dict
			.get("BitsPerSample")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| o.as_i64())
			.ok_or_else(|| PdfError::InvalidPdf("Type 0 function missing /BitsPerSample".into()))?;
		if !matches!(bps, 1 | 2 | 4 | 8 | 12 | 16 | 24 | 32) {
			return Err(PdfError::InvalidPdf(format!("invalid /BitsPerSample {bps}")));
		}
		let bps = bps as u32;

		let encode = resolve_pairs(dict, "Encode", xref)?
			.filter(|e| e.len() >= m)
			.map_or_else(
				|| {
					size
						.iter()
						.map(|&s| (0.0, s.saturating_sub(1) as f32))
						.collect()
				},
				|mut e| {
					e.truncate(m);
					e
				},
			);

		let decode = resolve_pairs(dict, "Decode", xref)?
			.filter(|d| d.len() >= n)
			.map_or_else(
				|| range.clone(),
				|mut d| {
					d.truncate(n);
					d
				},
			);

		let table = decode_sample_table(bytes, bps, total_values, &decode);
		Ok(Self {
			domain,
			range: Some(range),
			out_dims: n,
			kind: FunctionKind::Sampled { size, stride, encode, table },
		})
	}

	fn parse_type2(
		dict: &Dict,
		domain: Vec<(f32, f32)>,
		range: Option<Vec<(f32, f32)>>,
		xref: &XRef,
	) -> Result<Self> {
		let n = dict
			.get("N")
			.and_then(|o| xref.resolve(o).ok())
			.and_then(|o| o.as_f32())
			.ok_or_else(|| PdfError::InvalidPdf("Type 2 function missing /N".into()))?;
		let mut c0 = resolve_f32_array(dict, "C0", xref)?.unwrap_or_else(|| vec![0.0]);
		let mut c1 = resolve_f32_array(dict, "C1", xref)?.unwrap_or_else(|| vec![1.0]);
		if c0.is_empty() {
			c0.push(0.0);
		}
		if c1.is_empty() {
			c1.push(1.0);
		}
		let out_dims = c0.len().max(c1.len());
		c0.resize(out_dims, 0.0);
		c1.resize(out_dims, 1.0);
		Ok(Self { domain, range, out_dims, kind: FunctionKind::Exponential { c0, c1, n } })
	}

	fn parse_type3(
		dict: &Dict,
		domain: Vec<(f32, f32)>,
		range: Option<Vec<(f32, f32)>>,
		xref: &XRef,
		depth: usize,
		remaining: &mut usize,
	) -> Result<Self> {
		let array = dict
			.get("Functions")
			.map(|obj| xref.resolve(obj))
			.transpose()?;
		let fn_objs = array
			.as_deref()
			.and_then(Object::as_array)
			.filter(|a| !a.is_empty())
			.ok_or_else(|| PdfError::InvalidPdf("Type 3 function missing /Functions".into()))?;
		if fn_objs.len() > *remaining {
			return Err(PdfError::InvalidPdf("too many PDF functions".into()));
		}
		let mut functions = Vec::with_capacity(fn_objs.len());
		for obj in fn_objs {
			functions.push(Self::parse_inner(obj, xref, depth + 1, remaining)?);
		}
		let k = functions.len();
		let mut bounds = resolve_f32_array(dict, "Bounds", xref)?.unwrap_or_default();
		bounds.truncate(k.saturating_sub(1));
		let mut encode = resolve_pairs(dict, "Encode", xref)?.unwrap_or_default();
		while encode.len() < k {
			let sub_dom = functions[encode.len()]
				.domain
				.first()
				.copied()
				.unwrap_or((0.0, 1.0));
			encode.push(sub_dom);
		}
		encode.truncate(k);
		let out_dims = range
			.as_ref()
			.map_or_else(|| functions[0].output_count(), Vec::len);
		Ok(Self {
			domain,
			range,
			out_dims,
			kind: FunctionKind::Stitching { functions, bounds, encode },
		})
	}

	fn parse_type4(
		domain: Vec<(f32, f32)>,
		range: Option<Vec<(f32, f32)>>,
		bytes: &[u8],
	) -> Result<Self> {
		let range = range
			.filter(|r| !r.is_empty())
			.ok_or_else(|| PdfError::InvalidPdf("Type 4 function missing /Range".into()))?;
		let out_dims = range.len();
		let blocks = parse_ps_program(bytes)?;
		Ok(Self { domain, range: Some(range), out_dims, kind: FunctionKind::PostScript { blocks } })
	}

	/// Evaluates the function at `inputs` and returns its output vector.
	pub fn eval(&self, inputs: &[f32]) -> Vec<f32> {
		match &self.kind {
			FunctionKind::Identity => inputs.to_vec(),
			FunctionKind::Composite(funcs) => {
				let mut out = Vec::with_capacity(self.out_dims);
				for f in funcs {
					out.extend(f.eval(inputs));
				}
				out
			},
			FunctionKind::Sampled { size, stride, encode, table } => {
				let out =
					eval_sampled(inputs, &self.domain, size, stride, encode, table, self.out_dims);
				self.clamp_outputs(out)
			},
			FunctionKind::Exponential { c0, c1, n } => {
				let x = self.clamped_input(inputs, 0);
				let t = if (*n - 1.0).abs() < f32::EPSILON {
					x
				} else if x == 0.0 && *n == 0.0 {
					1.0
				} else {
					let p = x.powf(*n);
					if p.is_finite() { p } else { 0.0 }
				};
				let out: Vec<f32> = c0.iter().zip(c1).map(|(&a, &b)| a + t * (b - a)).collect();
				self.clamp_outputs(out)
			},
			FunctionKind::Stitching { functions, bounds, encode } => {
				let (d0, d1) = self.domain.first().copied().unwrap_or((0.0, 1.0));
				let x = self.clamped_input(inputs, 0);
				let mut idx = 0usize;
				while idx < bounds.len() && x >= bounds[idx] {
					idx += 1;
				}
				let idx = idx.min(functions.len().saturating_sub(1));
				let sub_lo = if idx == 0 { d0 } else { bounds[idx - 1] };
				let sub_hi = if idx < bounds.len() { bounds[idx] } else { d1 };
				let (enc_lo, enc_hi) = encode[idx];
				let mapped = interpolate(x, sub_lo, sub_hi, enc_lo, enc_hi);
				let out = functions[idx].eval(&[mapped]);
				self.clamp_outputs(out)
			},
			FunctionKind::PostScript { blocks } => {
				let mut clamped = Vec::with_capacity(self.domain.len());
				for i in 0..self.domain.len() {
					clamped.push(self.clamped_input(inputs, i));
				}
				let out = eval_ps(blocks, &clamped, self.out_dims);
				self.clamp_outputs(out)
			},
		}
	}

	/// Input domain intervals `[(min, max), ...]`, one per input dimension.
	pub fn domain(&self) -> &[(f32, f32)] {
		&self.domain
	}

	/// Number of expected input coordinates (`m`).
	pub const fn input_count(&self) -> usize {
		self.domain.len()
	}

	/// Number of output components (`n`).
	pub const fn output_count(&self) -> usize {
		self.out_dims
	}

	fn clamped_input(&self, inputs: &[f32], index: usize) -> f32 {
		let (lo, hi) = self.domain.get(index).copied().unwrap_or((0.0, 1.0));
		let v = inputs.get(index).copied().unwrap_or(lo);
		let (min, max) = if lo <= hi { (lo, hi) } else { (hi, lo) };
		v.clamp(min, max)
	}

	fn clamp_outputs(&self, mut out: Vec<f32>) -> Vec<f32> {
		if let Some(range) = &self.range {
			out.resize(range.len(), 0.0);
			for (v, &(lo, hi)) in out.iter_mut().zip(range) {
				let (min, max) = if lo <= hi { (lo, hi) } else { (hi, lo) };
				if v.is_finite() {
					*v = v.clamp(min, max);
				} else {
					*v = min;
				}
			}
		}
		out
	}
}

/// Linearly maps `x` from `[x_min, x_max]` to `[y_min, y_max]`.
fn interpolate(x: f32, x_min: f32, x_max: f32, y_min: f32, y_max: f32) -> f32 {
	let denom = x_max - x_min;
	if denom.abs() < f32::EPSILON {
		y_min
	} else {
		y_min + (x - x_min) * (y_max - y_min) / denom
	}
}

/// Unpacks a Type 0 MSB-first packed sample table into pre-decoded `f32`
/// outputs.
fn decode_sample_table(
	bytes: &[u8],
	bps: u32,
	total_values: usize,
	decode: &[(f32, f32)],
) -> Vec<f32> {
	let n = decode.len().max(1);
	let max_sample = ((1u64 << bps) - 1) as f64;
	let mut table = Vec::with_capacity(total_values);
	let mut reader = BitCursor::new(bytes);

	for idx in 0..total_values {
		let raw = reader.read_bits(bps).unwrap_or(0);
		let (d_min, d_max) = decode[idx % n];
		let val = f64::from(d_min) + (raw as f64) * f64::from(d_max - d_min) / max_sample;
		table.push(val as f32);
	}
	table
}

/// Evaluates an N-dimensional Type 0 sampled table using multilinear
/// interpolation.
fn eval_sampled(
	inputs: &[f32],
	domain: &[(f32, f32)],
	size: &[usize],
	stride: &[usize],
	encode: &[(f32, f32)],
	table: &[f32],
	out_dims: usize,
) -> Vec<f32> {
	let m = domain.len();
	let mut lo = Vec::with_capacity(m);
	let mut hi = Vec::with_capacity(m);
	let mut frac = Vec::with_capacity(m);

	for i in 0..m {
		let (d_min, d_max) = domain[i];
		let x = inputs.get(i).copied().unwrap_or(d_min);
		let (c_lo, c_hi) = if d_min <= d_max {
			(d_min, d_max)
		} else {
			(d_max, d_min)
		};
		let x = x.clamp(c_lo, c_hi);

		let (e_min, e_max) = encode[i];
		let max_idx = size[i].saturating_sub(1);
		let e = interpolate(x, d_min, d_max, e_min, e_max).clamp(0.0, max_idx as f32);
		let i_lo = (e.floor() as usize).min(max_idx);
		let i_hi = (i_lo + 1).min(max_idx);
		lo.push(i_lo);
		hi.push(i_hi);
		frac.push(e - i_lo as f32);
	}

	let mut out = vec![0.0f32; out_dims];
	if m <= 16 {
		let corners = 1usize << m;
		for mask in 0..corners {
			let mut weight = 1.0f32;
			let mut point_idx = 0usize;
			for i in 0..m {
				if (mask & (1 << i)) != 0 {
					weight *= frac[i];
					point_idx += hi[i] * stride[i];
				} else {
					weight *= 1.0 - frac[i];
					point_idx += lo[i] * stride[i];
				}
			}
			if weight == 0.0 {
				continue;
			}
			let base = point_idx * out_dims;
			if base + out_dims <= table.len() {
				for j in 0..out_dims {
					out[j] += weight * table[base + j];
				}
			}
		}
	} else {
		// Nearest-neighbor fallback for extreme dimensionality (> 16).
		let mut point_idx = 0usize;
		for i in 0..m {
			let idx = if frac[i] >= 0.5 { hi[i] } else { lo[i] };
			point_idx += idx * stride[i];
		}
		let base = point_idx * out_dims;
		if base + out_dims <= table.len() {
			out.copy_from_slice(&table[base..base + out_dims]);
		}
	}
	out
}

/// MSB-first bit reader for packed Type 0 sample tables.
struct BitCursor<'a> {
	data:     &'a [u8],
	byte_pos: usize,
	buf:      u64,
	bits:     u32,
}

impl<'a> BitCursor<'a> {
	const fn new(data: &'a [u8]) -> Self {
		Self { data, byte_pos: 0, buf: 0, bits: 0 }
	}

	fn read_bits(&mut self, count: u32) -> Option<u64> {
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
}

// ---------------------------------------------------------------------------
// Type 4: PostScript Calculator VM (ISO 32000-1 §7.10.5)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum PsInstr {
	PushInt(i32),
	PushReal(f64),
	PushBool(bool),
	PushBlock(usize),
	Op(PsOp),
}

#[derive(Clone, Copy, Debug)]
enum PsOp {
	// Arithmetic
	Abs,
	Add,
	Atan,
	Ceiling,
	Cos,
	Cvi,
	Cvr,
	Div,
	Exp,
	Floor,
	Idiv,
	Ln,
	Log,
	Mod,
	Mul,
	Neg,
	Round,
	Sin,
	Sqrt,
	Sub,
	Truncate,
	// Relational, boolean & bitwise
	And,
	Bitshift,
	Eq,
	Ge,
	Gt,
	Le,
	Lt,
	Ne,
	Not,
	Or,
	Xor,
	// Conditional
	If,
	IfElse,
	// Stack
	Copy,
	Dup,
	Exch,
	Index,
	Pop,
	Roll,
}

#[derive(Clone, Copy, Debug)]
enum PsVal {
	Int(i32),
	Real(f64),
	Bool(bool),
	Block(usize),
}

impl PsVal {
	fn as_f64(self) -> f64 {
		match self {
			Self::Int(i) => f64::from(i),
			Self::Real(r) => r,
			Self::Bool(b) => {
				if b {
					1.0
				} else {
					0.0
				}
			},
			Self::Block(_) => 0.0,
		}
	}

	fn as_i32(self) -> i32 {
		match self {
			Self::Int(i) => i,
			Self::Real(r) => {
				if r.is_finite() {
					r.trunc().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
				} else {
					0
				}
			},
			Self::Bool(b) => i32::from(b),
			Self::Block(_) => 0,
		}
	}
}

/// Parses a PostScript Type 4 function stream `{ ... }` into a pool of
/// instruction blocks.
fn parse_ps_program(bytes: &[u8]) -> Result<Vec<Vec<PsInstr>>> {
	let mut pos = 0usize;
	let mut blocks: Vec<Vec<PsInstr>> = Vec::new();
	skip_ps_ws(bytes, &mut pos);
	if bytes.get(pos) != Some(&b'{') {
		return Err(PdfError::InvalidPdf("Type 4 function must begin with '{'".into()));
	}
	pos += 1;
	let root = parse_ps_block(bytes, &mut pos, &mut blocks, 0)?;
	// Ensure block 0 is the root block.
	if root != 0 {
		blocks.swap(0, root);
	}
	Ok(blocks)
}

fn parse_ps_block(
	bytes: &[u8],
	pos: &mut usize,
	blocks: &mut Vec<Vec<PsInstr>>,
	depth: usize,
) -> Result<usize> {
	if depth > MAX_PS_DEPTH {
		return Err(PdfError::InvalidPdf("Type 4 PostScript block nesting too deep".into()));
	}
	let block_id = blocks.len();
	blocks.push(Vec::new());
	let mut instrs = Vec::new();

	loop {
		skip_ps_ws(bytes, pos);
		let Some(&b) = bytes.get(*pos) else {
			return Err(PdfError::InvalidPdf("unterminated '{' in Type 4 function".into()));
		};
		if b == b'}' {
			*pos += 1;
			break;
		}
		if b == b'{' {
			*pos += 1;
			let child = parse_ps_block(bytes, pos, blocks, depth + 1)?;
			instrs.push(PsInstr::PushBlock(child));
			continue;
		}
		let start = *pos;
		while let Some(&c) = bytes.get(*pos) {
			if is_ps_ws(c) || matches!(c, b'{' | b'}' | b'%') {
				break;
			}
			*pos += 1;
		}
		let tok = std::str::from_utf8(&bytes[start..*pos])
			.map_err(|_| PdfError::InvalidPdf("non-UTF-8 token in Type 4 function".into()))?;
		instrs.push(parse_ps_token(tok)?);
	}

	blocks[block_id] = instrs;
	Ok(block_id)
}

fn parse_ps_token(tok: &str) -> Result<PsInstr> {
	let instr = match tok {
		"abs" => PsInstr::Op(PsOp::Abs),
		"add" => PsInstr::Op(PsOp::Add),
		"atan" => PsInstr::Op(PsOp::Atan),
		"ceiling" => PsInstr::Op(PsOp::Ceiling),
		"cos" => PsInstr::Op(PsOp::Cos),
		"cvi" => PsInstr::Op(PsOp::Cvi),
		"cvr" => PsInstr::Op(PsOp::Cvr),
		"div" => PsInstr::Op(PsOp::Div),
		"exp" => PsInstr::Op(PsOp::Exp),
		"floor" => PsInstr::Op(PsOp::Floor),
		"idiv" => PsInstr::Op(PsOp::Idiv),
		"ln" => PsInstr::Op(PsOp::Ln),
		"log" => PsInstr::Op(PsOp::Log),
		"mod" => PsInstr::Op(PsOp::Mod),
		"mul" => PsInstr::Op(PsOp::Mul),
		"neg" => PsInstr::Op(PsOp::Neg),
		"round" => PsInstr::Op(PsOp::Round),
		"sin" => PsInstr::Op(PsOp::Sin),
		"sqrt" => PsInstr::Op(PsOp::Sqrt),
		"sub" => PsInstr::Op(PsOp::Sub),
		"truncate" => PsInstr::Op(PsOp::Truncate),
		"and" => PsInstr::Op(PsOp::And),
		"bitshift" => PsInstr::Op(PsOp::Bitshift),
		"eq" => PsInstr::Op(PsOp::Eq),
		"false" => PsInstr::PushBool(false),
		"ge" => PsInstr::Op(PsOp::Ge),
		"gt" => PsInstr::Op(PsOp::Gt),
		"le" => PsInstr::Op(PsOp::Le),
		"lt" => PsInstr::Op(PsOp::Lt),
		"ne" => PsInstr::Op(PsOp::Ne),
		"not" => PsInstr::Op(PsOp::Not),
		"or" => PsInstr::Op(PsOp::Or),
		"true" => PsInstr::PushBool(true),
		"xor" => PsInstr::Op(PsOp::Xor),
		"if" => PsInstr::Op(PsOp::If),
		"ifelse" => PsInstr::Op(PsOp::IfElse),
		"copy" => PsInstr::Op(PsOp::Copy),
		"dup" => PsInstr::Op(PsOp::Dup),
		"exch" => PsInstr::Op(PsOp::Exch),
		"index" => PsInstr::Op(PsOp::Index),
		"pop" => PsInstr::Op(PsOp::Pop),
		"roll" => PsInstr::Op(PsOp::Roll),
		_ => {
			if let Ok(i) = tok.parse::<i32>() {
				PsInstr::PushInt(i)
			} else if let Ok(r) = tok.parse::<f64>() {
				PsInstr::PushReal(r)
			} else {
				return Err(PdfError::InvalidPdf(format!("unknown Type 4 operator '{tok}'")));
			}
		},
	};
	Ok(instr)
}

const fn is_ps_ws(b: u8) -> bool {
	matches!(b, 0x00 | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn skip_ps_ws(bytes: &[u8], pos: &mut usize) {
	while let Some(&b) = bytes.get(*pos) {
		if is_ps_ws(b) {
			*pos += 1;
		} else if b == b'%' {
			*pos += 1;
			while let Some(&c) = bytes.get(*pos) {
				*pos += 1;
				if c == b'\n' || c == b'\r' {
					break;
				}
			}
		} else {
			break;
		}
	}
}

/// Runs a compiled Type 4 PostScript calculator program with a strict step
/// budget.
fn eval_ps(blocks: &[Vec<PsInstr>], inputs: &[f32], out_dims: usize) -> Vec<f32> {
	let mut stack: Vec<PsVal> = Vec::with_capacity(inputs.len() + 16);
	for &x in inputs {
		stack.push(PsVal::Real(f64::from(x)));
	}
	let mut steps = 0usize;
	if !blocks.is_empty() {
		exec_ps_block(blocks, 0, &mut stack, &mut steps, 0);
	}
	let mut out = vec![0.0f32; out_dims];
	let avail = stack.len();
	let start = avail.saturating_sub(out_dims);
	let offset = out_dims.saturating_sub(avail);
	for (i, val) in stack[start..].iter().enumerate() {
		let f = val.as_f64() as f32;
		out[offset + i] = if f.is_finite() { f } else { 0.0 };
	}
	out
}

fn exec_ps_block(
	blocks: &[Vec<PsInstr>],
	block_id: usize,
	stack: &mut Vec<PsVal>,
	steps: &mut usize,
	depth: usize,
) {
	if depth > MAX_PS_DEPTH {
		*steps = MAX_PS_STEPS;
		return;
	}
	let Some(instrs) = blocks.get(block_id) else {
		return;
	};
	for &instr in instrs {
		*steps += 1;
		if *steps > MAX_PS_STEPS {
			tracing::debug!("Type 4 PostScript function hit step budget ({MAX_PS_STEPS})");
			return;
		}
		match instr {
			PsInstr::PushInt(v) => push_checked(stack, PsVal::Int(v)),
			PsInstr::PushReal(v) => push_checked(stack, PsVal::Real(v)),
			PsInstr::PushBool(v) => push_checked(stack, PsVal::Bool(v)),
			PsInstr::PushBlock(id) => push_checked(stack, PsVal::Block(id)),
			PsInstr::Op(op) => exec_ps_op(blocks, op, stack, steps, depth),
		}
	}
}

fn push_checked(stack: &mut Vec<PsVal>, val: PsVal) {
	if stack.len() < MAX_PS_STACK {
		stack.push(val);
	}
}

fn exec_ps_op(
	blocks: &[Vec<PsInstr>],
	op: PsOp,
	stack: &mut Vec<PsVal>,
	steps: &mut usize,
	depth: usize,
) {
	match op {
		PsOp::Abs => {
			let Some(a) = stack.pop() else { return };
			let res = match a {
				PsVal::Int(i) => i
					.checked_abs()
					.map_or_else(|| PsVal::Real(f64::from(i).abs()), PsVal::Int),
				_ => PsVal::Real(a.as_f64().abs()),
			};
			push_checked(stack, res);
		},
		PsOp::Add => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let res = match (a, b) {
				(PsVal::Int(x), PsVal::Int(y)) => x
					.checked_add(y)
					.map_or_else(|| PsVal::Real(f64::from(x) + f64::from(y)), PsVal::Int),
				_ => PsVal::Real(a.as_f64() + b.as_f64()),
			};
			push_checked(stack, res);
		},
		PsOp::Sub => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let res = match (a, b) {
				(PsVal::Int(x), PsVal::Int(y)) => x
					.checked_sub(y)
					.map_or_else(|| PsVal::Real(f64::from(x) - f64::from(y)), PsVal::Int),
				_ => PsVal::Real(a.as_f64() - b.as_f64()),
			};
			push_checked(stack, res);
		},
		PsOp::Mul => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let res = match (a, b) {
				(PsVal::Int(x), PsVal::Int(y)) => x
					.checked_mul(y)
					.map_or_else(|| PsVal::Real(f64::from(x) * f64::from(y)), PsVal::Int),
				_ => PsVal::Real(a.as_f64() * b.as_f64()),
			};
			push_checked(stack, res);
		},
		PsOp::Div => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let den = b.as_f64();
			let q = if den == 0.0 { 0.0 } else { a.as_f64() / den };
			push_checked(stack, PsVal::Real(q));
		},
		PsOp::Idiv => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let den = b.as_i32();
			let q = if den == 0 {
				0
			} else {
				a.as_i32().wrapping_div(den)
			};
			push_checked(stack, PsVal::Int(q));
		},
		PsOp::Mod => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let den = b.as_i32();
			let r = if den == 0 {
				0
			} else {
				a.as_i32().wrapping_rem(den)
			};
			push_checked(stack, PsVal::Int(r));
		},
		PsOp::Neg => {
			let Some(a) = stack.pop() else { return };
			let res = match a {
				PsVal::Int(i) => i
					.checked_neg()
					.map_or_else(|| PsVal::Real(-f64::from(i)), PsVal::Int),
				_ => PsVal::Real(-a.as_f64()),
			};
			push_checked(stack, res);
		},
		PsOp::Ceiling => {
			let Some(a) = stack.pop() else { return };
			let res = match a {
				PsVal::Int(i) => PsVal::Int(i),
				_ => PsVal::Real(a.as_f64().ceil()),
			};
			push_checked(stack, res);
		},
		PsOp::Floor => {
			let Some(a) = stack.pop() else { return };
			let res = match a {
				PsVal::Int(i) => PsVal::Int(i),
				_ => PsVal::Real(a.as_f64().floor()),
			};
			push_checked(stack, res);
		},
		PsOp::Round => {
			// PostScript `round` rounds half toward +infinity: `floor(x + 0.5)`.
			let Some(a) = stack.pop() else { return };
			let res = match a {
				PsVal::Int(i) => PsVal::Int(i),
				_ => PsVal::Real((a.as_f64() + 0.5).floor()),
			};
			push_checked(stack, res);
		},
		PsOp::Truncate => {
			let Some(a) = stack.pop() else { return };
			let res = match a {
				PsVal::Int(i) => PsVal::Int(i),
				_ => PsVal::Real(a.as_f64().trunc()),
			};
			push_checked(stack, res);
		},
		PsOp::Cvi => {
			let Some(a) = stack.pop() else { return };
			push_checked(stack, PsVal::Int(a.as_i32()));
		},
		PsOp::Cvr => {
			let Some(a) = stack.pop() else { return };
			push_checked(stack, PsVal::Real(a.as_f64()));
		},
		PsOp::Sqrt => {
			let Some(a) = stack.pop() else { return };
			let v = a.as_f64();
			push_checked(stack, PsVal::Real(if v >= 0.0 { v.sqrt() } else { 0.0 }));
		},
		PsOp::Exp => {
			let (Some(exp), Some(base)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let r = base.as_f64().powf(exp.as_f64());
			push_checked(stack, PsVal::Real(if r.is_finite() { r } else { 0.0 }));
		},
		PsOp::Ln => {
			let Some(a) = stack.pop() else { return };
			let v = a.as_f64();
			push_checked(stack, PsVal::Real(if v > 0.0 { v.ln() } else { 0.0 }));
		},
		PsOp::Log => {
			// PostScript `log` is base-10 logarithm.
			let Some(a) = stack.pop() else { return };
			let v = a.as_f64();
			push_checked(stack, PsVal::Real(if v > 0.0 { v.log10() } else { 0.0 }));
		},
		PsOp::Sin => {
			let Some(a) = stack.pop() else { return };
			push_checked(stack, PsVal::Real(a.as_f64().to_radians().sin()));
		},
		PsOp::Cos => {
			let Some(a) = stack.pop() else { return };
			push_checked(stack, PsVal::Real(a.as_f64().to_radians().cos()));
		},
		PsOp::Atan => {
			// PostScript `num den atan` -> angle in degrees in `[0, 360)`.
			let (Some(den), Some(num)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let mut deg = num.as_f64().atan2(den.as_f64()).to_degrees();
			if deg < 0.0 {
				deg += 360.0;
			}
			push_checked(stack, PsVal::Real(deg));
		},
		PsOp::And => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let res = match (a, b) {
				(PsVal::Bool(x), PsVal::Bool(y)) => PsVal::Bool(x && y),
				_ => PsVal::Int(a.as_i32() & b.as_i32()),
			};
			push_checked(stack, res);
		},
		PsOp::Or => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let res = match (a, b) {
				(PsVal::Bool(x), PsVal::Bool(y)) => PsVal::Bool(x || y),
				_ => PsVal::Int(a.as_i32() | b.as_i32()),
			};
			push_checked(stack, res);
		},
		PsOp::Xor => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let res = match (a, b) {
				(PsVal::Bool(x), PsVal::Bool(y)) => PsVal::Bool(x ^ y),
				_ => PsVal::Int(a.as_i32() ^ b.as_i32()),
			};
			push_checked(stack, res);
		},
		PsOp::Not => {
			let Some(a) = stack.pop() else { return };
			let res = match a {
				PsVal::Bool(x) => PsVal::Bool(!x),
				_ => PsVal::Int(!a.as_i32()),
			};
			push_checked(stack, res);
		},
		PsOp::Bitshift => {
			let (Some(shift), Some(val)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let shift = shift.as_i32();
			let bits = val.as_i32() as u32;
			let shifted = if shift >= 32 || shift <= -32 {
				0
			} else if shift >= 0 {
				bits << (shift as u32)
			} else {
				bits >> ((-shift) as u32)
			};
			push_checked(stack, PsVal::Int(shifted as i32));
		},
		PsOp::Eq => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let eq = match (a, b) {
				(PsVal::Bool(x), PsVal::Bool(y)) => x == y,
				_ => a.as_f64() == b.as_f64(),
			};
			push_checked(stack, PsVal::Bool(eq));
		},
		PsOp::Ne => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let ne = match (a, b) {
				(PsVal::Bool(x), PsVal::Bool(y)) => x != y,
				_ => a.as_f64() != b.as_f64(),
			};
			push_checked(stack, PsVal::Bool(ne));
		},
		PsOp::Ge => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			push_checked(stack, PsVal::Bool(a.as_f64() >= b.as_f64()));
		},
		PsOp::Gt => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			push_checked(stack, PsVal::Bool(a.as_f64() > b.as_f64()));
		},
		PsOp::Le => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			push_checked(stack, PsVal::Bool(a.as_f64() <= b.as_f64()));
		},
		PsOp::Lt => {
			let (Some(b), Some(a)) = (stack.pop(), stack.pop()) else {
				return;
			};
			push_checked(stack, PsVal::Bool(a.as_f64() < b.as_f64()));
		},
		PsOp::If => {
			let (Some(proc_val), Some(cond)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let take = match cond {
				PsVal::Bool(b) => b,
				_ => cond.as_f64() != 0.0,
			};
			if take && let PsVal::Block(id) = proc_val {
				exec_ps_block(blocks, id, stack, steps, depth + 1);
			}
		},
		PsOp::IfElse => {
			let (Some(else_val), Some(then_val), Some(cond)) = (stack.pop(), stack.pop(), stack.pop())
			else {
				return;
			};
			let take = match cond {
				PsVal::Bool(b) => b,
				_ => cond.as_f64() != 0.0,
			};
			let target = if take { then_val } else { else_val };
			if let PsVal::Block(id) = target {
				exec_ps_block(blocks, id, stack, steps, depth + 1);
			}
		},
		PsOp::Pop => {
			stack.pop();
		},
		PsOp::Dup => {
			if let Some(&top) = stack.last() {
				push_checked(stack, top);
			}
		},
		PsOp::Exch => {
			let len = stack.len();
			if len >= 2 {
				stack.swap(len - 1, len - 2);
			}
		},
		PsOp::Copy => {
			let Some(n_val) = stack.pop() else { return };
			let Ok(n) = usize::try_from(n_val.as_i32()) else {
				return;
			};
			if n == 0 || n > stack.len() || stack.len() + n > MAX_PS_STACK {
				return;
			}
			let start = stack.len() - n;
			for i in start..start + n {
				let v = stack[i];
				stack.push(v);
			}
		},
		PsOp::Index => {
			let Some(n_val) = stack.pop() else { return };
			let Ok(n) = usize::try_from(n_val.as_i32()) else {
				return;
			};
			if n < stack.len() {
				let v = stack[stack.len() - 1 - n];
				push_checked(stack, v);
			}
		},
		PsOp::Roll => {
			let (Some(j_val), Some(n_val)) = (stack.pop(), stack.pop()) else {
				return;
			};
			let Ok(n) = usize::try_from(n_val.as_i32()) else {
				return;
			};
			if n == 0 || n > stack.len() {
				return;
			}
			let j = j_val.as_i32().rem_euclid(n as i32) as usize;
			let start = stack.len() - n;
			stack[start..].rotate_right(j);
		},
	}
}

// ---------------------------------------------------------------------------
// Dictionary numeric array helpers
// ---------------------------------------------------------------------------

fn resolve_f32_array(dict: &Dict, key: &str, xref: &XRef) -> Result<Option<Vec<f32>>> {
	let Some(obj) = dict.get(key) else {
		return Ok(None);
	};
	let Some(arr) = xref.resolve_array(obj)? else {
		return Ok(None);
	};
	let mut out = Vec::with_capacity(arr.len());
	for item in &arr {
		let v = match item {
			Object::Reference(_) => xref.resolve(item)?.as_f32(),
			other => other.as_f32(),
		};
		if let Some(f) = v {
			out.push(f);
		}
	}
	Ok(Some(out))
}

fn resolve_i64_array(dict: &Dict, key: &str, xref: &XRef) -> Result<Option<Vec<i64>>> {
	let Some(obj) = dict.get(key) else {
		return Ok(None);
	};
	let Some(arr) = xref.resolve_array(obj)? else {
		return Ok(None);
	};
	let mut out = Vec::with_capacity(arr.len());
	for item in &arr {
		let v = match item {
			Object::Reference(_) => xref.resolve(item)?.as_i64(),
			other => other.as_i64(),
		};
		if let Some(i) = v {
			out.push(i);
		}
	}
	Ok(Some(out))
}

fn resolve_pairs(dict: &Dict, key: &str, xref: &XRef) -> Result<Option<Vec<(f32, f32)>>> {
	let Some(vals) = resolve_f32_array(dict, key, xref)? else {
		return Ok(None);
	};
	let pairs = vals
		.as_chunks::<2>()
		.0
		.iter()
		.map(|c| (c[0], c[1]))
		.collect();
	Ok(Some(pairs))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn approx(a: f32, b: f32, eps: f32) -> bool {
		(a - b).abs() <= eps
	}

	#[test]
	fn type0_sampled_1d_and_2d_multilinear() {
		// 1D 8-bit table with 3 samples: [0, 128, 255] mapping to [0.0, 1.0].
		let bytes = [0u8, 128, 255];
		let decode = vec![(0.0, 1.0)];
		let table = decode_sample_table(&bytes, 8, 3, &decode);
		let f1 = PdfFunction {
			domain:   vec![(0.0, 1.0)],
			range:    Some(vec![(0.0, 1.0)]),
			out_dims: 1,
			kind:     FunctionKind::Sampled {
				size: vec![3],
				stride: vec![1],
				encode: vec![(0.0, 2.0)],
				table,
			},
		};
		assert!(approx(f1.eval(&[0.0])[0], 0.0, 1e-4));
		assert!(approx(f1.eval(&[0.5])[0], 128.0 / 255.0, 1e-4));
		assert!(approx(f1.eval(&[1.0])[0], 1.0, 1e-4));
		assert!(approx(f1.eval(&[0.25])[0], 64.0 / 255.0, 1e-4));

		// 2D 4-bit table (2x2), first input varies fastest:
		// (0,0)=0, (1,0)=15, (0,1)=0, (1,1)=15 -> f(x, y) = x
		let bytes2 = [0x0f, 0x0f];
		let table2 = decode_sample_table(&bytes2, 4, 4, &[(0.0, 1.0)]);
		let f2 = PdfFunction {
			domain:   vec![(0.0, 1.0), (0.0, 1.0)],
			range:    Some(vec![(0.0, 1.0)]),
			out_dims: 1,
			kind:     FunctionKind::Sampled {
				size:   vec![2, 2],
				stride: vec![1, 2],
				encode: vec![(0.0, 1.0), (0.0, 1.0)],
				table:  table2,
			},
		};
		assert!(approx(f2.eval(&[0.25, 0.75])[0], 0.25, 1e-4));
		assert!(approx(f2.eval(&[0.8, 0.1])[0], 0.8, 1e-4));
	}

	#[test]
	fn type2_exponential_interpolation() {
		let f = PdfFunction {
			domain:   vec![(0.0, 1.0)],
			range:    Some(vec![(0.0, 1.0), (0.0, 1.0)]),
			out_dims: 2,
			kind:     FunctionKind::Exponential { c0: vec![0.0, 1.0], c1: vec![1.0, 0.0], n: 2.0 },
		};
		assert_eq!(f.input_count(), 1);
		assert_eq!(f.output_count(), 2);
		let mid = f.eval(&[0.5]);
		assert!(approx(mid[0], 0.25, 1e-6));
		assert!(approx(mid[1], 0.75, 1e-6));
		// Clamping outside domain
		let below = f.eval(&[-2.0]);
		assert!(approx(below[0], 0.0, 1e-6));
		assert!(approx(below[1], 1.0, 1e-6));
	}

	#[test]
	fn stitching_functions_share_one_node_limit_across_siblings() {
		let data = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n%%EOF\n";
		let xref = XRef::parse(std::sync::Arc::from(data.as_slice()), "").unwrap();
		let pair = |child: Object| {
			let mut dict = Dict::new();
			dict.insert("FunctionType", Object::Int(3));
			dict.insert("Domain", Object::Array(vec![Object::Int(0), Object::Int(1)]));
			dict.insert("Functions", Object::Array(vec![child.clone(), child]));
			Object::Dict(dict)
		};
		let tree = pair(pair(Object::Name("Identity".into())));
		assert!(matches!(
			PdfFunction::parse_inner(&tree, &xref, 0, &mut 6),
			Err(PdfError::InvalidPdf(_))
		));
		assert_eq!(
			PdfFunction::parse_inner(&tree, &xref, 0, &mut 7)
				.unwrap()
				.output_count(),
			1
		);
	}

	#[test]
	fn type3_stitching_piecewise() {
		let left = PdfFunction {
			domain:   vec![(0.0, 1.0)],
			range:    None,
			out_dims: 1,
			kind:     FunctionKind::Exponential { c0: vec![0.0], c1: vec![0.5], n: 1.0 },
		};
		let right = PdfFunction {
			domain:   vec![(0.0, 1.0)],
			range:    None,
			out_dims: 1,
			kind:     FunctionKind::Exponential { c0: vec![0.5], c1: vec![1.0], n: 1.0 },
		};
		let stitched = PdfFunction {
			domain:   vec![(0.0, 1.0)],
			range:    Some(vec![(0.0, 1.0)]),
			out_dims: 1,
			kind:     FunctionKind::Stitching {
				functions: vec![left, right],
				bounds:    vec![0.25],
				encode:    vec![(0.0, 1.0), (0.0, 1.0)],
			},
		};
		assert!(approx(stitched.eval(&[0.125])[0], 0.25, 1e-6));
		assert!(approx(stitched.eval(&[0.25])[0], 0.5, 1e-6));
		assert!(approx(stitched.eval(&[0.625])[0], 0.75, 1e-6));
	}

	#[test]
	fn type4_calls_obey_the_depth_limit_at_runtime() {
		for source in [b"{true {7} if 9}".as_slice(), b"{false {1} {7} ifelse 9}"] {
			let blocks = parse_ps_program(source).unwrap();
			let mut stack = Vec::new();
			exec_ps_block(&blocks, 0, &mut stack, &mut 0, MAX_PS_DEPTH - 1);
			assert!(matches!(stack.as_slice(), [PsVal::Int(7), PsVal::Int(9)]));
			stack.clear();
			exec_ps_block(&blocks, 0, &mut stack, &mut 0, MAX_PS_DEPTH);
			assert!(stack.is_empty());
		}
	}

	#[test]
	fn type4_postscript_calculator_ops_and_control_flow() {
		// Computes `(x > 0.5) ? (1 - x) : (x * 2)` and tests comments, trig,
		// stack ops.
		let src = b"{ % piecewise\n dup 0.5 gt { 1.0 exch sub } { 2.0 mul } ifelse }";
		let f = PdfFunction::parse_type4(vec![(0.0, 1.0)], Some(vec![(0.0, 1.0)]), src).unwrap();
		assert!(approx(f.eval(&[0.25])[0], 0.5, 1e-6));
		assert!(approx(f.eval(&[0.75])[0], 0.25, 1e-6));

		// Test atan (degrees in [0, 360)), sin, cos, log (base 10), roll, index,
		// copy, bitshift.
		let trig = b"{ pop 90 sin 0 cos add 100 log add -1 0 atan 270 eq { 1 } { 0 } ifelse add }";
		let f_trig =
			PdfFunction::parse_type4(vec![(0.0, 1.0)], Some(vec![(0.0, 10.0)]), trig).unwrap();
		// sin(90)=1 + cos(0)=1 + log10(100)=2 + (atan2(-1,0)=270 -> 1) = 5
		assert!(approx(f_trig.eval(&[0.0])[0], 5.0, 1e-5));

		// Test roll: `1 2 3 3 1 roll` => `3 1 2` (top is 2).
		let roll_src = b"{ pop 1 2 3 3 1 roll pop pop }";
		let f_roll =
			PdfFunction::parse_type4(vec![(0.0, 1.0)], Some(vec![(0.0, 10.0)]), roll_src).unwrap();
		assert!(approx(f_roll.eval(&[0.0])[0], 3.0, 1e-6));

		// Test bitshift and bitwise ops: `(1 << 4) | 3 = 19`.
		let bits_src = b"{ pop 1 4 bitshift 3 or }";
		let f_bits =
			PdfFunction::parse_type4(vec![(0.0, 1.0)], Some(vec![(0.0, 100.0)]), bits_src).unwrap();
		assert!(approx(f_bits.eval(&[0.0])[0], 19.0, 1e-6));
	}
}
