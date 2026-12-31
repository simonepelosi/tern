//! `EXT_meshopt_compression` / `KHR_meshopt_compression` buffer view
//! decoding (Appendix A bitstreams, Appendix B filters): the attribute codec
//! (versions 0 and 1 with control and channel modes), the triangle codec, the
//! index sequence codec, and the octahedral, quaternion, exponential and
//! color filters. Every read is bounds-checked; output grows block by block
//! so a lying `count` fails before it allocates more than the stream backs.

use stencil_math::Vec3;

/// Elements in an attribute group.
const GROUP: usize = 16;

/// Decodes an attribute stream (mode 0) into `count` elements of `stride`
/// bytes.
pub fn attributes(data: &[u8], count: usize, stride: usize) -> Option<Vec<u8>> {
	if stride == 0 || stride > 256 || !stride.is_multiple_of(4) {
		return None;
	}
	let (&header, _) = data.split_first()?;
	if header & 0xf0 != 0xa0 {
		return None;
	}
	let version = header & 0x0f;
	if version > 1 {
		return None;
	}
	let tail_size = stride + if version == 0 { 0 } else { stride / 4 };
	let tail_min = if version == 0 { 32 } else { 24 };
	let tail_pad = tail_size.max(tail_min);
	if data.len() < 1 + tail_pad {
		return None;
	}
	let tail = &data[data.len() - tail_size..];
	let mut last = [0u8; 256];
	last[..stride].copy_from_slice(&tail[..stride]);
	let channels = &tail[stride..];
	let body = &data[1..data.len() - tail_pad];
	let block_max = ((8192 / stride) & !(GROUP - 1)).min(256);
	let mut out = Vec::new();
	let mut at = 0;
	let mut done = 0;
	// One byte position's deltas for a block, all four positions of a
	// channel side by side.
	let mut deltas = [0u8; 256 * 4];
	while done < count {
		let n = block_max.min(count - done);
		let aligned = n.div_ceil(GROUP) * GROUP;
		let control_size = if version == 0 { 0 } else { stride / 4 };
		let control = body.get(at..at + control_size)?;
		at += control_size;
		let start = out.len();
		out.resize(start + n * stride, 0);
		let block = &mut out[start..];
		for k in (0..stride).step_by(4) {
			let control_byte = if version == 0 { 0 } else { control[k / 4] };
			for j in 0..4 {
				let target = &mut deltas[j * n..(j + 1) * n];
				match (control_byte >> (j * 2)) & 3 {
					3 if version == 1 => {
						target.copy_from_slice(body.get(at..at + n)?);
						at += n;
					},
					2 if version == 1 => target.fill(0),
					mode => {
						let bits: [u8; 4] = match (version, mode) {
							(0, _) => [0, 2, 4, 8],
							(_, 0) => [0, 1, 2, 4],
							_ => [1, 2, 4, 8],
						};
						at = bytes(body, at, target, aligned, bits)?;
					},
				}
			}
			let channel = if version == 0 { 0 } else { channels[k / 4] };
			let previous = &mut last[k..k + 4];
			match channel & 0x0f {
				0 => {
					for (j, p) in previous.iter_mut().enumerate() {
						let mut v = *p;
						for i in 0..n {
							let d = deltas[j * n + i];
							v = v.wrapping_add((d >> 1) ^ (d & 1).wrapping_neg());
							block[i * stride + k + j] = v;
						}
						*p = v;
					}
				},
				1 => {
					for half in 0..2 {
						let o = half * 2;
						let mut v = u16::from_le_bytes([previous[o], previous[o + 1]]);
						for i in 0..n {
							let d = u16::from_le_bytes([deltas[o * n + i], deltas[(o + 1) * n + i]]);
							v = v.wrapping_add((d >> 1) ^ (d & 1).wrapping_neg());
							block[i * stride + k + o..i * stride + k + o + 2]
								.copy_from_slice(&v.to_le_bytes());
						}
						previous[o..o + 2].copy_from_slice(&v.to_le_bytes());
					}
				},
				2 => {
					let rotation = (32 - u32::from(channel >> 4)) & 31;
					let mut v = u32::from_le_bytes([previous[0], previous[1], previous[2], previous[3]]);
					for i in 0..n {
						let d = u32::from_le_bytes([
							deltas[i],
							deltas[n + i],
							deltas[2 * n + i],
							deltas[3 * n + i],
						]);
						v ^= d.rotate_left(rotation);
						block[i * stride + k..i * stride + k + 4].copy_from_slice(&v.to_le_bytes());
					}
					previous.copy_from_slice(&v.to_le_bytes());
				},
				_ => return None,
			}
			if channel & 0x0f != 2 && channel >> 4 != 0 {
				return None;
			}
		}
		done += n;
	}
	(at == body.len()).then_some(out)
}

/// Decodes one byte position's `aligned` deltas from `data[at..]` into
/// `target` (its first `target.len()` of them): header bits, then a group
/// per 16 elements in the bit widths `bits` the header picks. Returns the
/// position after.
fn bytes(
	data: &[u8],
	mut at: usize,
	target: &mut [u8],
	aligned: usize,
	bits: [u8; 4],
) -> Option<usize> {
	let groups = aligned / GROUP;
	let header = data.get(at..at + groups.div_ceil(4))?;
	at += header.len();
	let mut group = [0u8; GROUP];
	for g in 0..groups {
		let mode = (header[g / 4] >> ((g % 4) * 2)) & 3;
		let width = bits[usize::from(mode)];
		at = bytes_group(data, at, &mut group, width)?;
		let from = g * GROUP;
		if from < target.len() {
			let to = (from + GROUP).min(target.len());
			target[from..to].copy_from_slice(&group[..to - from]);
		}
	}
	Some(at)
}

/// Decodes one group of 16 deltas `width` bits each (sentinel values
/// followed by explicit bytes). Returns the position after.
fn bytes_group(data: &[u8], at: usize, group: &mut [u8; GROUP], width: u8) -> Option<usize> {
	match width {
		0 => {
			group.fill(0);
			Some(at)
		},
		8 => {
			group.copy_from_slice(data.get(at..at + GROUP)?);
			Some(at + GROUP)
		},
		_ => {
			let packed = usize::from(width) * GROUP / 8;
			let head = data.get(at..at + packed)?;
			let mut extra = at + packed;
			let sentinel = (1u8 << width) - 1;
			let per_byte = 8 / usize::from(width);
			for (i, slot) in group.iter_mut().enumerate() {
				let byte = head[i / per_byte];
				let shift = if width == 1 {
					// 1-bit deltas run from the least significant bit.
					i % 8
				} else {
					8 - usize::from(width) * (i % per_byte + 1)
				};
				let v = (byte >> shift) & sentinel;
				*slot = if v == sentinel {
					let explicit = *data.get(extra)?;
					extra += 1;
					explicit
				} else {
					v
				};
			}
			Some(extra)
		},
	}
}

/// Reads an unsigned LEB128 value of at most five bytes.
fn vbyte(data: &[u8], at: &mut usize) -> Option<u32> {
	let mut result = 0u32;
	for i in 0..5 {
		let group = *data.get(*at)?;
		*at += 1;
		result |= u32::from(group & 127) << (7 * i);
		if group < 128 {
			break;
		}
	}
	Some(result)
}

/// A zigzag-decoded delta.
const fn unzigzag(v: u32) -> u32 {
	(v >> 1) ^ (v & 1).wrapping_neg()
}

/// Decodes a triangle stream (mode 1, versions 0 and 1) of `count` indices.
pub fn triangles(data: &[u8], count: usize) -> Option<Vec<u32>> {
	if !count.is_multiple_of(3) || data.len() < 1 + count / 3 + 16 {
		return None;
	}
	let header = data[0];
	if header & 0xf0 != 0xe0 || header & 0x0f > 1 {
		return None;
	}
	let fec_max = if header & 0x0f >= 1 { 13 } else { 15 };
	let codes = &data[1..=count / 3];
	let data_end = data.len() - 16;
	let codeaux = &data[data_end..];
	let mut at = 1 + count / 3;
	let mut edges = [[u32::MAX; 2]; 16];
	let mut verts = [u32::MAX; 16];
	let (mut edge_at, mut vert_at) = (0usize, 0usize);
	let (mut next, mut last) = (0u32, 0u32);
	let mut out = Vec::with_capacity(count);
	let push_edge = |edges: &mut [[u32; 2]; 16], at: &mut usize, a: u32, b: u32| {
		edges[*at] = [a, b];
		*at = (*at + 1) & 15;
	};
	let push_vert = |verts: &mut [u32; 16], at: &mut usize, v: u32, cond: bool| {
		verts[*at] = v;
		*at = (*at + usize::from(cond)) & 15;
	};
	for &code in codes {
		if code < 0xf0 {
			let fe = usize::from(code >> 4);
			let [a, b] = edges[(edge_at.wrapping_sub(1 + fe)) & 15];
			let fec = code & 15;
			let c;
			if fec < fec_max {
				let cached = verts[(vert_at.wrapping_sub(1 + usize::from(fec))) & 15];
				c = if fec == 0 { next } else { cached };
				if fec == 0 {
					next = next.wrapping_add(1);
				}
				push_vert(&mut verts, &mut vert_at, c, fec == 0);
			} else {
				if at > data_end {
					return None;
				}
				c = if fec == 15 {
					last.wrapping_add(unzigzag(vbyte(&data[..data_end], &mut at)?))
				} else {
					last.wrapping_add_signed(i32::from(fec) * 2 - 27)
				};
				last = c;
				push_vert(&mut verts, &mut vert_at, c, true);
			}
			push_edge(&mut edges, &mut edge_at, c, b);
			push_edge(&mut edges, &mut edge_at, a, c);
			out.extend([a, b, c]);
		} else if code < 0xfe {
			let aux = codeaux[usize::from(code & 15)];
			let (feb, fec) = (usize::from(aux >> 4), usize::from(aux & 15));
			let a = next;
			next = next.wrapping_add(1);
			let b = if feb == 0 {
				next
			} else {
				verts[vert_at.wrapping_sub(feb) & 15]
			};
			if feb == 0 {
				next = next.wrapping_add(1);
			}
			let c = if fec == 0 {
				next
			} else {
				verts[vert_at.wrapping_sub(fec) & 15]
			};
			if fec == 0 {
				next = next.wrapping_add(1);
			}
			out.extend([a, b, c]);
			push_vert(&mut verts, &mut vert_at, a, true);
			push_vert(&mut verts, &mut vert_at, b, feb == 0);
			push_vert(&mut verts, &mut vert_at, c, fec == 0);
			push_edge(&mut edges, &mut edge_at, b, a);
			push_edge(&mut edges, &mut edge_at, c, b);
			push_edge(&mut edges, &mut edge_at, a, c);
		} else {
			if at >= data_end {
				return None;
			}
			let aux = data[at];
			at += 1;
			let (feb, fec) = (usize::from(aux >> 4), usize::from(aux & 15));
			if aux == 0 {
				next = 0;
			}
			let mut take_next = || {
				let v = next;
				next = next.wrapping_add(1);
				v
			};
			let mut a = if code == 0xfe { take_next() } else { 0 };
			let mut b = if feb == 0 {
				take_next()
			} else {
				verts[vert_at.wrapping_sub(feb) & 15]
			};
			let mut c = if fec == 0 {
				take_next()
			} else {
				verts[vert_at.wrapping_sub(fec) & 15]
			};
			let stream = &data[..data_end];
			if code == 0xff {
				a = last.wrapping_add(unzigzag(vbyte(stream, &mut at)?));
				last = a;
			}
			if feb == 15 {
				b = last.wrapping_add(unzigzag(vbyte(stream, &mut at)?));
				last = b;
			}
			if fec == 15 {
				c = last.wrapping_add(unzigzag(vbyte(stream, &mut at)?));
				last = c;
			}
			out.extend([a, b, c]);
			push_vert(&mut verts, &mut vert_at, a, true);
			push_vert(&mut verts, &mut vert_at, b, feb == 0 || feb == 15);
			push_vert(&mut verts, &mut vert_at, c, fec == 0 || fec == 15);
			push_edge(&mut edges, &mut edge_at, b, a);
			push_edge(&mut edges, &mut edge_at, c, b);
			push_edge(&mut edges, &mut edge_at, a, c);
		}
	}
	(at == data_end).then_some(out)
}

/// Decodes an index sequence (mode 2) of `count` indices.
pub fn indices(data: &[u8], count: usize) -> Option<Vec<u32>> {
	// One header byte, at least one byte per index, and four padding bytes.
	if count > data.len().checked_sub(5)? {
		return None;
	}
	if data[0] & 0xf0 != 0xd0 || data[0] & 0x0f > 1 {
		return None;
	}
	let stream = &data[..data.len() - 4];
	let mut at = 1;
	let mut last = [0u32; 2];
	let mut out = Vec::with_capacity(count);
	for _ in 0..count {
		let v = vbyte(stream, &mut at)?;
		let baseline = (v & 1) as usize;
		let index = last[baseline].wrapping_add(unzigzag(v >> 1));
		last[baseline] = index;
		out.push(index);
	}
	(at == stream.len()).then_some(out)
}

/// A post-decode filter (Appendix B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
	/// Octahedral unit vectors in 4 × i8 or 4 × i16.
	Octahedral,
	/// Max-component quaternions in 4 × i16.
	Quaternion,
	/// Shared-exponent floats in i32.
	Exponential,
	/// `YCoCg` colors in 4 × u8 or 4 × u16.
	Color,
}

impl Filter {
	/// The filter `name` names; None for `NONE` and unknown names.
	pub fn from_name(name: &str) -> Option<Self> {
		match name {
			"OCTAHEDRAL" => Some(Self::Octahedral),
			"QUATERNION" => Some(Self::Quaternion),
			"EXPONENTIAL" => Some(Self::Exponential),
			"COLOR" => Some(Self::Color),
			_ => None,
		}
	}

	/// Applies the filter in place to elements of `stride` bytes; false
	/// when the stride is not one the filter allows.
	pub fn apply(self, data: &mut [u8], stride: usize) -> bool {
		match (self, stride) {
			(Self::Octahedral, 4) => {
				for e in data.as_chunks_mut::<4>().0 {
					let v =
						octahedral(Vec3::from([e[0], e[1], e[2]].map(|b| f32::from(b as i8))), 127.0);
					e[..3].copy_from_slice(&v.map(|c| c as i8 as u8));
				}
			},
			(Self::Octahedral, 8) => {
				for e in data.as_chunks_mut::<8>().0 {
					let input =
						[0, 1, 2].map(|i| f32::from(i16::from_le_bytes([e[2 * i], e[2 * i + 1]])));
					let v = octahedral(Vec3::from(input), 32767.0);
					for (i, c) in v.into_iter().enumerate() {
						e[2 * i..2 * i + 2].copy_from_slice(&(c as i16).to_le_bytes());
					}
				}
			},
			(Self::Quaternion, 8) => {
				for e in data.as_chunks_mut::<8>().0 {
					let q: [i16; 4] =
						std::array::from_fn(|i| i16::from_le_bytes([e[2 * i], e[2 * i + 1]]));
					for (i, c) in quaternion(q).into_iter().enumerate() {
						e[2 * i..2 * i + 2].copy_from_slice(&c.to_le_bytes());
					}
				}
			},
			(Self::Exponential, s) if s.is_multiple_of(4) => {
				for e in data.as_chunks_mut::<4>().0 {
					let v = i32::from_le_bytes(*e);
					let m = (v << 8) >> 8;
					let exponent = (v >> 24).clamp(-126, 127);
					let f = f32::from_bits(((exponent + 127) as u32) << 23) * m as f32;
					*e = f.to_le_bytes();
				}
			},
			(Self::Color, 4) => {
				for e in data.as_chunks_mut::<4>().0 {
					let c = color([e[0], e[1], e[2], e[3]].map(u32::from), 8);
					*e = c.map(|c| c as u8);
				}
			},
			(Self::Color, 8) => {
				for e in data.as_chunks_mut::<8>().0 {
					let input =
						std::array::from_fn(|i| u32::from(u16::from_le_bytes([e[2 * i], e[2 * i + 1]])));
					for (i, c) in color(input, 16).into_iter().enumerate() {
						e[2 * i..2 * i + 2].copy_from_slice(&(c as u16).to_le_bytes());
					}
				}
			},
			_ => return false,
		}
		true
	}
}

/// Rounds half away from zero, as the reference decoder's `int(x ± 0.5)`.
fn round(x: f32) -> i32 {
	(x + if x >= 0.0 { 0.5 } else { -0.5 }) as i32
}

/// The unit vector an octahedral (x, y, one) triple encodes, scaled to
/// `max` and rounded.
fn octahedral(v: Vec3, max: f32) -> [i32; 3] {
	let (mut x, mut y) = (v.x, v.y);
	let z = v.z - x.abs() - y.abs();
	let t = z.min(0.0);
	x += if x >= 0.0 { t } else { -t };
	y += if y >= 0.0 { t } else { -t };
	let len = (x * x + y * y + z * z).sqrt();
	if len == 0.0 {
		return [0; 3];
	}
	let s = max / len;
	[round(x * s), round(y * s), round(z * s)]
}

/// The normalized quaternion a max-component encoding gives.
fn quaternion(q: [i16; 4]) -> [i16; 4] {
	let scale = 32767.0 / 2f32.sqrt();
	let s = f32::from(q[3] | 3);
	let [x, y, z] = [q[0], q[1], q[2]].map(f32::from);
	let ww = s * s * 2.0 - x * x - y * y - z * z;
	let w = ww.max(0.0).sqrt();
	let ss = scale / s;
	let max = (q[3] & 3) as usize;
	let mut out = [0i16; 4];
	out[(max + 1) & 3] = round(x * ss) as i16;
	out[(max + 2) & 3] = round(y * ss) as i16;
	out[(max + 3) & 3] = round(z * ss) as i16;
	out[max] = (w * ss + 0.5) as i32 as i16;
	out
}

/// The RGBA a `YCoCg` encoding in `bits`-wide components gives.
fn color(c: [u32; 4], bits: u32) -> [u32; 4] {
	let max = ((1u64 << bits) - 1) as f32;
	let sign = |v: u32| -> i32 {
		if bits == 8 {
			i32::from(v as u8 as i8)
		} else {
			i32::from(v as u16 as i16)
		}
	};
	let mut scale = c[3];
	scale |= scale >> 1;
	scale |= scale >> 2;
	scale |= scale >> 4;
	scale |= scale >> 8;
	let y = c[0] as i32;
	let (co, cg) = (sign(c[1]), sign(c[2]));
	let r = y + co - cg;
	let g = y + cg;
	let b = y - co - cg;
	let a = (((c[3] << 1) & scale) | (c[3] & 1)) as i32;
	let ss = if scale == 0 { 0.0 } else { max / scale as f32 };
	[r, g, b, a].map(|v| round(v as f32 * ss).clamp(0, max as i32) as u32)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// meshoptimizer's `kVertexBuffer`: 4 vertices of 3 × u16 position,
	/// 2 × u8 normal, 2 × u16 texture coordinates (12 bytes).
	fn vertex_buffer() -> Vec<u8> {
		let rows: [[u16; 3]; 4] = [[0, 0, 0], [300, 0, 0], [0, 300, 0], [300, 300, 0]];
		let uv: [[u16; 2]; 4] = [[0, 0], [500, 0], [0, 500], [500, 500]];
		let mut out = Vec::new();
		for (p, t) in rows.iter().zip(uv) {
			for c in p {
				out.extend(c.to_le_bytes());
			}
			out.extend([0, 0]);
			for c in t {
				out.extend(c.to_le_bytes());
			}
		}
		out
	}

	#[test]
	fn attributes_v0_reference_stream() {
		let encoded = [
			0xa0, 0x01, 0x3f, 0x00, 0x00, 0x00, 0x58, 0x57, 0x58, 0x01, 0x26, 0x00, 0x00, 0x00, 0x01,
			0x0c, 0x00, 0x00, 0x00, 0x58, 0x01, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
			0x3f, 0x00, 0x00, 0x00, 0x17, 0x18, 0x17, 0x01, 0x26, 0x00, 0x00, 0x00, 0x01, 0x0c, 0x00,
			0x00, 0x00, 0x17, 0x01, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
		];
		assert_eq!(attributes(&encoded, 4, 12), Some(vertex_buffer()));
		// Cut short: the tail no longer lines up.
		assert_eq!(attributes(&encoded[..encoded.len() - 1], 4, 12), None);
	}

	#[test]
	fn attributes_v1_reference_streams() {
		let encoded = [
			0xa1, 0xee, 0xaa, 0xee, 0x00, 0x4b, 0x4b, 0x4b, 0x00, 0x00, 0x4b, 0x00, 0x00, 0x7d, 0x7d,
			0x7d, 0x00, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x62, 0x00, 0x62,
		];
		assert_eq!(attributes(&encoded, 4, 12), Some(vertex_buffer()));
		// A custom encoder's stream exercising every control and channel
		// mode.
		let custom = [
			0xa1, 0xd4, 0x94, 0xd4, 0x01, 0x0e, 0x00, 0x58, 0x57, 0x58, 0x02, 0x02, 0x12, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x58, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
			0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x7d, 0x7d, 0x7d, 0x01, 0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x7d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
			0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x62,
		];
		assert_eq!(attributes(&custom, 4, 12), Some(vertex_buffer()));
	}

	#[test]
	fn attributes_reject_bad_headers_and_strides() {
		assert_eq!(attributes(&[0xb0; 64], 1, 4), None);
		assert_eq!(attributes(&[0xa2; 64], 1, 4), None);
		assert_eq!(attributes(&[0xa0; 64], 1, 6), None);
		assert_eq!(attributes(&[], 1, 4), None);
	}

	#[test]
	fn sentinel_example_from_the_spec() {
		// 4-bit sentinel group: the spec's example deltas after unzigzag.
		let data = [0x17, 0x5f, 0xf0, 0xbc, 0x77, 0xa9, 0x21, 0x00, 0x34, 0xb5];
		let mut group = [0u8; 16];
		assert_eq!(bytes_group(&data, 0, &mut group, 4), Some(10));
		let deltas = group.map(|d| ((d >> 1) ^ (d & 1).wrapping_neg()) as i8);
		assert_eq!(deltas, [-1, -4, -3, 26, -91, 0, -6, 6, -4, -4, 5, -5, 1, -1, 0, 0]);
	}

	#[test]
	fn triangles_reference_streams() {
		let v0 = [
			0xe0, 0xf0, 0x10, 0xfe, 0xff, 0xf0, 0x0c, 0xff, 0x02, 0x02, 0x02, 0x00, 0x76, 0x87, 0x56,
			0x67, 0x78, 0xa9, 0x86, 0x65, 0x89, 0x68, 0x98, 0x01, 0x69, 0x00, 0x00,
		];
		assert_eq!(triangles(&v0, 12), Some(vec![0, 1, 2, 2, 1, 3, 4, 6, 5, 7, 8, 9]));
		let v1 = [
			0xe1, 0xf0, 0x10, 0xfe, 0x1f, 0x3d, 0x00, 0x0a, 0x00, 0x76, 0x87, 0x56, 0x67, 0x78, 0xa9,
			0x86, 0x65, 0x89, 0x68, 0x98, 0x01, 0x69, 0x00, 0x00,
		];
		assert_eq!(triangles(&v1, 15), Some(vec![0, 1, 2, 2, 1, 3, 0, 1, 2, 2, 1, 5, 2, 1, 4]));
		let edges = [
			0xe1, 0xf0, 0x20, 0x30, 0x40, 0x00, 0x76, 0x87, 0x56, 0x67, 0x78, 0xa9, 0x86, 0x65, 0x89,
			0x68, 0x98, 0x01, 0x69, 0x00, 0x00,
		];
		assert_eq!(triangles(&edges, 12), Some(vec![0, 1, 2, 1, 0, 3, 2, 1, 4, 0, 2, 5]));
		assert_eq!(triangles(&v1[..10], 15), None);
		assert_eq!(triangles(&v1, 14), None);
	}

	#[test]
	fn index_sequence_reference_stream() {
		let data = [0xd1, 0x00, 0x04, 0xcd, 0x01, 0x04, 0x07, 0x98, 0x1f, 0x00, 0x00, 0x00, 0x00];
		assert_eq!(indices(&data, 6), Some(vec![0, 1, 51, 2, 49, 1000]));
		assert_eq!(indices(&data, 7), None);
		assert_eq!(indices(&data, usize::MAX), None);
		assert_eq!(indices(&[0xd0; 4], 0), None);
		assert_eq!(indices(&[0xd0, 0, 0, 0, 0, 0], 1), Some(vec![0]));
	}

	#[test]
	fn filters_match_the_reference() {
		let mut oct8: Vec<u8> =
			[0, 1, 127, 0, 0, 187, 127, 1, 255, 1, 127, 0, 14, 130, 127, 1].to_vec();
		assert!(Filter::Octahedral.apply(&mut oct8, 4));
		assert_eq!(oct8, [0, 1, 127, 0, 0, 159, 82, 1, 255, 1, 127, 0, 1, 130, 241, 1]);

		let words = |w: &[u16]| w.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>();
		let mut oct12 =
			words(&[0, 1, 2047, 0, 0, 1870, 2047, 1, 2017, 1, 2047, 0, 14, 1300, 2047, 1]);
		assert!(Filter::Octahedral.apply(&mut oct12, 8));
		assert_eq!(
			oct12,
			words(&[0, 16, 32767, 0, 0, 32621, 3088, 1, 32764, 16, 471, 0, 307, 28541, 16093, 1])
		);

		let mut quat =
			words(&[0, 1, 0, 0x7fc, 0, 1870, 0, 0x7fd, 2017, 1, 0, 0x7fe, 14, 1300, 0, 0x7ff]);
		assert!(Filter::Quaternion.apply(&mut quat, 8));
		assert_eq!(
			quat,
			words(&[32767, 0, 11, 0, 0, 25013, 0, 21166, 11, 0, 23504, 22830, 158, 14715, 0, 29277])
		);

		let mut exp: Vec<u8> = [0u32, 0xff000003, 0x02fffff7, 0xfe7fffff]
			.iter()
			.flat_map(|v| v.to_le_bytes())
			.collect();
		assert!(Filter::Exponential.apply(&mut exp, 4));
		let bits: Vec<u32> = exp
			.as_chunks::<4>()
			.0
			.iter()
			.map(|b| u32::from_le_bytes(*b))
			.collect();
		assert_eq!(bits, [0, 0x3fc00000, 0xc2100000, 0x49fffffe]);

		// YCoCg: Y 100, Co 20, Cg −10 at 8 bits (alpha 0x80 | 0x7f: K = 8,
		// alpha 127 widened to 255).
		let mut color = vec![100, 20, (-10i8) as u8, 0xff];
		assert!(Filter::Color.apply(&mut color, 4));
		assert_eq!(color, [130, 90, 90, 255]);

		assert!(!Filter::Quaternion.apply(&mut [0; 4], 4));
	}
}
