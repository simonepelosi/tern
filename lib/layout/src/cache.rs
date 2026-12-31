//! [`Cache`]: a box's recent layout results, keyed by the request.

use crate::{
	geometry::{AbsoluteAxis, Size},
	style::AvailableSpace,
	tree::{CollapsibleMarginSet, LayoutInput, LayoutOutput, RequestedAxis, RunMode, SizingMode},
};

/// Size measurements a cache keeps per box.
const CACHE_SIZE: usize = 9;

/// Inline measurement slot kept directly on [`Cache`] before spilling to the
/// heap; 1 inline slot fits in 32 bytes (only +8 B over `Vec`, keeping
/// `size_of::<Engine>() <= 256`) while avoiding heap allocation for
/// single-probe boxes.
const INLINE_CACHE_SIZE: usize = 1;

const _: () = assert!(INLINE_CACHE_SIZE < CACHE_SIZE);

/// Size measurements carrying margin-collapse metadata a cache keeps per box.
const COLLAPSING_SIZE: usize = 3;

/// `f32::INFINITY`'s bits: an unknown dimension, or a max-content space.
const INFINITY_BITS: u32 = f32::INFINITY.to_bits();
/// `f32::NEG_INFINITY`'s bits: a min-content space.
const NEG_INFINITY_BITS: u32 = f32::NEG_INFINITY.to_bits();

// A key packs two non-negative f32s per u64, so their sign bits are free to
// encode the requested axis.

/// The sign bit of the first f32.
const SIGN_BIT_1: u64 = 1 << 63;
/// The sign bit of the second f32.
const SIGN_BIT_2: u64 = 1 << 31;
/// Both sign bits.
const BOTH_SIGN_BITS_MASK: u64 = SIGN_BIT_1 | SIGN_BIT_2;
/// Everything but the sign bits.
const NON_SIGN_BITS_MASK: u64 = !BOTH_SIGN_BITS_MASK;

/// `Option<f32>` as bits.
fn option_key(value: Option<f32>) -> u32 {
	value.map_or(INFINITY_BITS, f32::to_bits)
}

/// `Size<Option<f32>>` as bits.
fn size_option_key(size: Size<Option<f32>>) -> u64 {
	(u64::from(option_key(size.width)) << 32) | u64::from(option_key(size.height))
}

/// `AvailableSpace` as bits (a definite space negated, apart from known
/// dimensions).
fn available_space_key(space: AvailableSpace) -> u32 {
	match space {
		AvailableSpace::Definite(value) => {
			if value == 0.0 {
				(-0.0_f32).to_bits()
			} else {
				(-value).to_bits()
			}
		},
		AvailableSpace::MinContent => NEG_INFINITY_BITS,
		AvailableSpace::MaxContent => INFINITY_BITS,
	}
}

/// A known dimension, else the available space, as bits.
fn mixed_key(known: Option<f32>, space: AvailableSpace) -> u32 {
	known.map_or_else(|| available_space_key(space), f32::to_bits)
}

/// [`mixed_key`] for both axes.
fn size_mixed_key(known: Size<Option<f32>>, space: Size<AvailableSpace>) -> u64 {
	(u64::from(mixed_key(known.width, space.width)) << 32)
		| u64::from(mixed_key(known.height, space.height))
}

/// A request's constraints, packed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheKey {
	/// Known dimensions, else available space, per axis.
	kd_available_space:            u64,
	/// The percentage basis, with the requested axis in its sign bits.
	parent_size:                   u64,
	/// Whether each known dimension is definite; `true` where unknown.
	known_dimensions_are_definite: Size<bool>,
}

impl CacheKey {
	/// Both percentage bases, without the requested-axis bits.
	const fn percentage_size(&self) -> u64 {
		self.parent_size & NON_SIGN_BITS_MASK
	}

	/// The requested axis' bits.
	const fn requested_axis_bits(&self) -> u64 {
		self.parent_size & BOTH_SIGN_BITS_MASK
	}

	/// Whether an entry with this key answers a request for `other`'s axis:
	/// a size measured for one axis holds garbage in the other.
	const fn size_is_valid_for(&self, other: &Self) -> bool {
		let axis = self.requested_axis_bits();
		axis == BOTH_SIGN_BITS_MASK || axis == other.requested_axis_bits()
	}
}

impl From<&LayoutInput> for CacheKey {
	fn from(input: &LayoutInput) -> Self {
		let axis_bits = match input.axis {
			RequestedAxis::Horizontal => SIGN_BIT_1,
			RequestedAxis::Vertical => SIGN_BIT_2,
			RequestedAxis::Both => SIGN_BIT_1 | SIGN_BIT_2,
		};
		Self {
			kd_available_space:            size_mixed_key(
				input.known_dimensions,
				input.available_space,
			),
			parent_size:                   (size_option_key(input.parent_size) & NON_SIGN_BITS_MASK)
				| axis_bits,
			known_dimensions_are_definite: input
				.known_dimensions_are_definite
				.zip_map(input.known_dimensions, |definite, known| definite || known.is_none()),
		}
	}
}

/// The request fields outside the key: the sizing mode and which vertical
/// margins collapse. Set by the parent's algorithm and the box's style, so
/// they change only when those do; a cache holds entries of one mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CacheMode(u8);

impl CacheMode {
	/// The bottom margin collapses.
	const COLLAPSIBLE_END_MARGIN_BIT: u8 = 0b100;
	/// The top margin collapses.
	const COLLAPSIBLE_START_MARGIN_BIT: u8 = 0b010;
	/// `SizingMode::InherentSize`.
	const INHERENT_SIZE_BIT: u8 = 0b001;
	/// The mode of a cache never stored to (it has no entries).
	const INITIAL: Self = Self(0);
	/// The containing block's inline axis is vertical in the request.
	const VERTICAL_BASIS_BIT: u8 = 0b1000;
}

impl From<&LayoutInput> for CacheMode {
	fn from(input: &LayoutInput) -> Self {
		let collapsible = input.vertical_margins_are_collapsible;
		let mut bits = 0;
		if input.percentage_axis == AbsoluteAxis::Vertical {
			bits |= Self::VERTICAL_BASIS_BIT;
		}
		if input.sizing_mode == SizingMode::InherentSize {
			bits |= Self::INHERENT_SIZE_BIT;
		}
		if collapsible.start {
			bits |= Self::COLLAPSIBLE_START_MARGIN_BIT;
		}
		if collapsible.end {
			bits |= Self::COLLAPSIBLE_END_MARGIN_BIT;
		}
		Self(bits)
	}
}

/// One cached result.
#[derive(Clone, Debug, PartialEq)]
struct CacheEntry<T> {
	/// The request it answers.
	key:     CacheKey,
	/// The result.
	content: T,
}

/// A size measurement of a block whose margins collapse into its content's
/// or through it: what a block container reads of a child besides its size.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Collapsing {
	/// Border-box size.
	size: Size<f32>,
	/// The margins collapsing through the top edge.
	top_margin: CollapsibleMarginSet,
	/// The margins collapsing through the bottom edge.
	bottom_margin: CollapsibleMarginSet,
	/// Whether the top and bottom margins collapse through the box.
	margins_can_collapse_through: bool,
}

impl Collapsing {
	/// The measurement as a box reports it: its size and collapsing margins.
	const fn output(self) -> LayoutOutput {
		LayoutOutput {
			top_margin: self.top_margin,
			bottom_margin: self.bottom_margin,
			margins_can_collapse_through: self.margins_can_collapse_through,
			..LayoutOutput::from_outer_size(self.size)
		}
	}
}

/// A cache's measurements carrying margin-collapse metadata.
type Collapsings = [Option<CacheEntry<Collapsing>>; COLLAPSING_SIZE];

/// Heap-allocated overflow storage for a [`Cache`]: allocated lazily only when
/// a box accumulates more than [`INLINE_CACHE_SIZE`] size measurements or
/// stores margin-collapse measurements.
#[derive(Clone, Debug, Default)]
struct CacheOverflow {
	/// Size measurements beyond the inline slot (indices `1..CACHE_SIZE`).
	measures:   Vec<CacheEntry<Size<f32>>>,
	/// Size measurements with margin-collapse metadata, the newest replacing
	/// the oldest. Each answers only the request it was measured for: a
	/// block container asks it again at every layout of its own, and these
	/// never take a slot of `measures`. Allocated with the first: most boxes
	/// (flex and grid items, inline content) never store one.
	collapsing: Option<Box<Collapsings>>,
}

impl CacheOverflow {
	/// The collapsing-margin slots when at least one is populated.
	fn collapsing_entries(&self) -> Option<&Collapsings> {
		self
			.collapsing
			.as_deref()
			.filter(|entries| entries.iter().any(Option::is_some))
	}

	/// Whether this overflow buffer holds no entries (e.g. kept warm after
	/// [`Cache::clear`]).
	fn is_empty(&self) -> bool {
		self.measures.is_empty() && self.collapsing_entries().is_none()
	}
}

impl PartialEq for CacheOverflow {
	fn eq(&self, other: &Self) -> bool {
		self.measures == other.measures && self.collapsing_entries() == other.collapsing_entries()
	}
}

/// A box's cached layout results: its last full layout, its [`CACHE_SIZE`]
/// most recent size measurements, evicted by second chance, and its
/// [`COLLAPSING_SIZE`] most recent ones carrying margin-collapse metadata.
///
/// The first measurement lives inline in the struct (packed alongside the
/// metadata flags so [`Cache`] stays the exact same size as a bare `Vec` +
/// `Option<Box<Collapsings>>`), spilling into [`CacheOverflow`] only when a
/// box needs more than one measurement or collapsing-margin metadata.
///
/// Every entry is a result for the box's content and style as they were
/// when it was stored: whoever changes either calls [`Self::clear`].
#[derive(Clone, Debug)]
pub struct Cache {
	/// The last full layout.
	final_layout_entry: Option<CacheEntry<LayoutOutput>>,
	/// Inline measurement slot 0: [`CacheKey::kd_available_space`].
	inline_kd_available_space: u64,
	/// Inline measurement slot 0: [`CacheKey::parent_size`].
	inline_parent_size: u64,
	/// Inline measurement slot 0: cached border-box size.
	inline_size: Size<f32>,
	/// Spilled measurements (`1..CACHE_SIZE`) and collapsing-margin entries.
	overflow: Option<Box<CacheOverflow>>,
	/// Measurements read or written since the eviction cursor last passed
	/// them.
	recently_used_entries: u16,
	/// The next measurement slot to consider replacing.
	next_measure_entry: u8,
	/// The next collapsing slot to replace.
	next_collapsing_entry: u8,
	/// Packed flags: bits 0..4 hold [`CacheMode`], bit 4 `is_empty`, bit 5
	/// `has_inline`, bit 6 `inline_definite.width`, bit 7
	/// `inline_definite.height`.
	meta: u8,
}

impl Default for Cache {
	fn default() -> Self {
		Self::new()
	}
}

impl PartialEq for Cache {
	fn eq(&self, other: &Self) -> bool {
		self.final_layout_entry == other.final_layout_entry
			&& self.inline_kd_available_space == other.inline_kd_available_space
			&& self.inline_parent_size == other.inline_parent_size
			&& self.inline_size == other.inline_size
			&& self.non_empty_overflow() == other.non_empty_overflow()
			&& self.recently_used_entries == other.recently_used_entries
			&& self.next_measure_entry == other.next_measure_entry
			&& self.next_collapsing_entry == other.next_collapsing_entry
			&& self.meta == other.meta
	}
}

impl Cache {
	/// Whether the inline measurement slot (index 0) is populated.
	const HAS_INLINE_BIT: u8 = 1 << 5;
	/// `known_dimensions_are_definite.height` for the inline measurement slot.
	const INLINE_DEF_H_BIT: u8 = 1 << 7;
	/// `known_dimensions_are_definite.width` for the inline measurement slot.
	const INLINE_DEF_W_BIT: u8 = 1 << 6;
	/// Whether every entry is empty.
	const IS_EMPTY_BIT: u8 = 1 << 4;
	/// Mask for the 4-bit [`CacheMode`] in `meta`.
	const MODE_MASK: u8 = 0x0f;

	/// An empty cache.
	#[must_use]
	pub const fn new() -> Self {
		Self {
			final_layout_entry: None,
			inline_kd_available_space: 0,
			inline_parent_size: 0,
			inline_size: Size::ZERO,
			overflow: None,
			recently_used_entries: 0,
			next_measure_entry: 0,
			next_collapsing_entry: 0,
			meta: Self::IS_EMPTY_BIT | CacheMode::INITIAL.0,
		}
	}

	/// The overflow buffer when it holds at least one entry.
	fn non_empty_overflow(&self) -> Option<&CacheOverflow> {
		self.overflow.as_deref().filter(|ov| !ov.is_empty())
	}

	/// The mode every stored entry was computed in.
	#[inline]
	const fn mode(&self) -> CacheMode {
		CacheMode(self.meta & Self::MODE_MASK)
	}

	/// Updates the stored mode bits without disturbing the other `meta` flags.
	#[inline]
	const fn set_mode(&mut self, mode: CacheMode) {
		self.meta = (self.meta & !Self::MODE_MASK) | (mode.0 & Self::MODE_MASK);
	}

	/// Whether every entry is empty.
	#[inline]
	const fn is_empty(&self) -> bool {
		self.meta & Self::IS_EMPTY_BIT != 0
	}

	/// Marks the cache as non-empty.
	#[inline]
	const fn mark_non_empty(&mut self) {
		self.meta &= !Self::IS_EMPTY_BIT;
	}

	/// Whether inline measurement slot 0 holds an entry.
	#[inline]
	const fn has_inline(&self) -> bool {
		self.meta & Self::HAS_INLINE_BIT != 0
	}

	/// Reconstructs the inline slot's [`CacheKey`] when [`Self::has_inline`].
	#[inline]
	const fn inline_key(&self) -> CacheKey {
		CacheKey {
			kd_available_space:            self.inline_kd_available_space,
			parent_size:                   self.inline_parent_size,
			known_dimensions_are_definite: Size {
				width:  self.meta & Self::INLINE_DEF_W_BIT != 0,
				height: self.meta & Self::INLINE_DEF_H_BIT != 0,
			},
		}
	}

	/// Writes `entry` into inline measurement slot 0.
	#[inline]
	const fn set_inline(&mut self, entry: CacheEntry<Size<f32>>) {
		self.inline_kd_available_space = entry.key.kd_available_space;
		self.inline_parent_size = entry.key.parent_size;
		self.inline_size = entry.content;
		let mut meta =
			(self.meta & !(Self::INLINE_DEF_W_BIT | Self::INLINE_DEF_H_BIT)) | Self::HAS_INLINE_BIT;
		if entry.key.known_dimensions_are_definite.width {
			meta |= Self::INLINE_DEF_W_BIT;
		}
		if entry.key.known_dimensions_are_definite.height {
			meta |= Self::INLINE_DEF_H_BIT;
		}
		self.meta = meta;
	}

	/// Number of plain size measurements currently stored (inline + overflow).
	#[cfg(test)]
	fn measure_len(&self) -> usize {
		usize::from(self.has_inline()) + self.overflow.as_ref().map_or(0, |ov| ov.measures.len())
	}

	/// Whether `entry_key` answers a `ComputeSize` lookup for `key`.
	#[inline]
	fn measure_matches(entry_key: &CacheKey, key: &CacheKey) -> bool {
		entry_key.kd_available_space == key.kd_available_space
			&& entry_key.known_dimensions_are_definite == key.known_dimensions_are_definite
			&& entry_key.percentage_size() == key.percentage_size()
			&& entry_key.size_is_valid_for(key)
	}

	/// Whether storing `key` should replace an existing entry with `entry_key`.
	#[inline]
	fn measure_replaces(entry_key: &CacheKey, key: &CacheKey) -> bool {
		*entry_key == *key
			|| (entry_key.kd_available_space == key.kd_available_space
				&& entry_key.known_dimensions_are_definite == key.known_dimensions_are_definite
				&& entry_key.percentage_size() == key.percentage_size()
				&& key.size_is_valid_for(entry_key))
	}

	/// The cached result for `input`, if any. A measurement answers a size
	/// request with the same constraints, percentage basis and axis
	/// (or one measured for both axes); one carrying margin-collapse
	/// metadata only the very request it was measured for.
	#[inline]
	pub fn get(&mut self, input: &LayoutInput) -> Option<LayoutOutput> {
		if self.mode() != CacheMode::from(input) {
			return None;
		}
		let key = CacheKey::from(input);
		match input.run_mode {
			RunMode::PerformLayout => self
				.final_layout_entry
				.as_ref()
				.filter(|entry| entry.key == key)
				.map(|entry| entry.content),
			RunMode::ComputeSize => {
				if self.has_inline() && Self::measure_matches(&self.inline_key(), &key) {
					self.recently_used_entries |= 1 << 0;
					return Some(LayoutOutput::from_outer_size(self.inline_size));
				}
				if let Some(ov) = &self.overflow {
					for (offset, entry) in ov.measures.iter().enumerate() {
						if Self::measure_matches(&entry.key, &key) {
							self.recently_used_entries |= 1 << (offset + 1);
							return Some(LayoutOutput::from_outer_size(entry.content));
						}
					}
					for entry in ov.collapsing.iter().flat_map(|e| e.iter()).flatten() {
						if entry.key == key {
							return Some(entry.content.output());
						}
					}
				}
				None
			},
			RunMode::PerformHiddenLayout => None,
		}
	}

	/// Stores `output` as the result for `input`. A request of another mode
	/// first drops every entry. A measurement carrying margin-collapse
	/// metadata is kept with it, apart from the plain ones (a hit on those
	/// returns the size alone).
	pub fn store(&mut self, input: &LayoutInput, output: LayoutOutput) {
		if input.run_mode == RunMode::PerformHiddenLayout {
			return;
		}
		let mode = CacheMode::from(input);
		if self.mode() != mode {
			self.clear();
			self.set_mode(mode);
		}
		let key = CacheKey::from(input);
		match input.run_mode {
			RunMode::PerformLayout => {
				self.mark_non_empty();
				self.final_layout_entry = Some(CacheEntry { key, content: output });
			},
			RunMode::ComputeSize => {
				if output.margins_can_collapse_through
					|| output.top_margin != CollapsibleMarginSet::ZERO
					|| output.bottom_margin != CollapsibleMarginSet::ZERO
				{
					self.mark_non_empty();
					let index = self.collapsing_slot(&key);
					self
						.overflow
						.get_or_insert_default()
						.collapsing
						.get_or_insert_default()[index] = Some(CacheEntry {
						key,
						content: Collapsing {
							size: output.size,
							top_margin: output.top_margin,
							bottom_margin: output.bottom_margin,
							margins_can_collapse_through: output.margins_can_collapse_through,
						},
					});
					return;
				}
				self.mark_non_empty();
				if self.has_inline() && Self::measure_replaces(&self.inline_key(), &key) {
					self.set_inline(CacheEntry { key, content: output.size });
					self.recently_used_entries |= 1 << 0;
					return;
				}
				if let Some(ov) = &mut self.overflow
					&& let Some(offset) = ov
						.measures
						.iter()
						.position(|entry| Self::measure_replaces(&entry.key, &key))
				{
					ov.measures[offset] = CacheEntry { key, content: output.size };
					self.recently_used_entries |= 1 << (offset + 1);
					return;
				}
				// Until every slot is taken the cursor rests on the first
				// free one, which no recently-used bit marks.
				while self.recently_used_entries & (1 << self.next_measure_entry) != 0 {
					self.recently_used_entries &= !(1 << self.next_measure_entry);
					self.advance();
				}
				let index = usize::from(self.next_measure_entry);
				let entry = CacheEntry { key, content: output.size };
				if index == 0 {
					self.set_inline(entry);
				} else {
					let ov = self.overflow.get_or_insert_default();
					let slot = index - 1;
					if let Some(existing) = ov.measures.get_mut(slot) {
						*existing = entry;
					} else {
						let len = ov.measures.len();
						if len == ov.measures.capacity() {
							// Keep stepped growth (1 -> 2 -> 4 -> CACHE_SIZE - 1)
							// so boxes with 2–3 measurements do not reserve all
							// overflow slots on their first spill.
							let target = match len {
								0..=1 => len + 1,
								2..=3 => 4,
								_ => CACHE_SIZE - 1,
							};
							ov.measures.reserve_exact(target - len);
						}
						debug_assert_eq!(len, slot);
						ov.measures.push(entry);
					}
				}
				self.recently_used_entries |= 1 << index;
				self.advance();
			},
			RunMode::PerformHiddenLayout => {},
		}
	}

	/// Moves the eviction cursor to the next slot.
	const fn advance(&mut self) {
		self.next_measure_entry += 1;
		if self.next_measure_entry as usize == CACHE_SIZE {
			self.next_measure_entry = 0;
		}
	}

	/// The slot of the collapsing measurement for `key`: the one holding it
	/// already, else the oldest.
	fn collapsing_slot(&mut self, key: &CacheKey) -> usize {
		if let Some(index) = self
			.overflow
			.as_ref()
			.and_then(|ov| ov.collapsing.as_ref())
			.and_then(|entries| {
				entries
					.iter()
					.position(|entry| entry.as_ref().is_some_and(|entry| entry.key == *key))
			}) {
			return index;
		}
		let index = usize::from(self.next_collapsing_entry);
		self.next_collapsing_entry += 1;
		if usize::from(self.next_collapsing_entry) == COLLAPSING_SIZE {
			self.next_collapsing_entry = 0;
		}
		index
	}

	/// Drops every entry, keeping any overflow buffer warm for the next ones.
	pub fn clear(&mut self) {
		if self.is_empty() {
			return;
		}
		self.meta = (self.meta & Self::MODE_MASK) | Self::IS_EMPTY_BIT;
		self.final_layout_entry = None;
		self.inline_kd_available_space = 0;
		self.inline_parent_size = 0;
		self.inline_size = Size::ZERO;
		self.recently_used_entries = 0;
		self.next_measure_entry = 0;
		if let Some(ov) = &mut self.overflow {
			ov.measures.clear();
			if let Some(entries) = &mut ov.collapsing {
				**entries = [const { None }; COLLAPSING_SIZE];
			}
		}
		self.next_collapsing_entry = 0;
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::geometry::Line;

	/// A width-for-height measurement request at `width`.
	fn input(width: f32) -> LayoutInput {
		LayoutInput {
			run_mode: RunMode::ComputeSize,
			sizing_mode: SizingMode::InherentSize,
			axis: RequestedAxis::Both,
			known_dimensions: Size { width: Some(width), height: None },
			known_dimensions_are_definite: Size { width: true, height: true },
			parent_size: Size::NONE,
			available_space: Size::MAX_CONTENT,
			percentage_axis: AbsoluteAxis::Horizontal,
			vertical_margins_are_collapsible: Line::FALSE,
		}
	}

	/// A square output of side `side`.
	fn output(side: f32) -> LayoutOutput {
		LayoutOutput::from_outer_size(Size { width: side, height: side })
	}

	#[test]
	fn recently_used_measurements_get_a_second_chance() {
		let mut cache = Cache::new();
		for width in 0..CACHE_SIZE {
			cache.store(&input(width as f32), output(width as f32));
		}
		// Filling the cache cleared every used bit as the cursor wrapped, then
		// the next store evicts slot 0 and reading slot 1 saves it.
		cache.store(&input(CACHE_SIZE as f32), output(CACHE_SIZE as f32));
		assert_eq!(cache.get(&input(0.0)), None);
		assert_eq!(cache.get(&input(1.0)), Some(output(1.0)));
		cache.store(&input((CACHE_SIZE + 1) as f32), output((CACHE_SIZE + 1) as f32));
		assert_eq!(cache.get(&input(1.0)), Some(output(1.0)));
		assert_eq!(cache.get(&input(2.0)), None);
	}

	#[test]
	fn storing_an_existing_measurement_replaces_it() {
		let mut cache = Cache::new();
		cache.store(&input(1.0), output(1.0));
		cache.store(&input(2.0), output(2.0));
		cache.store(&input(1.0), output(3.0));
		assert_eq!(cache.measure_len(), 2);
		assert_eq!(cache.get(&input(1.0)), Some(output(3.0)));
	}

	/// `input(width)` against a percentage basis `height` px tall.
	fn input_in(width: f32, height: f32) -> LayoutInput {
		LayoutInput { parent_size: Size { width: None, height: Some(height) }, ..input(width) }
	}

	#[test]
	fn measurements_with_margin_collapse_metadata_answer_only_their_request() {
		let mut cache = Cache::new();
		let through = LayoutOutput { margins_can_collapse_through: true, ..output(1.0) };
		cache.store(&input(1.0), through);
		assert_eq!(cache.get(&input(1.0)), Some(through));
		let margin =
			LayoutOutput { top_margin: CollapsibleMarginSet::from_margin(4.0), ..output(2.0) };
		cache.store(&input(2.0), margin);
		assert_eq!(cache.get(&input(2.0)), Some(margin));
		cache.store(&input(3.0), output(3.0));
		assert_eq!(cache.get(&input_in(3.0, 9.0)), None);
		assert_eq!(cache.get(&input_in(2.0, 9.0)), None);
		assert_eq!(cache.measure_len(), 1, "they take no plain slot");
		cache.clear();
		assert_eq!(cache.get(&input(1.0)), None);
		assert_eq!(cache.get(&input(2.0)), None);
	}

	#[test]
	fn the_newest_measurement_with_margins_replaces_the_oldest() {
		let mut cache = Cache::new();
		let margin = |side: f32| LayoutOutput {
			bottom_margin: CollapsibleMarginSet::from_margin(side + 1.0),
			..output(side)
		};
		for width in 0..=COLLAPSING_SIZE {
			cache.store(&input(width as f32), margin(width as f32));
		}
		assert_eq!(cache.get(&input(0.0)), None);
		assert_eq!(cache.get(&input(1.0)), Some(margin(1.0)));
		// Measured again, a request keeps its slot.
		cache.store(&input(1.0), margin(7.0));
		assert_eq!(cache.get(&input(1.0)), Some(margin(7.0)));
		assert_eq!(cache.get(&input(COLLAPSING_SIZE as f32)), Some(margin(COLLAPSING_SIZE as f32)));
	}

	#[test]
	fn a_measurement_answers_only_its_axis_or_both() {
		let mut cache = Cache::new();
		let width = LayoutInput { axis: RequestedAxis::Horizontal, ..input(1.0) };
		cache.store(&width, output(5.0));
		assert_eq!(cache.get(&LayoutInput { axis: RequestedAxis::Vertical, ..input(1.0) }), None);
		assert_eq!(cache.get(&width), Some(output(5.0)));
		cache.store(&input(2.0), output(6.0));
		assert_eq!(
			cache.get(&LayoutInput { axis: RequestedAxis::Vertical, ..input(2.0) }),
			Some(output(6.0))
		);
	}

	#[test]
	fn another_mode_misses_and_storing_it_drops_the_entries() {
		let mut cache = Cache::new();
		cache.store(&input(1.0), output(1.0));
		let content = LayoutInput { sizing_mode: SizingMode::ContentSize, ..input(1.0) };
		let collapsing = LayoutInput { vertical_margins_are_collapsible: Line::TRUE, ..input(1.0) };
		assert_eq!(cache.get(&content), None);
		assert_eq!(cache.get(&collapsing), None);
		assert_eq!(cache.get(&input(1.0)), Some(output(1.0)));
		cache.store(&content, output(2.0));
		assert_eq!(cache.get(&input(1.0)), None);
		assert_eq!(cache.get(&content), Some(output(2.0)));
	}

	#[test]
	fn hidden_layouts_do_not_touch_the_cache() {
		let mut cache = Cache::new();
		cache.store(&input(1.0), output(1.0));
		cache.store(&LayoutInput::HIDDEN, output(2.0));
		assert_eq!(cache.get(&LayoutInput::HIDDEN), None);
		assert_eq!(cache.get(&input(1.0)), Some(output(1.0)));
	}

	#[test]
	fn inline_storage_avoids_heap_until_overflow_and_clears_cleanly() {
		let mut cache = Cache::new();
		for width in 0..INLINE_CACHE_SIZE {
			cache.store(&input(width as f32), output(width as f32));
		}
		assert_eq!(cache.measure_len(), INLINE_CACHE_SIZE);
		assert!(cache.has_inline());
		assert!(cache.overflow.is_none());
		for width in 0..INLINE_CACHE_SIZE {
			assert_eq!(cache.get(&input(width as f32)), Some(output(width as f32)));
		}

		// Storing past inline capacity spills into overflow without losing
		// the inline slot.
		for width in INLINE_CACHE_SIZE..CACHE_SIZE {
			cache.store(&input(width as f32), output(width as f32));
		}
		assert_eq!(cache.measure_len(), CACHE_SIZE);
		assert!(cache.overflow.is_some());
		// Updating a spilled entry in place preserves length and value.
		cache.store(&input((CACHE_SIZE - 1) as f32), output(99.0));
		assert_eq!(cache.measure_len(), CACHE_SIZE);
		assert_eq!(cache.get(&input((CACHE_SIZE - 1) as f32)), Some(output(99.0)));

		cache.clear();
		assert_eq!(cache.measure_len(), 0);
		assert!(!cache.has_inline());
		for width in 0..CACHE_SIZE {
			assert_eq!(cache.get(&input(width as f32)), None);
		}
		// Re-filling after clear works cleanly.
		cache.store(&input(42.0), output(42.0));
		assert_eq!(cache.measure_len(), 1);
		assert_eq!(cache.get(&input(42.0)), Some(output(42.0)));
	}

	#[test]
	fn cleared_cache_with_warm_overflow_equals_fresh_and_inline_cleared_caches() {
		// ContentSize has `CacheMode::INITIAL`, so clearing a spilled cache
		// must compare equal to `Cache::new()`.
		let content =
			|width: f32| LayoutInput { sizing_mode: SizingMode::ContentSize, ..input(width) };
		let mut spilled = Cache::new();
		for width in 0..CACHE_SIZE {
			spilled.store(&content(width as f32), output(width as f32));
		}
		spilled.store(&content(99.0), LayoutOutput {
			top_margin: CollapsibleMarginSet::from_margin(4.0),
			..output(99.0)
		});
		assert!(spilled.overflow.is_some());
		spilled.clear();
		assert!(spilled.overflow.is_some(), "clear retains warm overflow buffer");
		assert_eq!(spilled, Cache::new());
		assert_eq!(Cache::new(), spilled);

		// Two caches in the same non-initial mode where one spilled into
		// overflow (including collapsing storage) and one stayed inline must
		// also compare equal after `clear()`.
		let mut inline_only = Cache::new();
		inline_only.store(&input(1.0), output(1.0));
		inline_only.clear();

		let mut spilled_inherent = Cache::new();
		for width in 0..CACHE_SIZE {
			spilled_inherent.store(&input(width as f32), output(width as f32));
		}
		spilled_inherent
			.store(&input(50.0), LayoutOutput { margins_can_collapse_through: true, ..output(50.0) });
		spilled_inherent.clear();
		assert!(inline_only.overflow.is_none());
		assert!(spilled_inherent.overflow.is_some());
		assert_eq!(inline_only, spilled_inherent);

		// Re-populating both with identical spilled plain measurements must
		// still compare equal even though one retains an empty collapsing box.
		for width in 0..3 {
			inline_only.store(&input(width as f32), output(width as f32));
			spilled_inherent.store(&input(width as f32), output(width as f32));
		}
		assert_eq!(inline_only, spilled_inherent);
	}
}
