//! Device memory for a UI renderer's small working set: blocks of
//! [`BLOCK`] bytes per memory type that small resources share through a
//! free list, and allocations of their own for large resources, transient
//! attachments and what the driver wants alone.

use std::{
	ptr::NonNull,
	sync::atomic::{AtomicU64, Ordering},
};

use ash::vk;
use parking_lot::Mutex;

/// Bytes of a block small resources share.
const BLOCK: u64 = 4 << 20;

/// Resources from this many bytes on get an allocation of their own.
const ALONE: u64 = 1 << 20;

/// What a resource's memory is for, which picks its memory type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
	/// Read and written by the GPU only: textures and buffers.
	Device,
	/// An attachment that never leaves tile memory: lazily allocated where
	/// the device has such memory.
	Transient,
	/// Written by the CPU every frame and read by the GPU in place.
	Stream,
	/// Written by the CPU once for the GPU to copy from.
	Upload,
	/// Written by the GPU for the CPU to read.
	Readback,
}

impl Purpose {
	/// What every memory type it takes has.
	fn required(self) -> vk::MemoryPropertyFlags {
		match self {
			Self::Device | Self::Transient => vk::MemoryPropertyFlags::empty(),
			Self::Stream | Self::Upload | Self::Readback => {
				vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT
			},
		}
	}

	/// How well a memory type of `flags` serves it: higher is better.
	/// `discrete` is true when the device has a dedicated `DEVICE_LOCAL`
	/// VRAM heap distinct from system RAM (discrete desktop/laptop GPUs).
	fn score(self, flags: vk::MemoryPropertyFlags, discrete: bool) -> i32 {
		let has = |flag| i32::from(flags.contains(flag));
		let local = has(vk::MemoryPropertyFlags::DEVICE_LOCAL);
		let visible = has(vk::MemoryPropertyFlags::HOST_VISIBLE);
		let lazy = has(vk::MemoryPropertyFlags::LAZILY_ALLOCATED);
		let cached = has(vk::MemoryPropertyFlags::HOST_CACHED);
		match self {
			// Memory the CPU can see is scarcer on discrete GPUs (the BAR).
			Self::Device => 4 * local - 2 * visible - 8 * lazy,
			Self::Transient => 8 * lazy + 4 * local - 2 * visible,
			// On discrete GPUs, `DEVICE_LOCAL | HOST_VISIBLE` is the PCIe BAR
			// (often only 256 MiB without ReBAR, and mapped uncached/WC over
			// PCIe): placing per-canvas ring streams there burns VRAM/BAR and
			// stalls `memcpy` when BAR fills or faults. Prefer host-visible
			// system RAM on discrete GPUs, and unified device-local memory on
			// integrated/mobile GPUs.
			Self::Stream => {
				if discrete {
					-local - cached
				} else {
					4 * local - cached
				}
			},
			Self::Upload => -local - cached,
			Self::Readback => 4 * cached,
		}
	}
}

/// Whether `types` looks like a discrete GPU with separate non-host-visible
/// VRAM and host-visible system RAM (as opposed to unified/mobile memory).
fn is_discrete(types: &[vk::MemoryPropertyFlags]) -> bool {
	let has_vram_only = types.iter().any(|f| {
		f.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
			&& !f.contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
			&& !f.contains(vk::MemoryPropertyFlags::LAZILY_ALLOCATED)
	});
	let has_sys_ram = types.iter().any(|f| {
		f.contains(vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT)
			&& !f.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
	});
	has_vram_only && has_sys_ram
}

/// The memory types among `types` that `bits` allows and `purpose` takes,
/// the best first.
pub fn candidates(types: &[vk::MemoryPropertyFlags], bits: u32, purpose: Purpose) -> Vec<u32> {
	let required = purpose.required();
	let discrete = is_discrete(types);
	let mut found: Vec<u32> = (0..types.len() as u32)
		.filter(|&index| bits & (1 << index) != 0 && types[index as usize].contains(required))
		.collect();
	found.sort_by_key(|&index| -purpose.score(types[index as usize], discrete));
	found
}

/// The free byte ranges of a block, by offset, adjacent ones merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeList {
	/// `(offset, size)`, sorted by offset, none empty or touching another.
	free: Vec<(u64, u64)>,
}

impl FreeList {
	/// A block of `size` free bytes.
	pub fn new(size: u64) -> Self {
		Self { free: vec![(0, size)] }
	}

	/// The offset of `size` bytes aligned to `align` (a power of two), taken
	/// from the first range they fit; `None` when none has room.
	pub fn take(&mut self, size: u64, align: u64) -> Option<u64> {
		let (index, start) = self
			.free
			.iter()
			.enumerate()
			.find_map(|(index, &(offset, len))| {
				let start = offset.next_multiple_of(align);
				(start + size <= offset + len).then_some((index, start))
			})?;
		let (offset, len) = self.free[index];
		let end = start + size;
		let before = (start > offset).then_some((offset, start - offset));
		let after = (end < offset + len).then_some((end, offset + len - end));
		self
			.free
			.splice(index..=index, before.into_iter().chain(after));
		Some(start)
	}

	/// Gives back `size` bytes from `offset`, taken before.
	pub fn give(&mut self, offset: u64, size: u64) {
		let index = self.free.partition_point(|&(start, _)| start < offset);
		self.free.insert(index, (offset, size));
		// Merge with the next range, then with the previous one.
		if let Some(&(next, next_len)) = self.free.get(index + 1)
			&& offset + size == next
		{
			self.free[index].1 += next_len;
			self.free.remove(index + 1);
		}
		if index > 0 {
			let (prev, prev_len) = self.free[index - 1];
			if prev + prev_len == offset {
				self.free[index - 1].1 += self.free[index].1;
				self.free.remove(index);
			}
		}
	}

	/// Whether all of a block of `size` bytes is free.
	pub fn is_whole(&self, size: u64) -> bool {
		self.free == [(0, size)]
	}
}

/// A pointer into host-visible memory, mapped for the allocation's life.
#[derive(Clone, Copy, Debug)]
pub struct Mapped(NonNull<u8>);

// SAFETY: the pointer is into device memory mapped for the whole life of its
// allocation; whoever writes through it owns those bytes (a stream's region,
// a staging range), so sharing the address between threads is sound.
unsafe impl Send for Mapped {}
// SAFETY: as for `Send`: the address itself is plain data.
unsafe impl Sync for Mapped {}

impl Mapped {
	/// The address of the allocation's first byte.
	pub const fn ptr(self) -> *mut u8 {
		self.0.as_ptr()
	}
}

/// Memory bound to one resource.
#[derive(Debug)]
pub struct Allocation {
	/// The device memory.
	pub memory: vk::DeviceMemory,
	/// Where the resource's bytes start in it.
	pub offset: u64,
	/// Bytes taken.
	pub size:   u64,
	/// The resource's bytes, where the memory is host-visible.
	pub mapped: Option<Mapped>,
	/// A block's memory type, or `None` for an allocation of its own.
	block:      Option<(u32, bool)>,
}

/// What a resource needs of memory.
pub struct Request {
	/// The driver's requirements.
	pub needs:   vk::MemoryRequirements,
	/// What the memory is for.
	pub purpose: Purpose,
	/// A buffer (linear); else an image. They never share a block, so the
	/// device's buffer-image granularity never matters.
	pub linear:  bool,
	/// The resource, when the driver prefers it to have memory of its own.
	pub alone:   Option<Alone>,
}

/// A resource the driver wants an allocation of its own for.
#[derive(Clone, Copy, Debug)]
pub enum Alone {
	/// An image.
	Image(vk::Image),
	/// A buffer.
	Buffer(vk::Buffer),
}

/// A block of memory small resources share.
#[derive(Debug)]
struct Block {
	memory: vk::DeviceMemory,
	size:   u64,
	free:   FreeList,
	mapped: Option<Mapped>,
}

/// The blocks of one memory type, for buffers or for images.
#[derive(Debug)]
struct Pool {
	memory_type: u32,
	linear:      bool,
	blocks:      Vec<Block>,
}

/// The device's memory: [`Self::allocate`] and [`Self::free`].
#[derive(Debug)]
pub struct Allocator {
	types:     Vec<vk::MemoryPropertyFlags>,
	pools:     Mutex<Vec<Pool>>,
	/// Bytes of device memory allocated.
	allocated: AtomicU64,
}

impl Allocator {
	/// The allocator of a device with `properties`.
	pub fn new(properties: &vk::PhysicalDeviceMemoryProperties) -> Self {
		let types = properties.memory_types[..properties.memory_type_count as usize]
			.iter()
			.map(|memory_type| memory_type.property_flags)
			.collect();
		Self { types, pools: Mutex::default(), allocated: AtomicU64::new(0) }
	}

	/// Whether the device has memory that is only allocated as tile-based
	/// GPUs touch it.
	pub fn has_lazy(&self) -> bool {
		self
			.types
			.iter()
			.any(|flags| flags.contains(vk::MemoryPropertyFlags::LAZILY_ALLOCATED))
	}

	/// Bytes of device memory allocated.
	pub fn allocated(&self) -> u64 {
		self.allocated.load(Ordering::Relaxed)
	}

	/// Memory for `request`, of the best memory type that has room.
	pub fn allocate(
		&self,
		device: &ash::Device,
		request: &Request,
	) -> Result<Allocation, vk::Result> {
		let types = candidates(&self.types, request.needs.memory_type_bits, request.purpose);
		let alone = request.alone.is_some()
			|| request.needs.size >= ALONE
			|| request.purpose == Purpose::Transient;
		let mut error = vk::Result::ERROR_OUT_OF_DEVICE_MEMORY;
		for memory_type in types {
			let made = if alone {
				self.allocate_alone(device, request, memory_type)
			} else {
				self.allocate_shared(device, request, memory_type)
			};
			match made {
				Ok(allocation) => return Ok(allocation),
				Err(e) => error = e,
			}
		}
		Err(error)
	}

	/// Device memory of `size` bytes of `memory_type`, mapped if
	/// host-visible.
	fn raw(
		&self,
		device: &ash::Device,
		memory_type: u32,
		size: u64,
		alone: Option<Alone>,
	) -> Result<(vk::DeviceMemory, Option<Mapped>), vk::Result> {
		let mut dedicated = match alone {
			Some(Alone::Image(image)) => vk::MemoryDedicatedAllocateInfo::default().image(image),
			Some(Alone::Buffer(buffer)) => vk::MemoryDedicatedAllocateInfo::default().buffer(buffer),
			None => vk::MemoryDedicatedAllocateInfo::default(),
		};
		let mut info = vk::MemoryAllocateInfo::default()
			.allocation_size(size)
			.memory_type_index(memory_type);
		if alone.is_some() {
			info = info.push_next(&mut dedicated);
		}
		// SAFETY: `info` is complete and names a memory type of this device.
		let memory = unsafe { device.allocate_memory(&info, None) }?;
		let mapped = if self.types[memory_type as usize]
			.contains(vk::MemoryPropertyFlags::HOST_VISIBLE)
		{
			// SAFETY: the memory is host-visible, unmapped, and mapped whole.
			match unsafe { device.map_memory(memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty()) }
			{
				Ok(ptr) => NonNull::new(ptr.cast::<u8>()).map(Mapped),
				Err(error) => {
					// SAFETY: nothing uses the memory yet.
					unsafe { device.free_memory(memory, None) };
					return Err(error);
				},
			}
		} else {
			None
		};
		self.allocated.fetch_add(size, Ordering::Relaxed);
		Ok((memory, mapped))
	}

	/// An allocation of its own.
	fn allocate_alone(
		&self,
		device: &ash::Device,
		request: &Request,
		memory_type: u32,
	) -> Result<Allocation, vk::Result> {
		let size = request.needs.size;
		let (memory, mapped) = self.raw(device, memory_type, size, request.alone)?;
		Ok(Allocation { memory, offset: 0, size, mapped, block: None })
	}

	/// Bytes of a block shared with other resources.
	fn allocate_shared(
		&self,
		device: &ash::Device,
		request: &Request,
		memory_type: u32,
	) -> Result<Allocation, vk::Result> {
		let (size, align) = (request.needs.size, request.needs.alignment.max(1));
		let mut pools = self.pools.lock();
		let known = pools
			.iter()
			.position(|pool| pool.memory_type == memory_type && pool.linear == request.linear);
		let index = known.unwrap_or_else(|| {
			pools.push(Pool { memory_type, linear: request.linear, blocks: Vec::new() });
			pools.len() - 1
		});
		let pool = &mut pools[index];
		let found = pool
			.blocks
			.iter_mut()
			.find_map(|block| block.free.take(size, align).map(|offset| (&*block, offset)));
		let (block, offset) = if let Some(found) = found {
			found
		} else {
			let (memory, mapped) = self.raw(device, memory_type, BLOCK, None)?;
			let mut free = FreeList::new(BLOCK);
			let offset = free.take(size, align).unwrap_or(0);
			pool
				.blocks
				.push(Block { memory, size: BLOCK, free, mapped });
			(&pool.blocks[pool.blocks.len() - 1], offset)
		};
		let mapped = block.mapped.map(|base| {
			// SAFETY: `offset + size` lies inside the block, which is mapped
			// whole.
			Mapped(unsafe { base.0.add(offset as usize) })
		});
		Ok(Allocation {
			memory: block.memory,
			offset,
			size,
			mapped,
			block: Some((memory_type, request.linear)),
		})
	}

	/// Frees `allocation`, whose resource is destroyed and no submitted work
	/// reads any more.
	pub fn free(&self, device: &ash::Device, allocation: &Allocation) {
		let Some((memory_type, linear)) = allocation.block else {
			// SAFETY: the memory was allocated for the resource alone, which
			// nothing uses any more.
			unsafe { device.free_memory(allocation.memory, None) };
			self.allocated.fetch_sub(allocation.size, Ordering::Relaxed);
			return;
		};
		// Freed once unlocked: allocations need not wait for the driver.
		if let Some(block) = self.give_back(memory_type, linear, allocation) {
			// SAFETY: no resource is bound to the block any more.
			unsafe { device.free_memory(block.memory, None) };
			self.allocated.fetch_sub(block.size, Ordering::Relaxed);
		}
	}

	/// Returns `allocation`'s bytes to its block. Takes the block out when
	/// that empties it, unless it is the pool's last.
	fn give_back(&self, memory_type: u32, linear: bool, allocation: &Allocation) -> Option<Block> {
		let mut pools = self.pools.lock();
		let pool = pools
			.iter_mut()
			.find(|pool| pool.memory_type == memory_type && pool.linear == linear)?;
		let index = pool
			.blocks
			.iter()
			.position(|block| block.memory == allocation.memory)?;
		let block = &mut pool.blocks[index];
		block.free.give(allocation.offset, allocation.size);
		(block.free.is_whole(block.size) && pool.blocks.len() > 1)
			.then(|| pool.blocks.swap_remove(index))
	}

	/// Frees every block, as the device is destroyed.
	pub fn destroy(&self, device: &ash::Device) {
		for pool in self.pools.lock().drain(..) {
			for block in pool.blocks {
				// SAFETY: the device is idle and every resource is gone.
				unsafe { device.free_memory(block.memory, None) };
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use ash::vk::MemoryPropertyFlags as F;

	use super::{FreeList, Purpose, candidates};

	#[test]
	fn the_free_list_aligns_splits_and_merges_back() {
		let mut list = FreeList::new(1024);
		assert_eq!(list.take(100, 1), Some(0));
		// Aligned past the first 100 bytes, leaving a gap before it.
		assert_eq!(list.take(64, 256), Some(256));
		assert_eq!(list.take(156, 4), Some(100));
		assert_eq!(list.take(2048, 1), None);
		list.give(100, 156);
		list.give(0, 100);
		list.give(256, 64);
		assert!(list.is_whole(1024));
	}

	#[test]
	fn a_full_block_takes_nothing_until_freed() {
		let mut list = FreeList::new(256);
		assert_eq!(list.take(256, 256), Some(0));
		assert_eq!(list.take(1, 1), None);
		list.give(0, 256);
		assert_eq!(list.take(16, 16), Some(0));
	}

	#[test]
	fn memory_types_are_picked_by_purpose() {
		// A discrete GPU: VRAM, the BAR, system memory, cached system memory.
		let discrete = [
			F::DEVICE_LOCAL,
			F::DEVICE_LOCAL | F::HOST_VISIBLE | F::HOST_COHERENT,
			F::HOST_VISIBLE | F::HOST_COHERENT,
			F::HOST_VISIBLE | F::HOST_COHERENT | F::HOST_CACHED,
		];
		assert_eq!(candidates(&discrete, 0b1111, Purpose::Device)[0], 0);
		// Discrete GPUs keep per-canvas ring streams in system memory instead
		// of the finite PCIe BAR / VRAM, falling back to BAR only if needed.
		assert_eq!(candidates(&discrete, 0b1111, Purpose::Stream)[0], 2);
		assert_eq!(candidates(&discrete, 0b0011, Purpose::Stream)[0], 1);
		assert_eq!(candidates(&discrete, 0b1111, Purpose::Upload)[0], 2);
		assert_eq!(candidates(&discrete, 0b1111, Purpose::Readback)[0], 3);
		// Without lazily allocated memory a transient attachment is in VRAM.
		assert_eq!(candidates(&discrete, 0b1111, Purpose::Transient)[0], 0);
		// What the resource cannot live in is never offered.
		assert_eq!(candidates(&discrete, 0b0001, Purpose::Stream), Vec::<u32>::new());
		// A phone: unified memory, and memory only tiles ever touch.
		let phone = [
			F::DEVICE_LOCAL,
			F::DEVICE_LOCAL | F::HOST_VISIBLE | F::HOST_COHERENT,
			F::DEVICE_LOCAL | F::LAZILY_ALLOCATED,
		];
		assert_eq!(candidates(&phone, 0b111, Purpose::Transient)[0], 2);
		assert_eq!(candidates(&phone, 0b111, Purpose::Device)[0], 0);
		assert_eq!(candidates(&phone, 0b111, Purpose::Stream)[0], 1);
		assert_eq!(candidates(&phone, 0b111, Purpose::Upload)[0], 1);
	}
}
