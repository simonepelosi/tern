//! Palette quantization, error diffusion and SIXEL band encoding.

use std::{collections::HashMap, fmt::Write};

const TRANSPARENT: u16 = 256;
const MAX_REPEAT: usize = 65_535;

/// Encode RGBA pixels using at most 256 registers and transparent background
/// mode.
pub(super) fn pixels(rgba: &[u8], width: usize, height: usize) -> String {
	let mut exact = HashMap::with_capacity(256);
	let mut palette = Vec::with_capacity(256);
	for pixel in rgba
		.as_chunks::<4>()
		.0
		.iter()
		.filter(|pixel| pixel[3] >= 128)
	{
		let color = [pixel[0], pixel[1], pixel[2]];
		if !exact.contains_key(&color) {
			if palette.len() == 256 {
				palette = median_cut(rgba);
				exact.clear();
				break;
			}
			exact.insert(color, palette.len() as u16);
			palette.push(color);
		}
	}
	let indices = if exact.is_empty() && !palette.is_empty() {
		dither(rgba, width, &palette)
	} else {
		rgba
			.as_chunks::<4>()
			.0
			.iter()
			.map(|pixel| {
				if pixel[3] < 128 {
					TRANSPARENT
				} else {
					exact[&[pixel[0], pixel[1], pixel[2]]]
				}
			})
			.collect()
	};
	let mut output = String::new();
	write!(output, "\x1bP9;1;0q\"1;1;{width};{height}").unwrap();
	for (index, color) in palette.iter().enumerate() {
		let [r, g, b] = color.map(|channel| (u32::from(channel) * 100 + 127) / 255);
		write!(output, "#{index};2;{r};{g};{b}").unwrap();
	}
	let mut sixels = vec![0_u8; palette.len() * width];
	let mut used = [false; 256];
	for y0 in (0..height).step_by(6) {
		for (color, used) in used.iter_mut().enumerate().take(palette.len()) {
			if *used {
				sixels[color * width..(color + 1) * width].fill(0);
				*used = false;
			}
		}
		for y in y0..(y0 + 6).min(height) {
			for x in 0..width {
				let color = indices[y * width + x];
				if color != TRANSPARENT {
					let color = usize::from(color);
					used[color] = true;
					sixels[color * width + x] |= 1 << (y - y0);
				}
			}
		}
		if y0 == 0 && !used.contains(&true) {
			// Zellij sizes a transparent-background image from its first pixel
			// row, ignoring the raster attributes; an empty first band reads as
			// width 0.
			let mut remaining = width;
			while remaining != 0 {
				let count = remaining.min(MAX_REPEAT);
				write!(output, "!{count}?").unwrap();
				remaining -= count;
			}
			output.push('$');
		}
		for (color, &used) in used.iter().enumerate().take(palette.len()) {
			if !used {
				continue;
			}
			write!(output, "#{color}").unwrap();
			let row = &sixels[color * width..(color + 1) * width];
			let mut x = 0;
			while x < width {
				let value = row[x];
				let start = x;
				while x < width && x - start < MAX_REPEAT && row[x] == value {
					x += 1;
				}
				let count = x - start;
				let character = char::from(b'?' + value);
				if count >= 4 {
					write!(output, "!{count}{character}").unwrap();
				} else {
					for _ in 0..count {
						output.push(character);
					}
				}
			}
			output.push('$');
		}
		output.push('-');
	}
	output.push_str("\x1b\\");
	output
}

#[derive(Clone, Copy, Default)]
struct Bin {
	sums:  [u64; 3],
	count: u64,
}

fn median_cut(rgba: &[u8]) -> Vec<[u8; 3]> {
	// Five bits per channel bound histogram memory independently of image size.
	let mut histogram = vec![Bin::default(); 32 * 32 * 32];
	for pixel in rgba
		.as_chunks::<4>()
		.0
		.iter()
		.filter(|pixel| pixel[3] >= 128)
	{
		let index = (usize::from(pixel[0] >> 3) << 10)
			| (usize::from(pixel[1] >> 3) << 5)
			| usize::from(pixel[2] >> 3);
		let bin = &mut histogram[index];
		bin.count += 1;
		for (sum, &channel) in bin.sums.iter_mut().zip(pixel) {
			*sum += u64::from(channel);
		}
	}
	histogram.retain(|bin| bin.count != 0);
	let mut bins = histogram;
	let mut boxes = Vec::with_capacity(256);
	boxes.push((0, bins.len()));
	while boxes.len() < 256 {
		let mut choice = None;
		let mut best_score = 0_u64;
		for (index, &(start, end)) in boxes.iter().enumerate() {
			if end - start < 2 {
				continue;
			}
			let mut low = [255; 3];
			let mut high = [0; 3];
			let mut count = 0;
			for bin in &bins[start..end] {
				count += bin.count;
				for channel in 0..3 {
					let mean = bin.sums[channel] / bin.count;
					low[channel] = low[channel].min(mean);
					high[channel] = high[channel].max(mean);
				}
			}
			let axis = (0..3).max_by_key(|&axis| high[axis] - low[axis]).unwrap();
			let range = high[axis] - low[axis];
			let score = count.saturating_mul(range * range);
			if score > best_score {
				best_score = score;
				choice = Some((index, axis, count));
			}
		}
		let Some((index, axis, count)) = choice else {
			break;
		};
		let (start, end) = boxes[index];
		bins[start..end].sort_unstable_by_key(|bin| bin.sums[axis] / bin.count);
		let mut weight = 0;
		let mut middle = start;
		while middle < end - 1 {
			weight += bins[middle].count;
			middle += 1;
			if weight >= count.div_ceil(2) {
				break;
			}
		}
		boxes[index] = (start, middle);
		boxes.push((middle, end));
	}
	boxes
		.into_iter()
		.map(|(start, end)| {
			let mut total = Bin::default();
			for bin in &bins[start..end] {
				total.count += bin.count;
				for (sum, value) in total.sums.iter_mut().zip(bin.sums) {
					*sum += value;
				}
			}
			total
				.sums
				.map(|sum| ((sum + total.count / 2) / total.count) as u8)
		})
		.collect()
}

struct ColorNode {
	color: usize,
	axis:  usize,
	left:  Option<usize>,
	right: Option<usize>,
}

fn color_tree(
	indices: &mut [usize],
	palette: &[[u8; 3]],
	depth: usize,
	nodes: &mut Vec<ColorNode>,
) -> Option<usize> {
	if indices.is_empty() {
		return None;
	}
	let axis = depth % 3;
	let middle = indices.len() / 2;
	indices.select_nth_unstable_by_key(middle, |&index| palette[index][axis]);
	let (left, rest) = indices.split_at_mut(middle);
	let (color, right) = rest.split_first_mut().unwrap();
	let index = nodes.len();
	nodes.push(ColorNode { color: *color, axis, left: None, right: None });
	let left = color_tree(left, palette, depth + 1, nodes);
	let right = color_tree(right, palette, depth + 1, nodes);
	nodes[index].left = left;
	nodes[index].right = right;
	Some(index)
}

fn nearest_color(
	nodes: &[ColorNode],
	index: usize,
	color: [f32; 3],
	palette: &[[u8; 3]],
	best: &mut (usize, f32),
) {
	let node = &nodes[index];
	let candidate = palette[node.color].map(f32::from);
	let distance: f32 = color
		.iter()
		.zip(candidate)
		.map(|(a, b)| (a - b).powi(2))
		.sum();
	if distance < best.1 {
		*best = (node.color, distance);
	}
	let delta = color[node.axis] - candidate[node.axis];
	let (near, far) = if delta < 0.0 {
		(node.left, node.right)
	} else {
		(node.right, node.left)
	};
	if let Some(near) = near {
		nearest_color(nodes, near, color, palette, best);
	}
	if delta * delta < best.1
		&& let Some(far) = far
	{
		nearest_color(nodes, far, color, palette, best);
	}
}

fn dither(rgba: &[u8], width: usize, palette: &[[u8; 3]]) -> Vec<u16> {
	let mut colors: [usize; 256] = std::array::from_fn(|index| index);
	let mut nodes = Vec::with_capacity(palette.len());
	let root = color_tree(&mut colors[..palette.len()], palette, 0, &mut nodes).unwrap();
	let mut indices = vec![TRANSPARENT; rgba.len() / 4];
	let mut current = vec![[0.0_f32; 3]; width + 2];
	let mut next = vec![[0.0_f32; 3]; width + 2];
	for (y, row) in rgba.chunks_exact(width * 4).enumerate() {
		let forward = y % 2 == 0;
		for step in 0..width {
			let x = if forward { step } else { width - step - 1 };
			let pixel = &row[x * 4..x * 4 + 4];
			// Transparent pixels discard incoming error and never train the
			// palette.
			if pixel[3] < 128 {
				continue;
			}
			let color =
				std::array::from_fn(|channel| f32::from(pixel[channel]) + current[x + 1][channel]);
			let mut nearest = (0, f32::INFINITY);
			nearest_color(&nodes, root, color, palette, &mut nearest);
			indices[y * width + x] = nearest.0 as u16;
			let (ahead, behind) = if forward { (x + 2, x) } else { (x, x + 2) };
			for channel in 0..3 {
				// Match the previous encoder's default 7/8 diffusion strength.
				let error = (color[channel] - f32::from(palette[nearest.0][channel])) * 0.875 / 16.0;
				current[ahead][channel] += error * 7.0;
				next[behind][channel] += error * 3.0;
				next[x + 1][channel] += error * 5.0;
				next[ahead][channel] += error;
			}
		}
		std::mem::swap(&mut current, &mut next);
		next.fill([0.0; 3]);
	}
	indices
}
