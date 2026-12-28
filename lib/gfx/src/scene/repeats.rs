//! Late-bound placements in a display list. A recording carries their sparse
//! insertion points through either kind of append; only a completed frame
//! knows which drawings it is worthwhile to rasterize separately.

use super::*;

type PaintDrawing = dyn Fn(&mut Scene, Vec2) + Send + Sync;

/// One immutable, self-contained drawing on a fixed raster grid. Share the
/// same handle for placements with identical ink, size, density and phase.
/// No recording or canvas is made by constructing this handle.
pub struct RepeatDrawing {
	id:       FragmentId,
	size:     Size,
	paint:    Box<PaintDrawing>,
	fragment: OnceLock<Arc<Fragment>>,
}

impl RepeatDrawing {
	/// `paint` records the drawing at the supplied top-left (in logical px).
	/// Its ink must fit in `size` and be independent of the backdrop and
	/// mutable external resources. Emit only immutable leaf ink: no fragment
	/// references, repeatable placements, animated slots or external images.
	/// Placement and surrounding clips stay with the caller, so they need
	/// not be part of the drawing's identity.
	pub fn new(size: Size, paint: impl Fn(&mut Scene, Vec2) + Send + Sync + 'static) -> Self {
		Self { id: FragmentId::next(), size, paint: Box::new(paint), fragment: OnceLock::new() }
	}

	fn paint_fragment(&self, out: &mut Scene, at: Vec2) {
		let fragment = self.fragment.get_or_init(|| {
			let mut scene = Scene::new(stencil_color::Rgba8::TRANSPARENT);
			(self.paint)(&mut scene, Vec2::ZERO);
			Arc::new(Fragment { id: self.id, version: 1, size: self.size, origin: Vec2::ZERO, scene })
		});
		out.fragment(Rect::from_origin_size(at, self.size), fragment);
	}
}

#[derive(Clone)]
pub(super) struct Placement {
	pub(super) at: Ref,
	origin:        Vec2,
	drawing:       Arc<RepeatDrawing>,
}

impl Placement {
	pub(super) fn shifted(mut self, by: Ref) -> Self {
		self.at.cmd += by.cmd;
		self.at.images += by.images;
		self.at.slots += by.slots;
		self
	}
}

impl Scene {
	/// Places `drawing` at this point in paint order. Once in the completed
	/// frame, it paints directly into this canvas. Twice or more, every
	/// placement, including the first, composites the same retained raster,
	/// except one directly inside a rotated or skewed layer, which paints
	/// directly so the layer can draw it through its transform.
	pub fn repeatable(&mut self, origin: Vec2, drawing: &Arc<RepeatDrawing>) {
		self
			.repeats
			.push(Placement { at: self.boundary(), origin, drawing: Arc::clone(drawing) });
		self.has_repeats = true;
		self.stamp.forget();
	}

	fn boundary(&self) -> Ref {
		Ref {
			cmd:    arena_index(self.command_count()),
			images: arena_index(self.images.len()),
			slots:  arena_index(self.slots.len()),
		}
	}

	pub(crate) const fn has_repeat_drawings(&self) -> bool {
		self.has_repeats
	}

	/// A source version can have two realizations across frames. Ordinary
	/// recordings keep their existing version-only comparison.
	pub(crate) fn realization(&self) -> u64 {
		if self.realized { self.stamp() } else { 0 }
	}

	pub(crate) fn repeat_ids(&self) -> impl ExactSizeIterator<Item = FragmentId> + '_ {
		self.repeats.iter().map(|p| p.drawing.id)
	}

	/// Produces a standalone, ordinary scene. Only local buffers are copied;
	/// spliced chunks stay in their original immutable physical buffers. Walks
	/// insertion points and the sparse indexes, not the individual commands.
	pub(crate) fn realize(&self, shared: &HashSet<FragmentId>) -> Self {
		let mut out = Self {
			data: self.data.clone(),
			glyphs: self.glyphs.clone(),
			glyph_effects: self.glyph_effects.clone(),
			points: self.points.clone(),
			leases: self.leases.clone(),
			deferred_rasters: self.deferred_rasters,
			realized: true,
			..Self::new(self.ground)
		};
		out.cmds.reserve(self.cmds.len() + self.repeats.len());
		out.refs.reserve(
			self.refs.len()
				+ if shared.is_empty() {
					0
				} else {
					self.repeats.len()
				},
		);
		out.structure.reserve(self.structure.len());
		out.paths.reserve(self.paths.len());
		out.images.reserve(self.images.len());
		out.slots.reserve(self.slots.len());
		out.pieces.reserve(self.pieces.len());
		out.fixups.reserve(self.fixups.len());
		out.glyph_runs.reserve(self.glyph_runs.len());
		#[cfg(feature = "custom-gpu")]
		out.nodes.reserve(self.nodes.len());
		let mut cursor = CopyRuns {
			scene: self,
			refs: &self.refs,
			structure: &self.structure,
			paths: &self.paths,
			fixups: &self.fixups,
			glyphs: &self.glyph_runs,
			#[cfg(feature = "custom-gpu")]
			nodes: &self.nodes,
		};
		let mut from = Ref { cmd: 0, images: 0, slots: 0 };
		if shared.is_empty() {
			for p in &self.repeats {
				cursor.copy(from, p.at, &mut out);
				from = p.at;
				(p.drawing.paint)(&mut out, p.origin);
			}
		} else {
			// Whether each open layer rotates or skews, innermost last.
			let mut turned = Vec::new();
			let mut structure = self.structure.iter().peekable();
			for p in &self.repeats {
				cursor.copy(from, p.at, &mut out);
				from = p.at;
				if shared.contains(&p.drawing.id) {
					while let Some(&at) = structure.next_if(|&&at| at < p.at.cmd) {
						match self.command(at as usize) {
							(owner, Cmd::PushLayer(layer)) => {
								turned.push(crate::raster::turns(&owner.data.layer(*layer).transform));
							},
							(_, Cmd::PopLayer) => {
								turned.pop();
							},
							_ => {},
						}
					}
					// A retained raster in a turned layer would be resampled at an
					// angle, and keeps the layer from drawing through its transform
					// (`Canvas::affine_folded`): direct ink stays sharp there.
					if turned.last() != Some(&true) {
						p.drawing.paint_fragment(&mut out, p.origin);
						continue;
					}
				}
				(p.drawing.paint)(&mut out, p.origin);
			}
		}
		cursor.copy(from, self.boundary(), &mut out);
		out
	}
}

/// Copies successive ordinary spans around the late-bound insertions. Arena
/// handles stay valid: the local payloads prefix the destination's arenas;
/// a cached range keeps its original owner. Indexes move by the length of
/// the inserted commands, never by searching the commands for payloads.
struct CopyRuns<'a> {
	scene:     &'a Scene,
	refs:      &'a [Ref],
	structure: &'a [u32],
	paths:     &'a [u32],
	fixups:    &'a [u32],
	glyphs:    &'a [(usize, u64)],
	#[cfg(feature = "custom-gpu")]
	nodes:     &'a [u32],
}

#[inline]
fn prefix<'a, T>(remaining: &mut &'a [T], before: impl Fn(&T) -> bool) -> &'a [T] {
	if remaining.first().is_none_or(|x| !before(x)) {
		return &[];
	}
	if remaining.last().is_some_and(&before) {
		return std::mem::take(remaining);
	}
	let (first, rest) = remaining.split_at(remaining.partition_point(before));
	*remaining = rest;
	first
}

impl CopyRuns<'_> {
	fn copy_local(&mut self, range: Range<usize>, out: &mut Scene) {
		let delta = out.cmds.len() - range.start;
		let fixups = prefix(&mut self.fixups, |&i| (i as usize) < range.end);
		if delta == 0 {
			out.fixups.extend_from_slice(fixups);
		} else {
			out.fixups.extend(fixups.iter().map(|i| i + delta as u32));
		}
		let glyphs = prefix(&mut self.glyphs, |&(i, _)| i < range.end);
		if delta == 0 {
			out.glyph_runs.extend_from_slice(glyphs);
		} else {
			out.glyph_runs
				.extend(glyphs.iter().map(|&(i, key)| (i + delta, key)));
		}
		out.cmds.extend_from_slice(&self.scene.cmds[range]);
	}

	fn copy(&mut self, from: Ref, to: Ref, out: &mut Scene) {
		if from.cmd == to.cmd {
			return;
		}
		let shift = arena_index(out.command_count()) - from.cmd;
		let images = arena_index(out.images.len()) - from.images;
		let slots = arena_index(out.slots.len()) - from.slots;
		let refs = prefix(&mut self.refs, |r| r.cmd < to.cmd);
		if shift == 0 && images == 0 && slots == 0 {
			out.refs.extend_from_slice(refs);
		} else {
			out.refs.extend(refs.iter().map(|r| Ref {
				cmd:    r.cmd + shift,
				images: r.images + images,
				slots:  r.slots + slots,
			}));
		}
		let indices = |src: &mut &[u32], dst: &mut Vec<u32>| {
			let slice = prefix(src, |&i| i < to.cmd);
			if shift == 0 {
				dst.extend_from_slice(slice);
			} else {
				dst.extend(slice.iter().map(|i| i + shift));
			}
		};
		indices(&mut self.structure, &mut out.structure);
		indices(&mut self.paths, &mut out.paths);
		#[cfg(feature = "custom-gpu")]
		indices(&mut self.nodes, &mut out.nodes);
		out.images
			.extend_from_slice(&self.scene.images[from.images as usize..to.images as usize]);
		out.slots
			.extend_from_slice(&self.scene.slots[from.slots as usize..to.slots as usize]);
		if self.scene.pieces.is_empty() {
			self.copy_local(from.cmd as usize..to.cmd as usize, out);
			return;
		}
		for (owner, range) in self.scene.runs(from.cmd as usize..to.cmd as usize) {
			if let Some(owner) = owner {
				out.pieces.push(Piece {
					end: out.command_count() + range.len(),
					before: out.cmds.len(),
					range,
					owner: Arc::clone(owner),
				});
			} else {
				self.copy_local(range, out);
			}
		}
	}
}
