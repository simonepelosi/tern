//! A recorder: a command buffer recorded on whichever thread holds it.

use std::{
	ffi::CString,
	ops::Range,
	sync::{Arc, atomic::Ordering},
};

use ash::vk;
use smallvec::SmallVec;
use stencil_math::Rect;

use super::{
	Vulkan,
	device::{Core, Keep, Recorder, Rendering, sync},
	pass::{self, Plan},
	resources::{Bindings, Buffer, Pipeline, Texture},
	stopwatch::Watch,
};
use crate::gpu::{
	Error, MAX_GROUPS, backend,
	types::{PassDesc, TextureCopy},
};

/// Imagination's PCI vendor id. On its `PowerVR` GPUs, a pass whose vertex
/// shaders start while an earlier pass still draws can leave tiles, or the
/// whole frame, in the clear color (seen on a Pixel 10 Pro).
const IMAGINATION: u32 = 0x1010;

/// A layout transition to record as a pass ends.
#[derive(Clone, Copy, Debug)]
struct Transition {
	image:  vk::Image,
	aspect: vk::ImageAspectFlags,
	old:    vk::ImageLayout,
	new:    vk::ImageLayout,
}

/// What ending the open pass does.
#[derive(Debug, Default)]
struct Open {
	/// It runs as dynamic rendering (else as a render pass).
	dynamic: bool,
	/// Nothing was begun (what it needed could not be made): its draws are
	/// dropped.
	skipped: bool,
	/// Layout transitions after dynamic rendering.
	after:   SmallVec<[Transition; 2]>,
	/// The end stamp to write.
	stamp:   Option<(Arc<Watch>, u32)>,
	/// A debug label is open.
	label:   bool,
}

/// The descriptor set and dynamic offsets currently bound at one group.
type BoundSet = (vk::DescriptorSet, SmallVec<[u32; 8]>);

/// A recorder of commands.
pub struct Commands {
	core:       Arc<Core>,
	recorder:   Option<Recorder>,
	keep:       Vec<Keep>,
	stamps:     Vec<(Arc<Watch>, u32)>,
	/// The current pipeline's layout.
	layout:     vk::PipelineLayout,
	/// The pass being recorded.
	open:       Option<Open>,
	/// Groups whose last bind failed: draws are dropped until they bind.
	broken:     u8,
	/// Last bound descriptor set and dynamic offsets per group in this pass.
	bound_sets: [Option<BoundSet>; MAX_GROUPS],
}

impl std::fmt::Debug for Commands {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Commands")
			.field("recorder", &self.recorder)
			.field("held", &self.keep.len())
			.finish_non_exhaustive()
	}
}

impl Drop for Commands {
	fn drop(&mut self) {
		if let Some(recorder) = self.recorder.take() {
			// Unsubmitted: its pool is reset before it records again.
			let _ = self.core.end(&recorder);
			self.core.recycle(recorder);
		}
	}
}

/// What a submission takes of a recorder.
pub type Finished = (Recorder, Vec<Keep>, Vec<(Arc<Watch>, u32)>);

impl Commands {
	/// A recorder recording.
	pub fn new(core: &Arc<Core>) -> Result<Self, Error> {
		if core.lost() {
			return Err(Core::gone("commands"));
		}
		Ok(Self {
			recorder:   Some(core.recorder()?),
			core:       Arc::clone(core),
			keep:       Vec::new(),
			stamps:     Vec::new(),
			layout:     vk::PipelineLayout::null(),
			open:       None,
			broken:     0,
			bound_sets: [const { None }; MAX_GROUPS],
		})
	}

	/// Ends recording, for submission.
	pub fn finish(mut self) -> Result<Finished, Error> {
		let Some(recorder) = self.recorder.take() else {
			return Err(Error::Gpu(
				stencil_i18n::tr!("error.a_recorder_was_submitted_twice").into_owned(),
			));
		};
		if let Err(error) = self.core.end(&recorder) {
			self.core.recycle(recorder);
			return Err(error);
		}
		Ok((recorder, std::mem::take(&mut self.keep), std::mem::take(&mut self.stamps)))
	}

	/// The command buffer, while recording.
	fn cb(&self) -> vk::CommandBuffer {
		self
			.recorder
			.as_ref()
			.map_or(vk::CommandBuffer::null(), |recorder| recorder.cb)
	}

	/// Whether draws are recorded: a pass began and every group bound.
	fn drawing(&self) -> bool {
		self.recorder.is_some()
			&& self.broken == 0
			&& self.open.as_ref().is_some_and(|open| !open.skipped)
	}

	/// Opens a debug label named `label`, with the validation layers on.
	fn label(&self, label: &str) -> bool {
		let Some(debug) = &self.core.debug else {
			return false;
		};
		let Ok(name) = CString::new(label) else {
			return false;
		};
		let info = vk::DebugUtilsLabelEXT::default().label_name(&name);
		// SAFETY: the buffer is recording.
		unsafe { debug.cmd_begin_debug_utils_label(self.cb(), &info) };
		true
	}

	/// Begins `plan` as dynamic rendering, after the barrier that takes its
	/// attachments from where they rest.
	fn begin_dynamic(
		&self,
		rendering: &Rendering,
		plan: &Plan,
		desc: &PassDesc<'_, Vulkan>,
		open: &mut Open,
	) {
		let cb = self.cb();
		let raw = &self.core.raw;
		let mut before: SmallVec<[vk::ImageMemoryBarrier<'_>; 3]> = SmallVec::new();
		let mut attachments: SmallVec<[(&Texture, pass::Ops); 3]> = SmallVec::new();
		attachments.push((desc.color, plan.key.color.ops));
		if let (Some(resolve), Some(ops)) = (desc.resolve, plan.key.resolve) {
			attachments.push((resolve, ops.ops));
		}
		if let (Some(depth), Some(ops)) = (desc.depth, plan.key.depth) {
			attachments.push((depth, ops.ops));
		}
		for (texture, ops) in &attachments {
			let inner = &texture.0;
			if ops.before != ops.during || ops.before == vk::ImageLayout::UNDEFINED {
				before.push(sync::image(
					inner.image,
					inner.aspect,
					ops.before,
					ops.during,
					sync::EARLIER_WRITES,
					sync::PASS_ACCESS,
				));
			}
			if ops.during != ops.after {
				open.after.push(Transition {
					image:  inner.image,
					aspect: inner.aspect,
					old:    ops.during,
					new:    ops.after,
				});
			}
		}
		let memory = [vk::MemoryBarrier::default()
			.src_access_mask(sync::EARLIER_WRITES)
			.dst_access_mask(sync::PASS_ACCESS)];
		// SAFETY: the buffer records outside any pass.
		unsafe {
			raw.cmd_pipeline_barrier(
				cb,
				sync::EARLIER,
				self.pass_stages(),
				vk::DependencyFlags::empty(),
				&memory,
				&[],
				&before,
			);
		}
		let color = desc.color.0.as_ref();
		let mut color_attachment = vk::RenderingAttachmentInfo::default()
			.image_view(color.attach)
			.image_layout(plan.key.color.ops.during)
			.load_op(plan.key.color.ops.load)
			.store_op(plan.key.color.ops.store)
			.clear_value(vk::ClearValue { color: vk::ClearColorValue { float32: plan.clear.0 } });
		if let Some(resolve) = desc.resolve {
			color_attachment = color_attachment
				.resolve_mode(vk::ResolveModeFlags::AVERAGE)
				.resolve_image_view(resolve.0.attach)
				.resolve_image_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL);
		}
		let colors = [color_attachment];
		let depth_attachment = desc.depth.zip(plan.key.depth).map(|(depth, attachment)| {
			vk::RenderingAttachmentInfo::default()
				.image_view(depth.0.attach)
				.image_layout(attachment.ops.during)
				.load_op(attachment.ops.load)
				.store_op(attachment.ops.store)
				.clear_value(vk::ClearValue {
					depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 },
				})
		});
		let mut info = vk::RenderingInfo::default()
			.render_area(pass::rect(plan.area))
			.layer_count(1)
			.color_attachments(&colors);
		if let Some(depth) = &depth_attachment {
			info = info.depth_attachment(depth);
		}
		// SAFETY: the attachments are live, in the layouts named, and the
		// device has dynamic rendering.
		unsafe {
			match rendering {
				Rendering::Core => raw.cmd_begin_rendering(cb, &info),
				Rendering::Khr(khr) => khr.cmd_begin_rendering(cb, &info),
			}
		}
		open.dynamic = true;
	}

	/// Begins `plan` as a render pass; false when its render pass or
	/// framebuffer could not be made.
	fn begin_render_pass(&mut self, plan: &Plan, desc: &PassDesc<'_, Vulkan>) -> bool {
		let made = self.core.render_pass(&plan.key).and_then(|render_pass| {
			desc
				.color
				.framebuffer(render_pass.raw, desc.resolve, desc.depth)
				.map(|framebuffer| (render_pass, framebuffer))
		});
		let (render_pass, framebuffer) = match made {
			Ok(made) => made,
			Err(error) => {
				self.core.faults.raise(error);
				return false;
			},
		};
		let cb = self.cb();
		let memory = [vk::MemoryBarrier::default()
			.src_access_mask(sync::EARLIER_WRITES)
			.dst_access_mask(sync::PASS_ACCESS)];
		let area = pass::align_area(plan.area, render_pass.granularity, desc.color.0.size);
		// One clear value per attachment, in the render pass's order; the
		// resolve's is not read.
		let mut clears: SmallVec<[vk::ClearValue; 3]> = SmallVec::new();
		clears.push(vk::ClearValue { color: vk::ClearColorValue { float32: plan.clear.0 } });
		if desc.resolve.is_some() {
			clears.push(vk::ClearValue { color: vk::ClearColorValue { float32: [0.0; 4] } });
		}
		if desc.depth.is_some() {
			clears.push(vk::ClearValue {
				depth_stencil: vk::ClearDepthStencilValue { depth: 1.0, stencil: 0 },
			});
		}
		let info = vk::RenderPassBeginInfo::default()
			.render_pass(render_pass.raw)
			.framebuffer(framebuffer.raw)
			.render_area(pass::rect(area))
			.clear_values(&clears);
		// SAFETY: the barrier records outside any pass; the framebuffer fits
		// the render pass and its views are live.
		unsafe {
			self.core.raw.cmd_pipeline_barrier(
				cb,
				sync::EARLIER,
				self.pass_stages(),
				vk::DependencyFlags::empty(),
				&memory,
				&[],
				&[],
			);
			self
				.core
				.raw
				.cmd_begin_render_pass(cb, &info, vk::SubpassContents::INLINE);
		}
		self.keep.push(Keep::Framebuffer(framebuffer));
		true
	}

	/// The stages of a pass that wait for earlier work ([`pass_stages`]).
	fn pass_stages(&self) -> vk::PipelineStageFlags {
		pass_stages(self.core.vendor, self.core.vertex_textures.load(Ordering::Acquire))
	}
}

/// The stages of a pass that wait for earlier work: the vertex shader too
/// once a layout samples textures there, and on `PowerVR`
/// ([`IMAGINATION`]).
fn pass_stages(vendor: u32, vertex_textures: bool) -> vk::PipelineStageFlags {
	if vertex_textures || vendor == IMAGINATION {
		sync::PASS | vk::PipelineStageFlags::VERTEX_SHADER
	} else {
		sync::PASS
	}
}

/// Returns the descriptor set currently bound at `group` when that group is
/// healthy.
fn bound_set(bound_sets: &[Option<BoundSet>], broken: u8, group: u32) -> Option<vk::DescriptorSet> {
	let slot = group as usize;
	let bit = 1_u8 << slot.min(MAX_GROUPS);
	if broken & bit != 0 {
		return None;
	}
	bound_sets.get(slot)?.as_ref().map(|(set, _)| *set)
}

/// Returns whether `group` already has `(set, dynamic)` bound and healthy.
fn is_bound(
	bound_sets: &[Option<BoundSet>],
	broken: u8,
	group: u32,
	set: vk::DescriptorSet,
	dynamic: &[u32],
) -> bool {
	let slot = group as usize;
	let bit = 1_u8 << slot.min(MAX_GROUPS);
	if broken & bit != 0 {
		return false;
	}
	bound_sets
		.get(slot)
		.and_then(Option::as_ref)
		.is_some_and(|(bound_set, bound_dynamic)| {
			*bound_set == set && bound_dynamic.as_slice() == dynamic
		})
}

impl backend::Commands<Vulkan> for Commands {
	fn begin_pass(&mut self, desc: &PassDesc<'_, Vulkan>) {
		self.bound_sets = [const { None }; MAX_GROUPS];
		let mut open = Open::default();
		if self.recorder.is_none() {
			open.skipped = true;
			self.open = Some(open);
			return;
		}
		let cb = self.cb();
		let plan = pass::plan(
			desc.color.target(),
			desc.resolve.map(Texture::target),
			desc.depth.map(Texture::target),
			desc.load,
			desc.store,
			desc.area,
		);
		if let Some(stamp) = &desc.stamp {
			let watch = &stamp.watch.0;
			let first = stamp.lap * 2;
			// SAFETY: the buffer records outside any pass; the queries are the
			// pool's.
			unsafe {
				if stamp.begin {
					self.core.raw.cmd_reset_query_pool(cb, watch.pool, first, 1);
					self.core.raw.cmd_write_timestamp(
						cb,
						vk::PipelineStageFlags::TOP_OF_PIPE,
						watch.pool,
						first,
					);
					self.stamps.push((Arc::clone(watch), first));
				}
				if stamp.end {
					self
						.core
						.raw
						.cmd_reset_query_pool(cb, watch.pool, first + 1, 1);
					open.stamp = Some((Arc::clone(watch), first + 1));
				}
			}
			self.keep.push(Keep::Watch(Arc::clone(watch)));
		}
		open.label = self.label(desc.label);
		let core = Arc::clone(&self.core);
		match &core.rendering {
			Some(rendering) => self.begin_dynamic(rendering, &plan, desc, &mut open),
			None => open.skipped = !self.begin_render_pass(&plan, desc),
		}
		if !open.skipped {
			let size = desc.color.0.size;
			let viewport = [vk::Viewport {
				x:         0.0,
				y:         size[1] as f32,
				width:     size[0] as f32,
				height:    -(size[1] as f32),
				min_depth: 0.0,
				max_depth: 1.0,
			}];
			// SAFETY: the pass is open.
			unsafe {
				self.core.raw.cmd_set_viewport(cb, 0, &viewport);
				self
					.core
					.raw
					.cmd_set_scissor(cb, 0, &[pass::rect(plan.area)]);
			}
		}
		for texture in std::iter::once(desc.color)
			.chain(desc.resolve)
			.chain(desc.depth)
		{
			self.keep.push(Keep::Texture(texture.clone()));
		}
		self.broken = 0;
		self.open = Some(open);
	}

	fn end_pass(&mut self) {
		let Some(open) = self.open.take() else {
			return;
		};
		self.bound_sets = [const { None }; MAX_GROUPS];
		let cb = self.cb();
		if self.recorder.is_none() {
			return;
		}
		let raw = &self.core.raw;
		if !open.skipped {
			if open.dynamic {
				let after: SmallVec<[vk::ImageMemoryBarrier<'_>; 2]> = open
					.after
					.iter()
					.map(|t| {
						sync::image(
							t.image,
							t.aspect,
							t.old,
							t.new,
							sync::PASS_WRITE_ACCESS,
							sync::LATER_ACCESS,
						)
					})
					.collect();
				// SAFETY: dynamic rendering is open in the buffer.
				unsafe {
					match &self.core.rendering {
						Some(Rendering::Core) => raw.cmd_end_rendering(cb),
						Some(Rendering::Khr(khr)) => khr.cmd_end_rendering(cb),
						None => {},
					}
					if !after.is_empty() {
						raw.cmd_pipeline_barrier(
							cb,
							sync::PASS_WRITES,
							sync::AFTER_PASS,
							vk::DependencyFlags::empty(),
							&[],
							&[],
							&after,
						);
					}
				}
			} else {
				// SAFETY: a render pass is open in the buffer.
				unsafe { raw.cmd_end_render_pass(cb) };
			}
		}
		if let Some((watch, query)) = open.stamp {
			// SAFETY: the buffer records outside any pass; the query was reset
			// before the pass.
			unsafe {
				raw.cmd_write_timestamp(cb, vk::PipelineStageFlags::BOTTOM_OF_PIPE, watch.pool, query);
			}
			self.stamps.push((watch, query));
		}
		if open.label
			&& let Some(debug) = &self.core.debug
		{
			// SAFETY: the label was opened in this buffer.
			unsafe { debug.cmd_end_debug_utils_label(cb) };
		}
	}

	fn viewport(&mut self, rect: Rect) {
		if self.open.as_ref().is_none_or(|open| open.skipped) || self.recorder.is_none() {
			return;
		}
		// Clip space is y-up: the viewport flips y.
		let viewport = [vk::Viewport {
			x:         rect.x,
			y:         rect.y + rect.h,
			width:     rect.w,
			height:    -rect.h,
			min_depth: 0.0,
			max_depth: 1.0,
		}];
		// SAFETY: a pass is open.
		unsafe { self.core.raw.cmd_set_viewport(self.cb(), 0, &viewport) };
	}

	fn scissor(&mut self, rect: [u32; 4]) {
		if self.open.as_ref().is_none_or(|open| open.skipped) || self.recorder.is_none() {
			return;
		}
		// SAFETY: a pass is open.
		unsafe {
			self
				.core
				.raw
				.cmd_set_scissor(self.cb(), 0, &[pass::rect(rect)]);
		}
	}

	fn pipeline(&mut self, pipeline: &Pipeline) {
		if self.open.as_ref().is_none_or(|open| open.skipped) || self.recorder.is_none() {
			return;
		}
		// SAFETY: a pass is open; the pipeline fits its attachments.
		unsafe {
			self.core.raw.cmd_bind_pipeline(
				self.cb(),
				vk::PipelineBindPoint::GRAPHICS,
				pipeline.0.raw,
			);
		}
		let layout = pipeline.0.layout.0.raw;
		if self.layout != layout {
			self.layout = layout;
			self.bound_sets = [const { None }; MAX_GROUPS];
		}
		self.keep.push(Keep::Pipeline(pipeline.clone()));
	}

	fn bind(&mut self, group: u32, bindings: &Bindings, offsets: &[u32]) {
		if self.open.as_ref().is_none_or(|open| open.skipped) || self.recorder.is_none() {
			return;
		}
		let slot = group as usize;
		let bit = 1_u8 << slot.min(MAX_GROUPS);
		let current_set = bound_set(&self.bound_sets, self.broken, group);
		match bindings.0.resolve_cached(offsets, current_set) {
			Ok((set, dynamic, follow)) => {
				if is_bound(&self.bound_sets, self.broken, group, set, &dynamic) {
					return;
				}
				// SAFETY: a pipeline of a layout with this group is bound, and the
				// set's layout equals the group's.
				unsafe {
					self.core.raw.cmd_bind_descriptor_sets(
						self.cb(),
						vk::PipelineBindPoint::GRAPHICS,
						self.layout,
						group,
						&[set],
						&dynamic,
					);
				}
				self.broken &= !bit;
				if let Some(entry) = self.bound_sets.get_mut(slot) {
					*entry = Some((set, dynamic));
				}
				if current_set != Some(set) {
					self.keep.push(Keep::Bindings(bindings.clone()));
					if let Some(follow) = follow {
						self.keep.push(Keep::Set(follow));
					}
				}
			},
			Err(error) => {
				self.core.faults.raise(error);
				self.broken |= bit;
				if let Some(entry) = self.bound_sets.get_mut(slot) {
					*entry = None;
				}
			},
		}
	}

	fn vertices(&mut self, slot: u32, buffer: &Buffer, offset: u64) {
		if !self.drawing() {
			return;
		}
		// SAFETY: a pass is open; the buffer is a vertex buffer.
		unsafe {
			self
				.core
				.raw
				.cmd_bind_vertex_buffers(self.cb(), slot, &[buffer.0.raw], &[offset]);
		}
		self.keep.push(Keep::Buffer(buffer.clone()));
	}

	fn indices(&mut self, buffer: &Buffer, offset: u64) {
		if !self.drawing() {
			return;
		}
		// SAFETY: a pass is open; the buffer is an index buffer.
		unsafe {
			self.core.raw.cmd_bind_index_buffer(
				self.cb(),
				buffer.0.raw,
				offset,
				vk::IndexType::UINT32,
			);
		}
		self.keep.push(Keep::Buffer(buffer.clone()));
	}

	fn draw(&mut self, vertices: Range<u32>, instances: Range<u32>) {
		if !self.drawing() {
			return;
		}
		// SAFETY: a pass is open with a pipeline and everything it reads.
		unsafe {
			self.core.raw.cmd_draw(
				self.cb(),
				vertices.len() as u32,
				instances.len() as u32,
				vertices.start,
				instances.start,
			);
		}
	}

	fn draw_indexed(&mut self, indices: Range<u32>, base_vertex: i32, instances: Range<u32>) {
		if !self.drawing() {
			return;
		}
		// SAFETY: as for `draw`, with an index buffer bound.
		unsafe {
			self.core.raw.cmd_draw_indexed(
				self.cb(),
				indices.len() as u32,
				instances.len() as u32,
				indices.start,
				base_vertex,
				instances.start,
			);
		}
	}

	fn copy(&mut self, copy: &TextureCopy<'_, Vulkan>) {
		if self.recorder.is_none() || self.open.is_some() {
			return;
		}
		let (src, dst) = (&copy.src.0, &copy.dst.0);
		let barrier = |inner: &super::resources::TextureInner, old, new, src_access, dst_access| {
			sync::image(inner.image, inner.aspect, old, new, src_access, dst_access)
		};
		let into = [
			barrier(
				src,
				src.rest,
				vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
				sync::EARLIER_WRITES,
				vk::AccessFlags::TRANSFER_READ,
			),
			barrier(
				dst,
				dst.rest,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				sync::EARLIER_WRITES,
				vk::AccessFlags::TRANSFER_WRITE,
			),
		];
		let back = [
			barrier(
				src,
				vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
				src.rest,
				vk::AccessFlags::empty(),
				sync::LATER_ACCESS,
			),
			barrier(
				dst,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				dst.rest,
				vk::AccessFlags::TRANSFER_WRITE,
				sync::LATER_ACCESS,
			),
		];
		let layers = |inner: &super::resources::TextureInner, base| vk::ImageSubresourceLayers {
			aspect_mask:      inner.aspect,
			mip_level:        0,
			base_array_layer: base,
			layer_count:      copy.layers,
		};
		let region = vk::ImageCopy {
			src_subresource: layers(src, 0),
			src_offset:      vk::Offset3D { x: copy.src_at[0] as i32, y: copy.src_at[1] as i32, z: 0 },
			dst_subresource: layers(dst, copy.dst_layer),
			dst_offset:      vk::Offset3D { x: copy.dst_at[0] as i32, y: copy.dst_at[1] as i32, z: 0 },
			extent:          vk::Extent3D { width: copy.size[0], height: copy.size[1], depth: 1 },
		};
		let cb = self.cb();
		let raw = &self.core.raw;
		// SAFETY: the buffer records outside any pass; the region lies inside
		// both textures, which are distinct.
		unsafe {
			raw.cmd_pipeline_barrier(
				cb,
				sync::EARLIER,
				vk::PipelineStageFlags::TRANSFER,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&into,
			);
			raw.cmd_copy_image(
				cb,
				src.image,
				vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
				dst.image,
				vk::ImageLayout::TRANSFER_DST_OPTIMAL,
				&[region],
			);
			raw.cmd_pipeline_barrier(
				cb,
				vk::PipelineStageFlags::TRANSFER,
				sync::LATER,
				vk::DependencyFlags::empty(),
				&[],
				&[],
				&back,
			);
		}
		self.keep.push(Keep::Texture(copy.src.clone()));
		self.keep.push(Keep::Texture(copy.dst.clone()));
	}
}

#[cfg(test)]
mod tests {
	use ash::vk::{self, Handle as _};
	use smallvec::smallvec;

	use super::{BoundSet, IMAGINATION, MAX_GROUPS, bound_set, is_bound, pass_stages};

	fn set(id: u64) -> vk::DescriptorSet {
		vk::DescriptorSet::from_raw(id)
	}

	/// `PowerVR` can blank a frame whose vertex work overlaps an earlier pass;
	/// other GPUs keep the overlap, which is faster.
	#[test]
	fn powervr_passes_wait_before_their_vertex_shaders() {
		let vertex = vk::PipelineStageFlags::VERTEX_SHADER;
		assert!(pass_stages(IMAGINATION, false).contains(vertex));
		assert!(!pass_stages(0x5143, false).intersects(vertex));
	}

	#[test]
	fn bind_dedup_matches_same_set_and_dynamic_offsets_only_when_healthy() {
		let mut bound: [Option<BoundSet>; MAX_GROUPS] = [const { None }; MAX_GROUPS];
		assert_eq!(bound_set(&bound, 0, 0), None);
		assert!(!is_bound(&bound, 0, 0, set(1), &[0, 64]));

		bound[0] = Some((set(1), smallvec![0, 64]));
		assert_eq!(bound_set(&bound, 0, 0), Some(set(1)));
		assert!(is_bound(&bound, 0, 0, set(1), &[0, 64]));
		// Different dynamic offsets still require a rebind, though the set
		// matches.
		assert!(!is_bound(&bound, 0, 0, set(1), &[0, 128]));
		// Different descriptor set requires a rebind.
		assert!(!is_bound(&bound, 0, 0, set(2), &[0, 64]));
		// Broken bit forces rebind even if set and offsets match.
		assert_eq!(bound_set(&bound, 1, 0), None);
		assert!(!is_bound(&bound, 1, 0, set(1), &[0, 64]));
		bound[1] = Some((set(2), smallvec![16]));
		assert!(is_bound(&bound, 0, 1, set(2), &[16]));
		assert_eq!(bound_set(&bound, 1 << 1, 1), None);
		assert!(!is_bound(&bound, 1 << 1, 1, set(2), &[16]));
		// Out-of-range group never panics.
		assert_eq!(bound_set(&bound, 0, MAX_GROUPS as u32), None);
		assert!(!is_bound(&bound, 0, MAX_GROUPS as u32, set(1), &[]));
	}
}
