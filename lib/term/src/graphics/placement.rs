//! Placements: the occurrences of an image on the screen.
//!
//! A placement knows its source rectangle inside the image, where its first
//! cell sits, how many cells it covers, where it stacks and whether it is
//! positioned relative to another placement or exists only as a prototype for
//! Unicode placeholders.

use super::{CellSize, image::ImageStore, reply::Code};

/// How many levels of relative placements kitty allows; a longer chain is an
/// [`Code::ETooDeep`] error.
pub const PARENT_DEPTH_LIMIT: u32 = 8;

/// One placement of an image.
#[derive(Clone, Debug)]
pub struct Placement {
	/// The manager's id for this placement within its image, never zero.
	pub(crate) internal_id:        u64,
	/// The id the client gave the placement (`p`), zero when it gave none or
	/// when the image has no id.
	pub(crate) client_id:          u32,
	/// The left edge in pixels of the part of the image to display.
	pub(crate) src_x:              f32,
	/// The top edge in pixels of the part of the image to display.
	pub(crate) src_y:              f32,
	/// The width in pixels of the part of the image to display.
	pub(crate) src_width:          f32,
	/// The height in pixels of the part of the image to display.
	pub(crate) src_height:         f32,
	/// The width in cells the client asked for, zero when it let the size be
	/// computed.
	pub(crate) num_cols:           u32,
	/// The height in cells the client asked for, zero when it let the size be
	/// computed.
	pub(crate) num_rows:           u32,
	/// How many cells wide the placement actually is.
	pub(crate) effective_num_cols: u32,
	/// How many cells tall the placement actually is.
	pub(crate) effective_num_rows: u32,
	/// The pixel offset inside the first cell.
	pub(crate) cell_x_offset:      u32,
	/// The pixel offset inside the first cell.
	pub(crate) cell_y_offset:      u32,
	/// The stacking order: negative values are drawn below the text.
	pub(crate) z_index:            i32,
	/// The row of the first cell, in line buffer coordinates: 0 is the top row
	/// of the screen, negative rows are in scrollback.
	pub(crate) start_row:          i32,
	/// The column of the first cell.
	pub(crate) start_column:       i32,
	/// The placement this one is positioned relative to, as internal image and
	/// placement ids.
	pub(crate) parent:             Option<(u64, u64)>,
	/// How many cells right and down of the parent the placement sits.
	pub(crate) parent_offset:      (i32, i32),
	/// For a placement created for Unicode placeholder cells: the internal id
	/// of the virtual placement whose placeholder produced it.
	pub(crate) cell_of:            u64,
	/// Whether this is an invisible prototype placement created with `U=1`.
	pub(crate) is_virtual:         bool,
}

impl Placement {
	/// A placement at the origin with no size and no data; the put command
	/// fills it in.
	pub const fn new(internal_id: u64) -> Self {
		Self {
			internal_id,
			client_id: 0,
			src_x: 0.0,
			src_y: 0.0,
			src_width: 0.0,
			src_height: 0.0,
			num_cols: 0,
			num_rows: 0,
			effective_num_cols: 0,
			effective_num_rows: 0,
			cell_x_offset: 0,
			cell_y_offset: 0,
			z_index: 0,
			start_row: 0,
			start_column: 0,
			parent: None,
			parent_offset: (0, 0),
			cell_of: 0,
			is_virtual: false,
		}
	}

	/// Whether this placement exists only for Unicode placeholder cells.
	pub const fn is_cell_image(&self) -> bool {
		self.cell_of != 0
	}

	/// The last row the placement covers, inclusive.
	pub const fn last_row(&self) -> i32 {
		self.start_row + self.effective_num_rows as i32 - 1
	}
}

/// The most cells a placement covers in either direction. A client may ask for
/// any `u32`; this leaves room to add the size to an `i32` position.
pub const MAX_CELLS: u32 = 1 << 30;

/// Compute how many cells the placement covers, from the cells the client asked
/// for and the aspect ratio of the source rectangle, as kitty does. A source
/// rectangle outside the image is empty and has no aspect ratio: the direction
/// the client left open is then zero cells.
pub fn update_dest_rect(placement: &mut Placement, cell: CellSize) {
	let cw = cell.width.max(1) as f64;
	let ch = cell.height.max(1) as f64;
	placement.num_cols = placement.num_cols.min(MAX_CELLS);
	placement.num_rows = placement.num_rows.min(MAX_CELLS);
	let auto_cols = placement.num_cols == 0;
	let auto_rows = placement.num_rows == 0;
	let mut num_cols = placement.num_cols;
	let mut num_rows = placement.num_rows;
	if auto_cols {
		if auto_rows {
			let t = (placement.src_width + placement.cell_x_offset as f32) as u32;
			num_cols = (f64::from(t) / cw).floor() as u32;
			if f64::from(t) > f64::from(num_cols) * cw {
				num_cols += 1;
			}
		} else if placement.src_height > 0.0 {
			let height_px = ch * f64::from(num_rows) + f64::from(placement.cell_y_offset);
			let width_px =
				height_px * f64::from(placement.src_width) / f64::from(placement.src_height);
			num_cols = (width_px / cw).ceil() as u32;
		}
	}
	if auto_rows {
		if auto_cols {
			let t = (placement.src_height + placement.cell_y_offset as f32) as u32;
			num_rows = (f64::from(t) / ch).floor() as u32;
			if f64::from(t) > f64::from(num_rows) * ch {
				num_rows += 1;
			}
		} else if placement.src_width > 0.0 {
			let width_px = cw * f64::from(num_cols) + f64::from(placement.cell_x_offset);
			let height_px =
				width_px * f64::from(placement.src_height) / f64::from(placement.src_width);
			num_rows = (height_px / ch).ceil() as u32;
		}
	}
	placement.effective_num_cols = num_cols.min(MAX_CELLS);
	placement.effective_num_rows = num_rows.min(MAX_CELLS);
}

/// Where a placement ends up on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolved {
	/// The placement's first cell.
	At { row: i32, col: i32 },
	/// The placement has a virtual ancestor without any placeholder cells on
	/// screen, so it cannot be drawn anywhere but is still valid.
	Invisible,
	/// The chain of parents is broken, so the placement must be dropped.
	Broken,
}

/// Resolve the position of a placement that is placed relative to another,
/// following kitty's rules: the offsets along the chain are added up, and an
/// ancestor that is a virtual placement is positioned at the top-left corner of
/// its placeholder cells.
pub fn resolve_position(images: &ImageStore, placement: &Placement) -> Resolved {
	let mut offset_x = 0i32;
	let mut offset_y = 0i32;
	let mut depth = 0u32;
	let mut current = placement;
	while let Some((parent_image, parent_ref)) = current.parent {
		if depth >= PARENT_DEPTH_LIMIT {
			// Either a cycle or a chain that is too long; kitty drops these.
			return Resolved::Broken;
		}
		depth += 1;
		let Some(image) = images.get(&parent_image) else {
			return Resolved::Broken;
		};
		let Some(parent) = image.placements.get(&parent_ref) else {
			return Resolved::Broken;
		};
		offset_x += current.parent_offset.0;
		offset_y += current.parent_offset.1;
		if parent.is_virtual {
			return match resolve_cell_ref(image, parent.internal_id) {
				Some((row, col)) => Resolved::At { row: row + offset_y, col: col + offset_x },
				None => Resolved::Invisible,
			};
		}
		current = parent;
	}
	Resolved::At { row: current.start_row + offset_y, col: current.start_column + offset_x }
}

/// The top-left corner of the cells of a virtual placement: the smallest
/// position among the real placements created for its placeholders.
fn resolve_cell_ref(image: &super::image::Image, virtual_ref: u64) -> Option<(i32, i32)> {
	let mut found: Option<(i32, i32)> = None;
	for placement in image.placements.values() {
		if placement.cell_of != virtual_ref {
			continue;
		}
		found = Some(match found {
			Some((row, col)) => (row.min(placement.start_row), col.min(placement.start_column)),
			None => (placement.start_row, placement.start_column),
		});
	}
	found
}

/// Check that a placement's chain of parents is not a cycle and does not exceed
/// [`PARENT_DEPTH_LIMIT`], the way kitty does when a relative placement is
/// created.
///
/// `owner` is the internal id of the image the placement belongs to; together
/// with the placement's own id it identifies the placement the walk must not
/// come back to.
pub fn good_ancestry(
	images: &ImageStore,
	owner: u64,
	placement: &Placement,
) -> Result<(), (Code, String)> {
	let start = (owner, placement.internal_id);
	let mut current = placement;
	let mut depth = 0u32;
	while let Some((parent_image, parent_ref)) = current.parent {
		if (parent_image, parent_ref) == start && depth != 0 {
			return Err((Code::ECycle, "This parent reference creates a cycle".to_string()));
		}
		if depth >= PARENT_DEPTH_LIMIT {
			return Err((Code::ETooDeep, "Too many levels of parent references".to_string()));
		}
		depth += 1;
		let Some(image) = images.get(&parent_image) else {
			return Err((
				Code::ENoEnt,
				format!("One of the ancestors of this ref with image id: {parent_image} not found"),
			));
		};
		let Some(parent) = image.placements.get(&parent_ref) else {
			return Err((
				Code::ENoEnt,
				format!(
					"One of the ancestors of this ref with image id: {parent_image} and ref id: \
					 {parent_ref} not found"
				),
			));
		};
		current = parent;
	}
	Ok(())
}

/// The vertical scale between the destination rectangle on screen and the
/// source rectangle, used to clip an image scrolled against a margin.
pub fn src_pixels_per_screen_pixel(placement: &Placement, cell: CellSize) -> f32 {
	let dest_height_px = if placement.num_rows != 0 {
		placement.num_rows as f32 * cell.height as f32 - placement.cell_y_offset as f32
	} else if placement.num_cols != 0 && placement.src_width > 0.0 {
		let dest_width_px =
			placement.num_cols as f32 * cell.width as f32 - placement.cell_x_offset as f32;
		dest_width_px * placement.src_height / placement.src_width
	} else {
		// Rendered at its natural size.
		return 1.0;
	};
	if dest_height_px > 0.0 {
		placement.src_height / dest_height_px
	} else {
		1.0
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn cell() -> CellSize {
		CellSize::new(10, 20)
	}

	fn placement(width: f32, height: f32, cols: u32, rows: u32) -> Placement {
		let mut p = Placement::new(1);
		p.src_width = width;
		p.src_height = height;
		p.num_cols = cols;
		p.num_rows = rows;
		update_dest_rect(&mut p, cell());
		p
	}

	#[test]
	fn both_dimensions_are_computed_from_the_pixel_size() {
		let mut p = Placement::new(1);
		p.src_width = 25.0;
		p.src_height = 45.0;
		update_dest_rect(&mut p, cell());
		assert_eq!(p.effective_num_cols, 3);
		assert_eq!(p.effective_num_rows, 3);
	}

	#[test]
	fn pixel_offsets_widen_the_placement() {
		let mut p = Placement::new(1);
		p.src_width = 10.0;
		p.src_height = 20.0;
		p.cell_x_offset = 5;
		p.cell_y_offset = 5;
		update_dest_rect(&mut p, cell());
		assert_eq!((p.effective_num_cols, p.effective_num_rows), (2, 2));
	}

	#[test]
	fn one_dimension_follows_the_aspect_ratio() {
		// Three 10x20 cells are 30px wide, a 100x50 image fits in 15px of that.
		let p = placement(100.0, 50.0, 3, 0);
		assert_eq!((p.effective_num_cols, p.effective_num_rows), (3, 1));
		// Two 10x20 cells are 40px tall, a 50x100 image fits in 20px of that.
		let p = placement(50.0, 100.0, 0, 2);
		assert_eq!((p.effective_num_cols, p.effective_num_rows), (2, 2));
	}

	#[test]
	fn an_empty_source_has_no_aspect_ratio() {
		let p = placement(0.0, 1.0, 1, 0);
		assert_eq!((p.effective_num_cols, p.effective_num_rows), (1, 0));
		let p = placement(1.0, 0.0, 0, 1);
		assert_eq!((p.effective_num_cols, p.effective_num_rows), (0, 1));
	}

	#[test]
	fn a_huge_size_still_has_a_last_row() {
		for n in [i32::MAX as u32, 1 << 31, u32::MAX] {
			let mut p = placement(1.0, 1.0, n, n);
			assert_eq!((p.effective_num_cols, p.effective_num_rows), (MAX_CELLS, MAX_CELLS));
			p.start_row = 100;
			assert_eq!(p.last_row(), 99 + (1 << 30));
		}
	}

	#[test]
	fn a_zero_cell_size_does_not_divide_by_zero() {
		let mut p = Placement::new(1);
		p.src_width = 10.0;
		p.src_height = 20.0;
		update_dest_rect(&mut p, CellSize::new(0, 0));
		assert_eq!((p.effective_num_cols, p.effective_num_rows), (10, 20));
	}

	#[test]
	fn placement_rect_edges_are_row_and_column_based() {
		// A 10x20 image covers exactly one cell.
		let mut p = placement(10.0, 20.0, 0, 0);
		p.start_row = -2;
		p.start_column = 3;
		assert_eq!(p.effective_num_rows, 1);
		assert_eq!(p.last_row(), -2);
	}
}
