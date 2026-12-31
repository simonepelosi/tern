//! The kitty graphics protocol's terminal side.
//!
//! [`Graphics`] owns the images, their placements and the storage quota of one
//! screen buffer, and turns the body of an `APC G … ST` command into a reply,
//! cursor movement and a flag telling the caller what to repaint. It never
//! touches the grid: the embedder passes the cursor position, the cell size
//! and, for Unicode placeholders, the cells of the row it is drawing.
//!
//! A terminal with a main and an alternate screen buffer keeps one `Graphics`
//! per buffer, exactly as kitty does, and calls [`Graphics::clear`] with `true`
//! when the alternate screen is entered and with `false` on a soft reset.

mod command;
mod image;
mod media;
mod placeholder;
mod placement;
mod reply;

use std::sync::Arc;

use stencil_color::{Rgba, Rgba8};
use stencil_encoding::base64;

pub use self::{
	command::ParseError,
	placeholder::{PLACEHOLDER_CHAR, PlaceholderSpan, diacritic_number, placeholders_in_row},
};
use self::{
	command::{Action, Command, DeleteKind, Transmission},
	image::{AnimationState, Frame, Image, ImageStore, frame_pixels, storage_for},
	placement::{Placement, Resolved},
	reply::{Code, Reply, ReplyHeader},
};
use crate::cell::Line;

/// The largest image side in pixels; a larger image is refused.
pub const MAX_IMAGE_DIMENSION: u32 = 10_000;
/// How long a frame is shown when the client gives no gap, kitty's default.
const DEFAULT_GAP: u32 = 40;
/// The largest amount of image data one command may accumulate.
pub const MAX_DATA_SZ: usize = 400_000_000;
/// How many bytes of image data one screen buffer may hold, kitty's default.
pub const DEFAULT_STORAGE_LIMIT: usize = 320 * 1024 * 1024;
/// The `f=24` format: three bytes of RGB per pixel.
const FORMAT_RGB: u32 = 24;
/// The `f=32` format (the default): four bytes of RGBA per pixel.
const FORMAT_RGBA: u32 = 32;
/// The `f=100` format: a PNG image.
const FORMAT_PNG: u32 = 100;
/// The `t=t` medium must be deleted only if its path contains this marker.
const TEMP_FILE_MARKER: &str = "tty-graphics-protocol";

/// The size of one cell in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellSize {
	/// The width of a cell in pixels, at least one.
	pub width:  u32,
	/// The height of a cell in pixels, at least one.
	pub height: u32,
}

impl CellSize {
	/// A cell size; either dimension is clamped to at least one pixel so that
	/// the placement arithmetic cannot divide by zero.
	#[must_use]
	pub const fn new(width: u32, height: u32) -> Self {
		Self {
			width:  if width == 0 { 1 } else { width },
			height: if height == 0 { 1 } else { height },
		}
	}
}

impl Default for CellSize {
	fn default() -> Self {
		Self::new(1, 1)
	}
}

/// The state of the screen a graphics command is applied to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ctx {
	/// The cursor's row, zero based.
	pub cursor_row: u32,
	/// The cursor's column, zero based.
	pub cursor_col: u32,
	/// How many rows the screen has.
	pub rows:       u32,
	/// How many columns the screen has.
	pub cols:       u32,
	/// How large a cell is in pixels.
	pub cell:       CellSize,
}

/// What a graphics command did: the reply to write back, how to move the cursor
/// and what became stale.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
	/// The reply to write to the child, already wrapped in its `ESC _` and
	/// `ESC \`; `None` when the terminal must stay silent.
	pub reply:                Option<Vec<u8>>,
	/// How many columns to the right the caller must move the cursor.
	pub cursor_dx:            i32,
	/// How many rows down the caller must move the cursor.
	pub cursor_dy:            i32,
	/// Whether an image or placement the renderer draws changed. When false the
	/// caller does not have to repaint anything.
	pub changed:              bool,
	/// Whether a virtual placement was created or changed, so the caller must
	/// re-scan the screen for Unicode placeholders.
	pub placeholders_changed: bool,
	/// A malformed command that was dropped, which kitty only logs. These never
	/// produce a reply.
	pub error:                Option<ParseError>,
	/// The command's part in a direct upload, for relaying it to mirrors.
	pub upload:               Option<Upload>,
}

/// A command's part in a direct upload of an image.
///
/// A direct upload is `a=t`, `a=T` or no `a` (not a query) with the image
/// data in the escape codes; a host mirroring the screen relays it decoded
/// instead of the escape codes ([`RelayedImage`]). An upload naming a file,
/// a temporary file or shared memory is one command and relayed the same
/// way, as a mirror cannot read the medium the host read (and deleted).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Upload {
	/// The command started the upload.
	pub first: bool,
	/// Where the upload stands after it.
	pub state: UploadState,
}

/// Where a direct upload stands after one of its commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UploadState {
	/// More chunks are to come.
	Loading,
	/// It is over: the image with this internal id holds its pixels
	/// ([`Graphics::relay`]).
	Stored(u64),
	/// It is over and failed: refused, broken, or its image gone.
	Failed,
}

/// The image of a direct upload a host decoded, relayed to a mirror.
///
/// [`Graphics::store_relayed`] takes it in where the upload's last chunk
/// was, through the same steps the upload went through on the host, so both
/// end in the same state without the mirror receiving or decoding the image
/// data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayedImage {
	/// Which of the host screen's relayed images it is: the reference the
	/// mirror's output carries in place of the upload names it.
	pub serial:  u64,
	/// The control data (keys, no payload) of the command that started the
	/// upload.
	pub command: Vec<u8>,
	/// Width in pixels.
	pub width:   u32,
	/// Height in pixels.
	pub height:  u32,
	/// Whether it was sent as RGB (`f=24`): no transparency, and three bytes
	/// of the storage quota per pixel.
	pub opaque:  bool,
	/// Its RGBA8 pixels, as the host stored them.
	pub pixels:  Arc<Vec<u8>>,
}

/// Where the image data of an upload comes from.
#[derive(Clone, Copy, Debug)]
enum Data<'a> {
	/// The command's payload, still base64 encoded.
	Payload(&'a [u8]),
	/// The whole upload, decoded by a host ([`Graphics::store_relayed`]).
	Relayed(&'a RelayedImage),
}

impl Outcome {
	/// Whether the command asked the caller to move the cursor.
	#[must_use]
	pub const fn cursor_moved(&self) -> bool {
		self.cursor_dx != 0 || self.cursor_dy != 0
	}
}

/// A scroll of the screen contents, so that placements move with the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scroll {
	/// How many rows the contents moved: positive means down (reverse index),
	/// negative means up (index).
	pub amount:  i32,
	/// The lowest row that is still kept: a placement whose last row is at or
	/// above it is dropped. The main screen passes `-(rows of scrollback)`, the
	/// alternate screen `0`.
	pub limit:   i32,
	/// The scrolling region as `(top, bottom)`, both zero based and inclusive,
	/// when the screen has margins set; `None` when it has none.
	pub margins: Option<(u32, u32)>,
}

/// The images of one screen buffer and how much storage they may use.
#[derive(Debug)]
pub struct Graphics {
	images:           ImageStore,
	image_id_counter: u64,
	loading:          LoadData,
	used_storage:     usize,
	storage_limit:    usize,
	generation:       u64,
	clock:            u64,
}

impl Default for Graphics {
	fn default() -> Self {
		Self::new()
	}
}

impl Graphics {
	/// A manager for one screen buffer, with no images in it.
	#[must_use]
	pub fn new() -> Self {
		Self {
			images:           ImageStore::new(),
			image_id_counter: 0,
			loading:          LoadData::default(),
			used_storage:     0,
			storage_limit:    DEFAULT_STORAGE_LIMIT,
			generation:       1,
			clock:            0,
		}
	}

	/// A counter that only changes when an image or a placement changes, so a
	/// renderer can skip work when it is unchanged.
	#[must_use]
	pub const fn generation(&self) -> u64 {
		self.generation
	}

	/// How many images are stored, whether they have placements or not.
	#[must_use]
	pub const fn image_count(&self) -> usize {
		self.images.len()
	}

	/// Whether any image is stored.
	#[must_use]
	pub const fn has_any_images(&self) -> bool {
		!self.images.is_empty()
	}

	/// Whether any virtual placement is stored.
	#[must_use]
	pub fn has_virtual_placements(&self) -> bool {
		if self.images.is_empty() {
			return false;
		}
		self
			.images
			.values()
			.any(|image| image.placements.values().any(|p| p.is_virtual))
	}

	/// How many bytes of image data are stored.
	#[must_use]
	pub const fn used_storage(&self) -> usize {
		self.used_storage
	}

	/// How many bytes of image data may be stored before older images are
	/// evicted.
	#[must_use]
	pub const fn storage_limit(&self) -> usize {
		self.storage_limit
	}

	/// Change the storage quota; the new quota is applied to the next
	/// transmission.
	pub const fn set_storage_limit(&mut self, bytes: usize) {
		self.storage_limit = bytes;
	}

	/// Every stored image, oldest first.
	pub fn images(&self) -> impl Iterator<Item = ImageView<'_>> {
		self.images.values().map(ImageView::new)
	}

	/// The image with the given client id, if any.
	#[must_use]
	pub fn image_by_id(&self, id: u32) -> Option<ImageView<'_>> {
		self
			.images
			.values()
			.find(|img| img.client_id == id)
			.map(ImageView::new)
	}

	/// Handle one graphics command: the body of an `APC G … ST` code, that is
	/// everything after the `G`.
	pub fn handle_command(&mut self, body: &[u8], ctx: &Ctx) -> Outcome {
		let _span = tracing::trace_span!("kitty_graphics", bytes = body.len()).entered();
		let mut outcome = Outcome::default();
		let (cmd, payload) = match command::parse(body) {
			Ok(parsed) => parsed,
			Err(e) => {
				tracing::debug!(
					kind = "kitty_graphics",
					bytes = body.len(),
					"malformed protocol input"
				);
				outcome.error = Some(e);
				return outcome;
			},
		};
		let generation = self.generation;
		let mut reply = Reply::new();
		if cmd.id != 0 && cmd.image_number != 0 {
			tracing::debug!(
				kind = "kitty_graphics",
				bytes = body.len(),
				reason = "both image id and image number",
				"graphics request rejected"
			);
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!("graphics_mod.must_not_specify_both_image_id_and_image_number"),
			);
			outcome.reply = reply.finish(ReplyHeader::from_command(&cmd), false);
			return outcome;
		}
		let action = self.effective_action(&cmd);
		match action {
			Action::Transmit | Action::TransmitAndPut | Action::Query => {
				let data = Data::Payload(payload);
				self.handle_transmit(&cmd, data, ctx, action, &mut reply, &mut outcome);
			},
			Action::Put => self.handle_put_command(&cmd, ctx, &mut reply, &mut outcome),
			Action::Delete => self.handle_delete(&cmd, ctx),
			Action::Frame | Action::Animate | Action::Compose => {
				self.handle_animation(&cmd, payload, action, &mut reply, &mut outcome);
			},
		}
		if !reply.is_ok() {
			tracing::debug!(
				kind = "kitty_graphics",
				bytes = body.len(),
				reason = "invalid image operation",
				"graphics request rejected"
			);
		}
		if cmd.unicode_placement {
			outcome.placeholders_changed = true;
		}
		outcome.changed |= self.generation != generation;
		outcome
	}

	/// Whether a continuation command still needs the current upload buffers.
	pub(crate) const fn upload_pending(&self) -> bool {
		self.loading.loading_for.is_some()
	}

	/// Serializes stored images, frames and placements for a live mirror
	/// checkpoint; `None` when no image is stored.
	pub(crate) fn save_snapshot(&self) -> Option<crate::pb::term::Graphics> {
		use crate::pb::term as pb;
		if self.images.is_empty() {
			return None;
		}
		let encode_frame = |frame: &Frame| pb::GraphicsFrame {
			id:         frame.id,
			pixels_lz4: if frame.data.is_empty() {
				Vec::new()
			} else {
				lz4_flex::compress_prepend_size(&frame.data)
			},
			is_opaque:  frame.is_opaque,
			gap:        frame.gap,
			transient:  frame.transient,
		};
		let images = self
			.images
			.values()
			.map(|img| pb::GraphicsImage {
				internal_id:            img.internal_id,
				client_id:              img.client_id,
				client_number:          img.client_number,
				width:                  img.width,
				height:                 img.height,
				root_frame:             Some(encode_frame(&img.root_frame)),
				frames:                 img.frames.iter().map(encode_frame).collect(),
				root_frame_data_loaded: img.root_frame_data_loaded,
				placements:             img
					.placements
					.values()
					.map(|p| pb::GraphicsPlacement {
						internal_id:        p.internal_id,
						client_id:          p.client_id,
						src_x:              p.src_x,
						src_y:              p.src_y,
						src_width:          p.src_width,
						src_height:         p.src_height,
						num_cols:           p.num_cols,
						num_rows:           p.num_rows,
						effective_num_cols: p.effective_num_cols,
						effective_num_rows: p.effective_num_rows,
						cell_x_offset:      p.cell_x_offset,
						cell_y_offset:      p.cell_y_offset,
						z_index:            p.z_index,
						start_row:          p.start_row,
						start_column:       p.start_column,
						parent_image:       p.parent.map(|(img, _)| img),
						parent_placement:   p.parent.map(|(_, pl)| pl),
						parent_offset_x:    p.parent_offset.0,
						parent_offset_y:    p.parent_offset.1,
						cell_of:            p.cell_of,
						is_virtual:         p.is_virtual,
					})
					.collect(),
				ref_id_counter:         img.ref_id_counter,
				frame_id_counter:       img.frame_id_counter,
				atime:                  img.atime,
				current_frame_index:    img.current_frame_index,
				animation_state:        match img.animation_state {
					AnimationState::Stopped => pb::AnimationState::Stopped,
					AnimationState::Loading => pb::AnimationState::Loading,
					AnimationState::Running => pb::AnimationState::Running,
				} as i32,
				current_loop:           img.current_loop,
				max_loops:              img.max_loops,
				animation_duration:     img.animation_duration,
			})
			.collect();
		Some(pb::Graphics { image_id_counter: self.image_id_counter, clock: self.clock, images })
	}

	/// Restores graphics state saved by [`Self::save_snapshot`].
	pub(crate) fn restore_snapshot(&mut self, saved: crate::pb::term::Graphics) -> bool {
		use crate::pb::term as pb;
		let mut restored = Self::new();
		restored.storage_limit = self.storage_limit;
		restored.image_id_counter = saved.image_id_counter;
		restored.clock = saved.clock;
		for img in saved.images {
			if img.internal_id == 0
				|| img.width > MAX_IMAGE_DIMENSION
				|| img.height > MAX_IMAGE_DIMENSION
			{
				return false;
			}
			let expected_bytes = (img.width as usize)
				.checked_mul(img.height as usize)
				.and_then(|px| px.checked_mul(4));
			let Some(expected_bytes) = expected_bytes else {
				return false;
			};
			let mut storage = restored.storage_limit.saturating_sub(restored.used_storage);
			let mut decode_frame = |f: pb::GraphicsFrame| -> Option<Frame> {
				let data = if f.pixels_lz4.is_empty() {
					Arc::default()
				} else {
					let (size, compressed) = f.pixels_lz4.split_first_chunk::<4>()?;
					if usize::try_from(u32::from_le_bytes(*size)).ok()? != expected_bytes {
						return None;
					}
					storage = storage.checked_sub(storage_for(img.width, img.height, f.is_opaque))?;
					let raw = lz4_flex::decompress(compressed, expected_bytes).ok()?;
					if raw.len() != expected_bytes {
						return None;
					}
					frame_pixels(raw)
				};
				Some(Frame {
					id: f.id,
					data,
					is_opaque: f.is_opaque,
					gap: f.gap,
					transient: f.transient,
				})
			};
			let Some(root_frame) = img.root_frame.and_then(&mut decode_frame) else {
				return false;
			};
			let mut frames = Vec::with_capacity(img.frames.len());
			for f in img.frames {
				let Some(f) = decode_frame(f) else {
					return false;
				};
				frames.push(f);
			}
			let mut placements = std::collections::BTreeMap::new();
			for p in img.placements {
				if p.internal_id == 0 {
					return false;
				}
				let parent = match (p.parent_image, p.parent_placement) {
					(Some(img_id), Some(pl_id)) => Some((img_id, pl_id)),
					(None, None) => None,
					_ => return false,
				};
				placements.insert(p.internal_id, Placement {
					internal_id: p.internal_id,
					client_id: p.client_id,
					src_x: p.src_x,
					src_y: p.src_y,
					src_width: p.src_width,
					src_height: p.src_height,
					num_cols: p.num_cols.min(placement::MAX_CELLS),
					num_rows: p.num_rows.min(placement::MAX_CELLS),
					effective_num_cols: p.effective_num_cols.min(placement::MAX_CELLS),
					effective_num_rows: p.effective_num_rows.min(placement::MAX_CELLS),
					cell_x_offset: p.cell_x_offset,
					cell_y_offset: p.cell_y_offset,
					z_index: p.z_index,
					start_row: p.start_row,
					start_column: p.start_column,
					parent,
					parent_offset: (p.parent_offset_x, p.parent_offset_y),
					cell_of: p.cell_of,
					is_virtual: p.is_virtual,
				});
			}
			let Ok(anim_state) = pb::AnimationState::try_from(img.animation_state) else {
				return false;
			};
			let mut used_storage = if root_frame.data.is_empty() {
				0
			} else {
				storage_for(img.width, img.height, root_frame.is_opaque)
			};
			for f in &frames {
				if !f.data.is_empty() {
					used_storage =
						used_storage.saturating_add(storage_for(img.width, img.height, f.is_opaque));
				}
			}
			let mut image = Image::new(img.internal_id);
			image.client_id = img.client_id;
			image.client_number = img.client_number;
			image.width = img.width;
			image.height = img.height;
			image.root_frame = root_frame;
			image.frames = frames;
			image.root_frame_data_loaded = img.root_frame_data_loaded;
			image.placements = placements;
			image.ref_id_counter = img.ref_id_counter;
			image.frame_id_counter = img.frame_id_counter;
			image.atime = img.atime;
			image.used_storage = used_storage;
			image.current_frame_index = img.current_frame_index;
			image.animation_state = match anim_state {
				pb::AnimationState::Stopped => AnimationState::Stopped,
				pb::AnimationState::Loading => AnimationState::Loading,
				pb::AnimationState::Running => AnimationState::Running,
			};
			image.current_loop = img.current_loop;
			image.max_loops = img.max_loops;
			image.animation_duration = img.animation_duration;
			restored.used_storage = restored.used_storage.saturating_add(used_storage);
			restored.images.insert(img.internal_id, image);
		}
		restored.touch();
		*self = restored;
		true
	}

	/// The image a direct upload stored ([`UploadState::Stored`]) as a
	/// [`RelayedImage`] numbered `serial`, for a host to relay to its mirrors
	/// in place of the upload that started with the control data `command`.
	#[must_use]
	pub fn relay(&self, internal_id: u64, serial: u64, command: Vec<u8>) -> Option<RelayedImage> {
		let image = self.images.get(&internal_id)?;
		Some(RelayedImage {
			serial,
			command,
			width: image.width,
			height: image.height,
			opaque: image.root_frame.is_opaque,
			pixels: Arc::clone(&image.root_frame.data),
		})
	}

	/// Takes in a [`RelayedImage`] where the upload it stands for ended, as
	/// a mirror of the host's screen: the upload starts, completes with the
	/// host's pixels (neither received nor decoded here) and, for `a=T`, is
	/// placed, exactly as on the host, which ran the same steps.
	pub fn store_relayed(&mut self, image: &RelayedImage, ctx: &Ctx) -> Outcome {
		let mut outcome = Outcome::default();
		let size = (image.width as usize)
			.checked_mul(image.height as usize)
			.and_then(|pixels| pixels.checked_mul(4));
		let Ok((cmd, _)) = command::parse(&image.command) else {
			return outcome;
		};
		if size != Some(image.pixels.len()) {
			tracing::warn!(serial = image.serial, "relayed image of the wrong size dropped");
			return outcome;
		}
		let generation = self.generation;
		let mut reply = Reply::new();
		let action = self.effective_action(&cmd);
		self.handle_transmit(&cmd, Data::Relayed(image), ctx, action, &mut reply, &mut outcome);
		if cmd.unicode_placement {
			outcome.placeholders_changed = true;
		}
		outcome.changed |= self.generation != generation;
		outcome.upload = None;
		outcome
	}

	// Command handling {{{

	/// Whether `cmd` is a trailing direct continuation chunk for an upload
	/// whose image was already removed.
	fn is_orphaned_continuation(&self, cmd: &Command) -> bool {
		self.loading.aborted
			&& cmd.action.is_none()
			&& cmd.transmission.unwrap_or(Transmission::Direct) == Transmission::Direct
			&& cmd.id == 0
			&& cmd.image_number == 0
			&& cmd.data_width == 0
			&& cmd.data_height == 0
			&& cmd.format == 0
	}

	/// Whether the last upload started was an animation frame's (`a=f`); it may
	/// already have ended.
	fn is_loading_frame(&self) -> bool {
		self.loading.start_command.action == Some(Action::Frame)
	}

	/// The action of a command, filling in the default for a chunk that carries
	/// no `a` key: a chunk of an animation frame upload continues that upload,
	/// everything else is a transmission.
	fn effective_action(&self, cmd: &Command) -> Action {
		if let Some(action) = cmd.action {
			return action;
		}
		if (self.loading.loading_for.is_some() || self.is_orphaned_continuation(cmd))
			&& self.is_loading_frame()
		{
			return Action::Frame;
		}
		Action::Transmit
	}

	/// `a=t`, `a=T` and `a=q`: upload image data, optionally displaying it.
	fn handle_transmit(
		&mut self,
		cmd: &Command,
		data: Data<'_>,
		ctx: &Ctx,
		action: Action,
		reply: &mut Reply,
		outcome: &mut Outcome,
	) {
		let is_query = action == Action::Query;
		let mut iid = cmd.id;
		if is_query {
			iid = 0;
			if cmd.id == 0 {
				outcome.error = Some(ParseError::QueryWithoutImageId);
				return;
			}
		}
		// What `handle_add` takes the command for: the start of an upload,
		// or a chunk continuing the one in progress.
		let direct = cmd.transmission.unwrap_or(Transmission::Direct) == Transmission::Direct;
		let first = !(direct
			&& !self.is_loading_frame()
			&& (self.loading.loading_for.is_some() || self.is_orphaned_continuation(cmd)));
		let added = self.handle_add(cmd, data, iid, is_query, reply);
		// An upload from a file, a temporary file or shared memory is relayed
		// as a direct one is: the host has read (and for the last two,
		// deleted) the medium, which a mirror could not read again.
		if !is_query {
			let state = match added {
				Some(image) => UploadState::Stored(image),
				None if direct && self.loading.loading_for.is_some() => UploadState::Loading,
				None => UploadState::Failed,
			};
			outcome.upload = Some(Upload { first, state });
		}
		if self.loading.loading_for.is_none() {
			self.loading.release_buffers();
		}
		let mut header_command = self.loading.start_command.clone();
		if cmd.quiet != 0 {
			header_command.quiet = cmd.quiet;
		}
		let data_loaded = added.is_some();
		outcome.reply = if is_query {
			reply.finish(ReplyHeader::for_query(cmd.id, cmd.quiet), data_loaded)
		} else {
			reply.finish(ReplyHeader::from_command(&header_command), data_loaded)
		};
		// The reply was already built, so a placement that fails here is not
		// reported to the client: that is what kitty does for `a=T`.
		if header_command.action == Some(Action::TransmitAndPut)
			&& let Some(image) = added
			&& self
				.images
				.get(&image)
				.is_some_and(|img| img.root_frame_data_loaded)
		{
			self.handle_put(&header_command, ctx, Some(image), reply, outcome);
		}
		if is_query {
			self.remove_images(0, |img| {
				!img.root_frame_data_loaded || (img.client_id == 0 && img.placements.is_empty())
			});
		}
		if self.used_storage > self.storage_limit {
			self.apply_storage_quota(added);
		}
	}

	/// Upload image data into an image, creating it or reusing the one with the
	/// given client id. Returns the internal id of the image once its data is
	/// complete: at once for a relayed upload, which starts with its command
	/// and ends with the host's pixels.
	fn handle_add(
		&mut self,
		cmd: &Command,
		data: Data<'_>,
		iid: u32,
		is_query: bool,
		reply: &mut Reply,
	) -> Option<u64> {
		if !self.is_loading_frame() && self.is_orphaned_continuation(cmd) {
			self.loading.aborted = cmd.more;
			reply.fail(
				Code::EIlseq,
				stencil_i18n::tr!("graphics_mod.more_payload_loading_refers_to_non_existent_image"),
			);
			return None;
		}
		let starts_upload = !(cmd.transmission.unwrap_or(Transmission::Direct)
			== Transmission::Direct
			&& self.loading.loading_for.is_some()
			&& !self.is_loading_frame());
		// A continuation chunk keeps the keys of the command that started the
		// upload; only `m` and the payload are its own.
		let continuation;
		let command: &Command = if starts_upload {
			cmd
		} else {
			let mut start = self.loading.start_command.clone();
			start.more = cmd.more;
			start.quiet = cmd.quiet;
			continuation = start;
			&continuation
		};
		let transmission = command.transmission.unwrap_or(Transmission::Direct);
		// An absent `f` key means RGBA.
		let format = if command.format == 0 {
			FORMAT_RGBA
		} else {
			command.format
		};
		let image_id = if starts_upload {
			self.loading.loading_for = None;
			self.loading.aborted = false;
			if command.data_width > MAX_IMAGE_DIMENSION || command.data_height > MAX_IMAGE_DIMENSION {
				tracing::warn!(
					width = command.data_width,
					height = command.data_height,
					max = MAX_IMAGE_DIMENSION,
					"image refused: too large"
				);
				reply.fail(
					Code::EInval,
					stencil_i18n::tr!(
						"graphics_mod.image_too_large_width_or_height_greater_than",
						MAX_IMAGE_DIMENSION = MAX_IMAGE_DIMENSION
					),
				);
				return None;
			}
			self.remove_images(0, |img| {
				!img.root_frame_data_loaded || (img.client_id == 0 && img.placements.is_empty())
			});
			let (image_id, existing) = self.find_or_create_image(iid);
			// The client id is picked before the image is borrowed, because
			// finding a free id looks at every image.
			let effective_iid = if !existing && iid == 0 && command.image_number != 0 {
				self.free_client_id()
			} else {
				iid
			};
			let atime = self.next_clock();
			let freed = {
				let image = self.images.get_mut(&image_id).expect("just created");
				let freed = if existing {
					image.reset_for_new_data()
				} else {
					image.client_id = effective_iid;
					image.client_number = command.image_number;
					0
				};
				image.atime = atime;
				image.used_storage = 0;
				freed
			};
			if existing {
				self.used_storage = self.used_storage.saturating_sub(freed);
				self.touch();
			}
			if !self.init_load_data(command, image_id, format, transmission, 0, reply) {
				return None;
			}
			self.loading.start_command.id = effective_iid;
			image_id
		} else {
			let loading_for = self
				.loading
				.loading_for
				.expect("a continuation has a loading image");
			if !self.images.contains_key(&loading_for.image) {
				self.loading.loading_for = None;
				reply.fail(
					Code::EIlseq,
					stencil_i18n::tr!("graphics_mod.more_payload_loading_refers_to_non_existent_image"),
				);
				return None;
			}
			loading_for.image
		};
		let payload = match data {
			Data::Payload(payload) => payload,
			Data::Relayed(relayed) => {
				// The host's last chunk completed the upload here, decoding a
				// PNG to these pixels.
				self.loading.completed = true;
				self.loading.loading_for = None;
				if format == FORMAT_PNG {
					self.loading.width = relayed.width;
					self.loading.height = relayed.height;
					self.loading.data_size = relayed.pixels.len();
				}
				let size = (relayed.width, relayed.height);
				let pixels = Arc::clone(&relayed.pixels);
				let transient = command.usage_hints & 1 != 0;
				self.store_root_frame(image_id, size, relayed.opaque, pixels, transient, is_query);
				return Some(image_id);
			},
		};
		if !self.append_payload(command, payload, transmission, format, reply) {
			return None;
		}
		if !self.loading.completed {
			// More chunks are on their way; nothing is decoded until the last
			// one has arrived.
			return None;
		}
		if !self.process_image(command, format, reply) {
			return None;
		}
		let width = self.loading.width;
		let height = self.loading.height;
		let is_opaque = self.loading.is_opaque;
		let required = storage_for(width, height, is_opaque);
		if self.loading.data_size != required {
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!(
					"graphics_mod.image_dimensions_x_do_not_match_data_size_expected_size",
					width = width,
					height = height,
					loading_data_size = self.loading.data_size,
					required = required
				),
			);
			return None;
		}
		let pixels = if format == FORMAT_RGB {
			expand_rgb_to_rgba(&self.loading.buf)
		} else {
			std::mem::take(&mut self.loading.buf)
		};
		let transient = command.usage_hints & 1 != 0;
		let pixels = frame_pixels(pixels);
		self.store_root_frame(image_id, (width, height), is_opaque, pixels, transient, is_query);
		Some(image_id)
	}

	/// Stores a finished upload's RGBA8 `pixels` of `width`×`height` as image
	/// `image_id`'s root frame, counted against the storage quota (as RGB
	/// when `is_opaque`) unless a query loaded them.
	fn store_root_frame(
		&mut self,
		image_id: u64,
		(width, height): (u32, u32),
		is_opaque: bool,
		pixels: Arc<Vec<u8>>,
		transient: bool,
		is_query: bool,
	) {
		let required = storage_for(width, height, is_opaque);
		let image = self.images.get_mut(&image_id).expect("the image exists");
		let frame_id = image.next_frame_id();
		let old_gap = image.root_frame.gap;
		image.width = width;
		image.height = height;
		image.root_frame = Frame { id: frame_id, data: pixels, is_opaque, gap: 0, transient };
		image.animation_duration = image.animation_duration.saturating_sub(old_gap);
		if !is_query {
			image.used_storage = required;
			self.used_storage += required;
		}
		image.root_frame_data_loaded = true;
	}

	/// Prepare the upload bookkeeping from the command that starts it.
	fn init_load_data(
		&mut self,
		cmd: &Command,
		image_id: u64,
		format: u32,
		transmission: Transmission,
		frame_id: u32,
		reply: &mut Reply,
	) -> bool {
		self.loading.clear();
		self.loading.start_command = cmd.clone();
		self.loading.width = cmd.data_width;
		self.loading.height = cmd.data_height;
		match format {
			FORMAT_PNG => {
				if cmd.data_size as usize > MAX_DATA_SZ {
					reply.fail(Code::EInval, stencil_i18n::tr!("graphics_mod.png_data_size_too_large"));
					return false;
				}
				self.loading.is_4byte_aligned = true;
				self.loading.is_opaque = false;
				self.loading.data_size = if cmd.data_size != 0 {
					cmd.data_size as usize
				} else {
					1024 * 100
				};
			},
			FORMAT_RGB | FORMAT_RGBA => {
				let size = cmd.data_width as usize * cmd.data_height as usize * (format / 8) as usize;
				if size == 0 {
					reply.fail(
						Code::EInval,
						stencil_i18n::tr!("graphics_mod.zero_width_height_not_allowed"),
					);
					return false;
				}
				self.loading.data_size = size;
				self.loading.is_4byte_aligned =
					format == FORMAT_RGBA || cmd.data_width.is_multiple_of(4);
				self.loading.is_opaque = format == FORMAT_RGB;
			},
			other => {
				reply.fail(
					Code::EInval,
					stencil_i18n::tr!("graphics_mod.unknown_image_format", other = other),
				);
				return false;
			},
		}
		self.loading.loading_for = Some(LoadingFor { image: image_id, frame_id });
		if transmission == Transmission::Direct {
			self.loading.buf_capacity =
				self.loading.data_size + if cmd.compressed { 1024 } else { 10 };
		}
		true
	}

	/// Collect this chunk of the payload (still base64 encoded), decoding the
	/// medium it comes from.
	fn append_payload(
		&mut self,
		cmd: &Command,
		payload: &[u8],
		transmission: Transmission,
		format: u32,
		reply: &mut Reply,
	) -> bool {
		match transmission {
			Transmission::Direct => {
				if self.loading.buf.capacity() == 0 && !cmd.compressed && format != FORMAT_PNG {
					// The first chunk: the pixels' size is known, so the buffer
					// is allocated once and a complete upload fills it exactly,
					// to be stored as it is.
					self.loading.buf.reserve_exact(self.loading.data_size);
				}
				// Decoded straight into the buffer; the limits apply to the
				// decoded length as if it had been appended afterwards.
				let start = self.loading.buf.len();
				base64::decode_prefix_into(payload, &mut self.loading.buf);
				let decoded = self.loading.buf.len() - start;
				if self.loading.buf_capacity.saturating_sub(start) < decoded {
					if start + decoded > MAX_DATA_SZ || format != FORMAT_PNG {
						self.loading.buf.truncate(start);
						reply.fail(Code::EBig, stencil_i18n::tr!("graphics_mod.too_much_data"));
						self.abort_loading();
						return false;
					}
					self.loading.buf_capacity = (2 * self.loading.buf_capacity)
						.min(MAX_DATA_SZ)
						.max(start + decoded);
				}
				if !cmd.more {
					self.loading.completed = true;
					self.loading.loading_for = None;
				}
				true
			},
			Transmission::File | Transmission::TempFile | Transmission::Shm => {
				let (name, _) = base64::decode_prefix(payload);
				if name.len() > 2048 {
					reply.fail(Code::EInval, stencil_i18n::tr!("graphics_mod.filename_too_long"));
					self.abort_loading();
					return false;
				}
				match media::read_medium(
					transmission,
					&medium_name(&name),
					cmd.data_offset,
					cmd.data_size,
					MAX_DATA_SZ,
				) {
					Ok(data) => {
						self.loading.buf = data;
						// Read whole: nothing is loading any more, as after a
						// direct upload's last chunk.
						self.loading.completed = true;
						self.loading.loading_for = None;
						true
					},
					Err((code, message)) => {
						reply.fail(code, message);
						self.abort_loading();
						false
					},
				}
			},
		}
	}

	/// Decompress and decode the collected payload.
	fn process_image(&mut self, cmd: &Command, format: u32, reply: &mut Reply) -> bool {
		if cmd.compressed || format == FORMAT_PNG {
			if cmd.compressed {
				match media::inflate_zlib(&self.loading.buf, self.loading.data_size) {
					Ok(data) => self.loading.buf = data,
					Err((code, message)) => {
						reply.fail(code, message);
						self.loading.completed = false;
						return false;
					},
				}
			}
			if format == FORMAT_PNG {
				match media::decode_png(&self.loading.buf) {
					Ok(bitmap) => {
						// The protocol's byte buffer, now in 32-bit RGBA.
						self.loading.buf = bytemuck::cast_vec(bitmap.pixels);
						self.loading.data_size = self.loading.buf.len();
						self.loading.width = bitmap.width;
						self.loading.height = bitmap.height;
					},
					Err((code, message)) => {
						reply.fail(code, message);
						self.loading.completed = false;
						return false;
					},
				}
			}
		}
		if self.loading.buf.len() < self.loading.data_size {
			reply.fail(
				Code::ENoData,
				stencil_i18n::tr!(
					"graphics_mod.insufficient_image_data",
					loading_buf_len = self.loading.buf.len(),
					loading_data_size = self.loading.data_size
				),
			);
			self.loading.completed = false;
			return false;
		}
		// A file or shared memory object may run past the image: macOS rounds
		// an object up to whole pages.
		self.loading.buf.truncate(self.loading.data_size);
		true
	}

	/// Abort the upload in progress, as a failed or rejected chunk does.
	fn abort_loading(&mut self) {
		self.loading.completed = false;
		self.loading.release_buffers();
	}

	/// `a=p`: display an image that was transmitted earlier.
	fn handle_put_command(
		&mut self,
		cmd: &Command,
		ctx: &Ctx,
		reply: &mut Reply,
		outcome: &mut Outcome,
	) {
		if cmd.id == 0 && cmd.image_number == 0 {
			outcome.error = Some(ParseError::PutWithoutImage);
			return;
		}
		let image_id = self.handle_put(cmd, ctx, None, reply, outcome);
		let mut header = ReplyHeader::from_command(cmd);
		header.id = image_id;
		outcome.reply = reply.finish(header, true);
	}

	/// Create or move a placement of `image`, returning the client id of the
	/// image for the reply (or the id the command asked for when it failed).
	fn handle_put(
		&mut self,
		cmd: &Command,
		ctx: &Ctx,
		image: Option<u64>,
		reply: &mut Reply,
		outcome: &mut Outcome,
	) -> u32 {
		if cmd.unicode_placement && cmd.parent_id != 0 {
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!(
					"graphics_mod.put_command_creating_a_virtual_placement_cannot_refer_to_a_p"
				),
			);
			return cmd.id;
		}
		let Some(image_id) = image.or_else(|| self.lookup_image(cmd)) else {
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.put_command_refers_to_non_existent_image_with_id_and_number",
					id = cmd.id,
					image_number = cmd.image_number
				),
			);
			return cmd.id;
		};
		let image = self.images.get(&image_id).expect("the image exists");
		if !image.root_frame_data_loaded {
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.put_command_refers_to_image_with_id_that_could_not_load_its_",
					id = cmd.id
				),
			);
			return image.client_id;
		}
		let image_client_id = image.client_id;
		// Resolve the parent placement, if one was asked for.
		let parent = if cmd.parent_id == 0 {
			None
		} else {
			let Some(parent_image) = self.image_by_client_id(cmd.parent_id) else {
				reply.fail(
					Code::ENoParent,
					stencil_i18n::tr!(
						"graphics_mod.put_command_refers_to_a_parent_image_with_id_that_does_not_e",
						parent_id = cmd.parent_id
					),
				);
				return cmd.id;
			};
			if self.images[&parent_image].placements.is_empty() {
				reply.fail(
					Code::ENoParent,
					stencil_i18n::tr!(
						"graphics_mod.put_command_refers_to_a_parent_image_with_id_that_has_no_pla",
						parent_id = cmd.parent_id
					),
				);
				return cmd.id;
			}
			let parent_ref = if cmd.parent_placement_id != 0 {
				let Some(found) = self.images[&parent_image]
					.placements
					.values()
					.find(|p| p.client_id == cmd.parent_placement_id)
				else {
					reply.fail(
						Code::ENoParent,
						stencil_i18n::tr!(
							"graphics_mod.put_command_refers_to_a_parent_image_placement_with_id_and_p",
							parent_id = cmd.parent_id,
							parent_placement_id = cmd.parent_placement_id
						),
					);
					return cmd.id;
				};
				found.internal_id
			} else {
				self.images[&parent_image]
					.placements
					.values()
					.next()
					.expect("not empty")
					.internal_id
			};
			Some((parent_image, parent_ref))
		};
		// An existing placement with the same id is updated in place, so that
		// relative placements referring to it keep working.
		let mut placement_id = None;
		if cmd.placement_id != 0 && image_client_id != 0 {
			let existing = self.images[&image_id]
				.placements
				.values()
				.find(|p| p.client_id == cmd.placement_id)
				.map(|p| p.internal_id);
			if let Some(existing_id) = existing {
				// The new parent is applied, checked and put back, so that a
				// rejected parent leaves the placement as it was.
				if let Some((parent_image, parent_ref)) = parent {
					if parent_image == image_id && parent_ref == existing_id {
						reply.fail(
							Code::EInval,
							stencil_i18n::tr!(
								"graphics_mod.put_command_refers_to_itself_as_its_own_parent"
							),
						);
						return cmd.id;
					}
					let old_parent = {
						let placement = self
							.images
							.get_mut(&image_id)
							.expect("the image exists")
							.placements
							.get_mut(&existing_id)
							.expect("the placement exists");
						let old_parent = placement.parent;
						placement.parent = Some((parent_image, parent_ref));
						old_parent
					};
					let placement = self.images[&image_id].placements[&existing_id].clone();
					let ancestry = placement::good_ancestry(&self.images, image_id, &placement);
					self
						.images
						.get_mut(&image_id)
						.expect("the image exists")
						.placements
						.get_mut(&existing_id)
						.expect("the placement exists")
						.parent = old_parent;
					if let Err((code, message)) = ancestry {
						reply.fail(code, message);
						return cmd.id;
					}
				}
				placement_id = Some(existing_id);
			}
		}
		let placement_id = if let Some(id) = placement_id {
			id
		} else {
			let image = self.images.get_mut(&image_id).expect("the image exists");
			let id = image.next_ref_id();
			image.placements.insert(id, Placement::new(id));
			id
		};
		let (image_width, image_height) = {
			let image = self.images.get(&image_id).expect("the image exists");
			(image.width, image.height)
		};
		let placement = self
			.images
			.get_mut(&image_id)
			.expect("the image exists")
			.placements
			.get_mut(&placement_id)
			.expect("the placement exists");
		placement.src_x = cmd.x as f32;
		placement.src_y = cmd.y as f32;
		let full_width = image_width as f32;
		let full_height = image_height as f32;
		placement.src_width = if cmd.width != 0 {
			cmd.width as f32
		} else {
			full_width
		};
		placement.src_height = if cmd.height != 0 {
			cmd.height as f32
		} else {
			full_height
		};
		placement.src_width = placement.src_width.min(
			full_width
				- if full_width > placement.src_x {
					placement.src_x
				} else {
					full_width
				},
		);
		placement.src_height = placement.src_height.min(
			full_height
				- if full_height > placement.src_y {
					placement.src_y
				} else {
					full_height
				},
		);
		placement.z_index = cmd.z;
		placement.start_row = ctx.cursor_row as i32;
		placement.start_column = ctx.cursor_col as i32;
		placement.cell_x_offset = cmd.cell_x.min(ctx.cell.width.saturating_sub(1));
		placement.cell_y_offset = cmd.cell_y.min(ctx.cell.height.saturating_sub(1));
		placement.num_cols = cmd.num_cells;
		placement.num_rows = cmd.num_lines;
		if image_client_id != 0 {
			placement.client_id = cmd.placement_id;
		}
		placement::update_dest_rect(placement, ctx.cell);
		placement.parent = parent;
		placement.parent_offset = (cmd.h_offset, cmd.v_offset);
		placement.is_virtual = false;
		if cmd.unicode_placement {
			placement.is_virtual = true;
			placement.start_row = 0;
			placement.start_column = 0;
		}
		let has_parent = placement.parent.is_some();
		let effective_cols = placement.effective_num_cols;
		let effective_rows = placement.effective_num_rows;
		let placement = self
			.images
			.get(&image_id)
			.expect("the image exists")
			.placements
			.get(&placement_id)
			.expect("the placement exists");
		if has_parent {
			if let Err((code, message)) = placement::good_ancestry(&self.images, image_id, placement) {
				reply.fail(code, message);
				self
					.images
					.get_mut(&image_id)
					.expect("the image exists")
					.placements
					.remove(&placement_id);
				return cmd.id;
			}
		} else if cmd.cursor_movement != 1 && !cmd.unicode_placement {
			// The cursor goes right of the image and to its last row; the
			// caller clamps it to the screen.
			outcome.cursor_dx += effective_cols as i32;
			if effective_rows != 0 {
				outcome.cursor_dy += effective_rows as i32 - 1;
			}
		}
		self
			.images
			.get_mut(&image_id)
			.expect("the image exists")
			.atime = self.next_clock();
		self.touch();
		image_client_id
	}

	/// The image a command refers to by id or by number.
	fn lookup_image(&self, cmd: &Command) -> Option<u64> {
		if cmd.id != 0 {
			self.image_by_client_id(cmd.id)
		} else if cmd.image_number != 0 {
			self.image_by_client_number(cmd.image_number)
		} else {
			None
		}
	}

	/// `a=d`: delete placements and, for the uppercase specifiers, image data.
	fn handle_delete(&mut self, cmd: &Command, ctx: &Ctx) {
		if self.loading.loading_for.is_some() {
			// A delete aborts an upload that is still in progress.
			self.loading.release_buffers();
		}
		self.loading.aborted = false;
		let spec = cmd.delete_action.unwrap_or_default();
		let free = spec.free;
		if cmd.placement_id == 0 {
			// Images without any placement left are dropped outright, which the
			// filter pass below cannot see.
			match spec.kind {
				DeleteKind::Image => {
					if let Some(image) = self.image_by_client_id(cmd.id)
						&& self.images[&image].placements.is_empty()
					{
						self.remove_image(image);
						return;
					}
				},
				DeleteKind::Number => {
					if let Some(image) = self.image_by_client_number(cmd.image_number)
						&& self.images[&image].placements.is_empty()
					{
						self.remove_image(image);
						return;
					}
				},
				DeleteKind::IdRange => {
					let ids: Vec<u64> = self
						.images
						.iter()
						.filter(|(_, img)| image_in_id_range(img, cmd) && img.placements.is_empty())
						.map(|(id, _)| *id)
						.collect();
					for id in ids {
						self.remove_image(id);
					}
				},
				_ => {},
			}
		}
		match spec.kind {
			DeleteKind::All => {
				self.filter_placements(free, false, |_, placement| {
					!placement.is_virtual
						&& !placement.is_cell_image()
						&& placement.start_row + placement.effective_num_rows as i32 > 0
				});
			},
			DeleteKind::Image => {
				self.filter_placements(free, true, |image, placement| {
					image.client_id != 0
						&& image.client_id == cmd.id
						&& (cmd.placement_id == 0 || placement.client_id == cmd.placement_id)
				});
			},
			DeleteKind::IdRange => {
				self.filter_placements(free, true, |image, _| image_in_id_range(image, cmd));
			},
			DeleteKind::Cursor => {
				let x = ctx.cursor_col + 1;
				let y = ctx.cursor_row + 1;
				self.filter_placements(free, true, |_, placement| {
					!placement.is_virtual
						&& !placement.is_cell_image()
						&& column_matches(placement, x)
						&& row_matches(placement, y)
				});
			},
			DeleteKind::Cell => {
				self.filter_placements(free, true, |_, placement| {
					!placement.is_virtual
						&& !placement.is_cell_image()
						&& column_matches(placement, cmd.x)
						&& row_matches(placement, cmd.y)
				});
			},
			DeleteKind::CellWithZ => {
				self.filter_placements(free, true, |_, placement| {
					!placement.is_virtual
						&& !placement.is_cell_image()
						&& placement.z_index == cmd.z
						&& column_matches(placement, cmd.x)
						&& row_matches(placement, cmd.y)
				});
			},
			DeleteKind::Column => {
				self.filter_placements(free, true, |_, placement| {
					!placement.is_virtual
						&& !placement.is_cell_image()
						&& column_matches(placement, cmd.x)
				});
			},
			DeleteKind::Row => {
				self.filter_placements(free, true, |_, placement| {
					!placement.is_virtual && !placement.is_cell_image() && row_matches(placement, cmd.y)
				});
			},
			DeleteKind::Z => {
				self.filter_placements(free, true, |_, placement| {
					!placement.is_virtual && !placement.is_cell_image() && placement.z_index == cmd.z
				});
			},
			DeleteKind::Number => {
				if let Some(image_id) = self.image_by_client_number(cmd.image_number) {
					let image = self.images.get_mut(&image_id).expect("the image exists");
					let removed = image
						.placements
						.extract_if(.., |_, p| cmd.placement_id == 0 || cmd.placement_id == p.client_id)
						.count();
					if removed > 0 {
						self.touch();
					}
					let image = self.images.get(&image_id).expect("the image exists");
					if image.placements.is_empty() && (free || image.client_id == 0) {
						self.remove_image(image_id);
					}
				}
			},
			DeleteKind::Frames => self.handle_delete_frames(cmd),
		}
	}

	/// The entry point for the animation actions: frame data (`a=f`), animation
	/// control (`a=a`) and frame composition (`a=c`).
	fn handle_animation(
		&mut self,
		cmd: &Command,
		payload: &[u8],
		action: Action,
		reply: &mut Reply,
		outcome: &mut Outcome,
	) {
		match action {
			Action::Frame => self.handle_frame_load(cmd, payload, reply, outcome),
			Action::Animate => self.handle_animation_control(cmd, outcome),
			Action::Compose => self.handle_compose(cmd, reply, outcome),
			_ => {},
		}
	}

	/// `a=f`: upload data for one animation frame, either appending a new frame
	/// or editing an existing one.
	fn handle_frame_load(
		&mut self,
		cmd: &Command,
		payload: &[u8],
		reply: &mut Reply,
		outcome: &mut Outcome,
	) {
		// A continuation chunk carries only `m`, `q` and its payload; the keys
		// that describe the frame come from the command that started the
		// upload, exactly as for a chunked image transmission.
		let transmission = cmd.transmission.unwrap_or(Transmission::Direct);
		let orphaned = self.is_loading_frame() && self.is_orphaned_continuation(cmd);
		let continuation = transmission == Transmission::Direct
			&& self.is_loading_frame()
			&& (self.loading.loading_for.is_some() || orphaned);
		let command: Command;
		let cmd = if continuation {
			let mut start = self.loading.start_command.clone();
			start.more = cmd.more;
			// Even an error for a removed image inherits the upload's suppression
			// level.
			if cmd.quiet != 0 {
				start.quiet = cmd.quiet;
			}
			command = start;
			&command
		} else {
			self.loading.release_buffers();
			cmd
		};
		if orphaned {
			self.loading.aborted = cmd.more;
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.animation_command_refers_to_non_existent_image_with_id_and_n",
					id = cmd.id,
					image_number = cmd.image_number
				),
			);
			outcome.reply = reply.finish(ReplyHeader::from_command(cmd), false);
			return;
		}
		self.loading.aborted = false;
		if cmd.id == 0 && cmd.image_number == 0 && self.loading.loading_for.is_none() {
			// Kitty logs "Add frame data command without image id or number"
			// and answers nothing.
			return;
		}
		let Some((image_id, extra_frames)) = self
			.loading
			.loading_for
			.map_or_else(|| self.lookup_image(cmd), |loading_for| Some(loading_for.image))
			.and_then(|id| self.images.get(&id).map(|image| (id, image.frame_count())))
		else {
			if self.loading.loading_for.is_some() {
				self.loading.release_buffers();
			}
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.animation_command_refers_to_non_existent_image_with_id_and_n",
					id = cmd.id,
					image_number = cmd.image_number
				),
			);
			outcome.reply = reply.finish(ReplyHeader::from_command(cmd), false);
			return;
		};
		// The frame number is 1-based; the two frames past the last one are the
		// ones a new frame may take.
		let mut frame_number = cmd.num_lines;
		if frame_number == 0 || frame_number > extra_frames + 2 {
			frame_number = extra_frames + 2;
		}
		let is_new_frame = frame_number == extra_frames + 2;
		let header = ReplyHeader {
			num_lines: frame_number,
			action: Some(Action::Frame),
			..ReplyHeader::from_command(cmd)
		};
		let format = if cmd.format == 0 {
			FORMAT_RGBA
		} else {
			cmd.format
		};
		let starts_upload =
			!(transmission == Transmission::Direct && self.loading.loading_for.is_some());
		if starts_upload {
			if cmd.data_width > MAX_IMAGE_DIMENSION || cmd.data_height > MAX_IMAGE_DIMENSION {
				tracing::warn!(
					width = cmd.data_width,
					height = cmd.data_height,
					max = MAX_IMAGE_DIMENSION,
					"image refused: too large"
				);
				reply.fail(
					Code::EInval,
					stencil_i18n::tr!(
						"graphics_mod.image_too_large_width_or_height_greater_than",
						MAX_IMAGE_DIMENSION = MAX_IMAGE_DIMENSION
					),
				);
				outcome.reply = reply.finish(header, false);
				return;
			}
			if !self.init_load_data(cmd, image_id, format, transmission, frame_number - 1, reply) {
				outcome.reply = reply.finish(header, false);
				return;
			}
			self.loading.start_command.num_lines = frame_number;
		}
		let loaded = self.append_payload(cmd, payload, transmission, format, reply)
			&& self.loading.completed
			&& self.process_image(cmd, format, reply);
		if !loaded {
			if self.loading.loading_for.is_none() {
				self.loading.release_buffers();
			}
			outcome.reply = reply.finish(header, false);
			return;
		}
		let width = self.loading.width;
		let height = self.loading.height;
		let is_opaque = self.loading.is_opaque;
		let (image_width, image_height) = {
			let image = &self.images[&image_id];
			(image.width, image.height)
		};
		if width > image_width {
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!(
					"graphics_mod.frame_width_larger_than_image_width",
					width = width,
					image_width = image_width
				),
			);
			outcome.reply = reply.finish(header, false);
			return;
		}
		if height > image_height {
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!(
					"graphics_mod.frame_height_larger_than_image_height",
					height = height,
					image_height = image_height
				),
			);
			outcome.reply = reply.finish(header, false);
			return;
		}
		// The transmitted rectangle, always as RGBA8 so that it can be
		// composed onto the canvas.
		let raw_owner = std::mem::take(&mut self.loading.buf);
		if self.loading.loading_for.is_none() {
			self.loading.release_buffers();
		}
		let raw = if format == FORMAT_RGB {
			expand_rgb_to_rgba(&raw_owner)
		} else {
			raw_owner
		};
		let alpha_blend = cmd.cell_x != 1 && !is_opaque;
		let gap = gap_for(cmd.z);
		let transient = cmd.usage_hints & 1 != 0;
		let image_size = storage_for(image_width, image_height, is_opaque);
		if is_new_frame && self.used_storage + image_size > self.storage_limit * 5 {
			// Trim everything but the image the frame belongs to.
			self.remove_images(image_id, |img| {
				!img.root_frame_data_loaded || img.placements.is_empty()
			});
			if self.used_storage + image_size > self.storage_limit * 5 {
				reply.fail(
					Code::ENoSpc,
					stencil_i18n::tr!("graphics_mod.cache_size_exceeded_cannot_add_new_frames"),
				);
				outcome.reply = reply.finish(header, false);
				return;
			}
		}
		let transmitted = TransmittedFrame {
			pixels: raw.as_slice(),
			width,
			height,
			is_opaque,
			alpha_blend,
			gap,
			transient,
		};
		if is_new_frame {
			self.add_new_frame(image_id, cmd, &transmitted, reply, &header, outcome);
		} else {
			self.edit_frame(image_id, frame_number, cmd, &transmitted);
		}
		if reply.is_ok() {
			outcome.reply = reply.finish(header, true);
		} else {
			outcome.reply = reply.finish(header, false);
		}
	}

	/// Append a frame (`a=f` without an existing frame number), composing the
	/// transmitted rectangle onto the background color or onto a previous
	/// frame's pixels.
	fn add_new_frame(
		&mut self,
		image_id: u64,
		cmd: &Command,
		data: &TransmittedFrame<'_>,
		reply: &mut Reply,
		header: &ReplyHeader,
		outcome: &mut Outcome,
	) {
		let TransmittedFrame { pixels: raw, width, height, is_opaque, alpha_blend, gap, transient } =
			*data;
		let (image_width, image_height) = {
			let image = self.images.get(&image_id).expect("the image exists");
			(image.width, image.height)
		};
		let canvas = if cmd.num_cells != 0 {
			let image = self.images.get(&image_id).expect("the image exists");
			let Some(base) = image.frame_for_number(cmd.num_cells) else {
				reply.fail(
					Code::EInval,
					stencil_i18n::tr!(
						"graphics_mod.no_frame_with_number_found",
						num_cells = cmd.num_cells
					),
				);
				outcome.reply = reply.finish(*header, false);
				return;
			};
			(base.data.to_vec(), base.is_opaque, base.transient)
		} else {
			let mut canvas = vec![0u8; image_width as usize * image_height as usize * 4];
			if cmd.cell_y != 0 {
				fill_bgcolor(&mut canvas, cmd.cell_y);
			}
			(canvas, is_opaque, false)
		};
		let (mut pixels, canvas_is_opaque, canvas_transient) = canvas;
		blit(
			&mut pixels,
			image_width,
			image_height,
			(cmd.x, cmd.y),
			Blit { pixels: raw, stride: width, rect: Rect { x: 0, y: 0, width, height } },
			alpha_blend && !is_opaque,
		);
		let atime = self.next_clock();
		let bytes = storage_for(image_width, image_height, canvas_is_opaque);
		let image = self.images.get_mut(&image_id).expect("the image exists");
		let frame_id = image.next_frame_id();
		image.frames.push(Frame {
			id: frame_id,
			data: Arc::new(pixels),
			is_opaque: canvas_is_opaque,
			gap,
			transient: transient || canvas_transient,
		});
		image.animation_duration = image.animation_duration.saturating_add(gap);
		image.atime = atime;
		image.used_storage += bytes;
		self.used_storage += bytes;
	}

	/// Edit one of the existing frames (`a=f` with a frame number that names
	/// one), composing the transmitted rectangle onto the frame itself.
	fn edit_frame(
		&mut self,
		image_id: u64,
		frame_number: u32,
		cmd: &Command,
		data: &TransmittedFrame<'_>,
	) {
		let TransmittedFrame { pixels: raw, width, height, is_opaque, alpha_blend, gap, transient } =
			*data;
		let Some(index) = frame_number.checked_sub(1) else {
			return;
		};
		let (image_width, image_height) = {
			let image = self.images.get(&image_id).expect("the image exists");
			if image.frame_at(index).is_none() {
				return;
			}
			(image.width, image.height)
		};
		if cmd.z != 0 {
			let image = self.images.get_mut(&image_id).expect("the image exists");
			image.set_frame_gap(index, gap as i32);
		}
		let atime = self.next_clock();
		let image = self.images.get_mut(&image_id).expect("the image exists");
		let frame = image.frame_at_mut(index).expect("the frame exists");
		// Pixels the renderer still holds are copied before the edit, so its
		// upload of the old frame stays valid and no longer matches.
		blit(
			Arc::make_mut(&mut frame.data).as_mut_slice(),
			image_width,
			image_height,
			(cmd.x, cmd.y),
			Blit { pixels: raw, stride: width, rect: Rect { x: 0, y: 0, width, height } },
			alpha_blend && !is_opaque,
		);
		// An edited frame keeps the opacity of the pixels it was composed onto,
		// so `is_opaque` is left alone.
		frame.transient = frame.transient || transient;
		image.atime = atime;
		if image.current_frame_index == index {
			image.current_frame_shown_at = None;
			self.touch();
		}
	}

	/// `a=a`: change a frame's gap, show a frame, start or stop the animation
	/// and choose how many times it loops.
	fn handle_animation_control(&mut self, cmd: &Command, outcome: &mut Outcome) {
		let Some(image_id) = self.lookup_image(cmd) else {
			let mut reply = Reply::new();
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.animation_command_refers_to_non_existent_image_with_id_and_n",
					id = cmd.id,
					image_number = cmd.image_number
				),
			);
			outcome.reply = reply.finish(ReplyHeader::from_command(cmd), false);
			return;
		};
		let mut changed = false;
		let image = self.images.get_mut(&image_id).expect("the image exists");
		if cmd.num_lines != 0 {
			// `r`: the gap of one frame (1-based).
			let index = cmd.num_lines - 1;
			if index <= image.frame_count() && cmd.z != 0 {
				image.set_frame_gap(index, cmd.z);
			}
		}
		if cmd.num_cells != 0 {
			// `c`: the frame to show (1-based).
			let index = cmd.num_cells - 1;
			if index != image.current_frame_index && index <= image.frame_count() {
				image.current_frame_index = index;
				image.current_frame_shown_at = None;
				changed = true;
			}
		}
		if cmd.data_width != 0 {
			// `s`: 1 stops, 2 runs and waits for more frames, 3 runs and loops.
			let old_state = image.animation_state;
			image.animation_state = match cmd.data_width {
				1 => AnimationState::Stopped,
				2 => AnimationState::Loading,
				3 => AnimationState::Running,
				_ => image.animation_state,
			};
			if image.animation_state == AnimationState::Stopped {
				image.current_loop = 0;
			} else if old_state == AnimationState::Stopped {
				image.current_frame_shown_at = None;
				image.is_drawn = true;
			}
			image.current_loop = 0;
		}
		if cmd.data_height != 0 {
			// `v`: 1 loops forever, anything else loops `v - 1` times.
			image.max_loops = cmd.data_height - 1;
		}
		if changed {
			self.touch();
		}
	}

	/// `a=c`: copy a rectangle of one frame onto another.
	fn handle_compose(&mut self, cmd: &Command, reply: &mut Reply, outcome: &mut Outcome) {
		let header = ReplyHeader::from_command(cmd);
		let Some(image_id) = self.lookup_image(cmd) else {
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.animation_command_refers_to_non_existent_image_with_id_and_n",
					id = cmd.id,
					image_number = cmd.image_number
				),
			);
			outcome.reply = reply.finish(header, true);
			return;
		};
		let image = &self.images[&image_id];
		let Some(source) = image.frame_for_number(cmd.num_lines) else {
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.no_source_frame_number_exists_in_image_id",
					num_lines = cmd.num_lines,
					client_id = image.client_id
				),
			);
			outcome.reply = reply.finish(header, true);
			return;
		};
		let Some(destination) = image.frame_for_number(cmd.num_cells) else {
			reply.fail(
				Code::ENoEnt,
				stencil_i18n::tr!(
					"graphics_mod.no_destination_frame_number_exists_in_image_id",
					num_cells = cmd.num_cells,
					client_id = image.client_id
				),
			);
			outcome.reply = reply.finish(header, true);
			return;
		};
		// 64-bit arithmetic so that an offset of `u32::MAX` cannot wrap into a
		// passing bounds check.
		let width = u64::from(if cmd.width == 0 {
			image.width
		} else {
			cmd.width
		});
		let height = u64::from(if cmd.height == 0 {
			image.height
		} else {
			cmd.height
		});
		let (image_width, image_height) = (u64::from(image.width), u64::from(image.height));
		let (dest_x, dest_y) = (u64::from(cmd.x), u64::from(cmd.y));
		let (src_x, src_y) = (u64::from(cmd.cell_x), u64::from(cmd.cell_y));
		if dest_x + width > image_width || dest_y + height > image_height {
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!("graphics_mod.the_destination_rectangle_is_out_of_bounds"),
			);
			outcome.reply = reply.finish(header, true);
			return;
		}
		if src_x + width > image_width || src_y + height > image_height {
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!("graphics_mod.the_source_rectangle_is_out_of_bounds"),
			);
			outcome.reply = reply.finish(header, true);
			return;
		}
		let source = source.clone();
		if source.id == destination.id
			&& src_x.max(dest_x) < src_x.min(dest_x) + width
			&& src_y.max(dest_y) < src_y.min(dest_y) + height
		{
			reply.fail(
				Code::EInval,
				stencil_i18n::tr!(
					"graphics_mod.the_source_and_destination_rectangles_overlap_and_the_src_an"
				),
			);
			outcome.reply = reply.finish(header, true);
			return;
		}
		let (image_width, image_height) = (image.width, image.height);
		let atime = self.next_clock();
		let index = cmd.num_cells - 1;
		let image = self.images.get_mut(&image_id).expect("the image exists");
		let destination = image.frame_at_mut(index).expect("the frame exists");
		// `source` holds the source frame's pixels, so composing a frame onto
		// itself copies them first, as does a destination the renderer holds.
		blit(
			Arc::make_mut(&mut destination.data).as_mut_slice(),
			image_width,
			image_height,
			(dest_x as u32, dest_y as u32),
			Blit {
				pixels: &source.data,
				stride: image_width,
				rect:   Rect {
					x:      src_x as u32,
					y:      src_y as u32,
					width:  width as u32,
					height: height as u32,
				},
			},
			cmd.cursor_movement == 0 && !source.is_opaque,
		);
		destination.transient = source.transient || destination.transient;
		image.atime = atime;
		if image.current_frame_index == index {
			image.current_frame_shown_at = None;
			self.touch();
		}
		outcome.reply = reply.finish(header, true);
	}

	/// `d=f` / `d=F`: delete one animation frame, or the whole image for the
	/// uppercase form when it has no frames left. Delete commands never reply.
	fn handle_delete_frames(&mut self, cmd: &Command) {
		let Some(image_id) = self.lookup_image(cmd) else {
			return;
		};
		let free = cmd.delete_action.is_some_and(|spec| spec.free);
		if self.images[&image_id].frame_count() == 0 {
			if free {
				self.remove_image(image_id);
			}
			return;
		}
		let atime = self.next_clock();
		let image = self.images.get_mut(&image_id).expect("the image exists");
		let mut frame_number = cmd.num_lines.min(image.frame_count() + 1);
		if frame_number == 0 {
			frame_number = 1;
		}
		let remove_root = frame_number == 1;
		// The index of the frame in `frames`; the root frame is not one of them.
		let removed_index = if remove_root { 0 } else { frame_number - 2 };
		let (removed_gap, was_opaque) = if remove_root {
			(image.root_frame.gap, image.root_frame.is_opaque)
		} else {
			let frame = &image.frames[removed_index as usize];
			(frame.gap, frame.is_opaque)
		};
		image.animation_duration = image.animation_duration.saturating_sub(removed_gap);
		if remove_root {
			image.root_frame = image.frames.remove(0);
		} else {
			image.frames.remove(removed_index as usize);
		}
		let bytes = storage_for(image.width, image.height, was_opaque);
		image.used_storage = image.used_storage.saturating_sub(bytes);
		image.atime = atime;
		// A frame index past the end means the frame that was shown is gone;
		// otherwise the removal shifts everything after it down by one.
		if image.current_frame_index > image.frame_count() {
			image.current_frame_index = image.frame_count();
			image.current_frame_shown_at = None;
		} else if removed_index == image.current_frame_index {
			image.current_frame_shown_at = None;
		} else if removed_index < image.current_frame_index {
			image.current_frame_index -= 1;
		}
		self.used_storage = self.used_storage.saturating_sub(bytes);
		self.touch();
	}

	/// Advance every running animation to `now` (ms on the renderer's clock,
	/// a document's time), returning when the renderer should call this
	/// again, or `None` when nothing is animating.
	///
	/// Frames with a zero gap are skipped, the animation loops or stops at the
	/// last frame according to its state and loop count.
	pub fn animate(&mut self, now: f64) -> Option<f64> {
		let _span = tracing::trace_span!("kitty_animation", count = self.images.len()).entered();
		let mut next_deadline: Option<f64> = None;
		let mut dirtied = false;
		let mut consider = |deadline: f64| match next_deadline {
			Some(current) if current <= deadline => {},
			_ => next_deadline = Some(deadline),
		};
		for image in self.images.values_mut() {
			if !image.is_animatable() {
				continue;
			}
			let gap = image.current_frame().gap;
			// The clock starts at the first scan after a frame or state change,
			// and is remembered so later scans measure from the same instant.
			let shown_at = if let Some(shown_at) = image.current_frame_shown_at {
				shown_at
			} else {
				image.current_frame_shown_at = Some(now);
				now
			};
			let next_at = shown_at + f64::from(gap);
			if now < next_at {
				consider(next_at);
				continue;
			}
			let mut stopped = false;
			let total_frames = image.frame_count() + 1;
			let mut visited = 0u32;
			loop {
				let next = (image.current_frame_index + 1) % total_frames;
				if next == 0 {
					if image.animation_state == AnimationState::Loading {
						stopped = true;
						break;
					}
					image.current_loop += 1;
					if image.max_loops != 0 && image.current_loop >= image.max_loops {
						stopped = true;
						break;
					}
				}
				image.current_frame_index = next;
				if image.current_frame().gap != 0 {
					break;
				}
				visited += 1;
				if visited >= total_frames {
					image.animation_duration = 0;
					stopped = true;
					break;
				}
			}
			if stopped {
				continue;
			}
			image.current_frame_shown_at = Some(now);
			dirtied = true;
			let frame_ends = now + f64::from(image.current_frame().gap);
			if frame_ends > now {
				consider(frame_ends);
			}
		}
		if dirtied {
			self.touch();
		}
		next_deadline
	}

	// }}}

	// Image store {{{

	/// The internal id of the image the client called `id`.
	fn image_by_client_id(&self, id: u32) -> Option<u64> {
		self
			.images
			.iter()
			.find(|(_, img)| img.client_id == id)
			.map(|(internal, _)| *internal)
	}

	/// The internal id of the newest image the client numbered `number`.
	fn image_by_client_number(&self, number: u32) -> Option<u64> {
		self
			.images
			.iter()
			.filter(|(_, img)| img.client_number == number)
			.map(|(internal, _)| *internal)
			.max()
	}

	/// The image with the given internal id.
	fn find_or_create_image(&mut self, client_id: u32) -> (u64, bool) {
		if client_id != 0
			&& let Some(internal) = self.image_by_client_id(client_id)
		{
			return (internal, true);
		}
		self.image_id_counter += 1;
		if self.image_id_counter == 0 {
			self.image_id_counter += 1;
		}
		let internal = self.image_id_counter;
		self.images.insert(internal, Image::new(internal));
		(internal, false)
	}

	/// The smallest positive id no stored image uses.
	fn free_client_id(&self) -> u32 {
		let used: Vec<u32> = {
			let mut ids: Vec<u32> = self
				.images
				.values()
				.map(|img| img.client_id)
				.filter(|id| *id != 0)
				.collect();
			ids.sort_unstable();
			ids.dedup();
			ids
		};
		let mut answer = 1;
		for id in used {
			if id != answer {
				break;
			}
			answer = id + 1;
		}
		answer
	}

	/// Drop an image and everything it accounts for.
	fn remove_image(&mut self, internal_id: u64) {
		if self
			.loading
			.loading_for
			.is_some_and(|loading| loading.image == internal_id)
		{
			self.loading.release_buffers();
			self.loading.aborted = true;
		}
		if let Some(image) = self.images.remove(&internal_id) {
			self.used_storage = self.used_storage.saturating_sub(image.used_storage);
			self.touch();
		}
	}

	/// Drop every image the predicate accepts, except the one to skip.
	fn remove_images(&mut self, skip: u64, predicate: impl Fn(&Image) -> bool) -> bool {
		let ids: Vec<u64> = self
			.images
			.iter()
			.filter(|(id, img)| **id != skip && predicate(img))
			.map(|(id, _)| *id)
			.collect();
		for id in &ids {
			self.remove_image(*id);
		}
		!ids.is_empty()
	}

	/// Make room for the newest image, kitty's eviction policy: first the images
	/// nobody refers to, then transient ones, then the least recently used.
	fn apply_storage_quota(&mut self, keep: Option<u64>) {
		self.remove_images(keep.unwrap_or(0), |img| {
			!img.root_frame_data_loaded || img.placements.is_empty()
		});
		if self.used_storage < self.storage_limit {
			return;
		}
		let keep = keep.unwrap_or(0);
		let mut candidates: Vec<(bool, u64, u64)> = self
			.images
			.iter()
			.filter(|(id, _)| **id != keep)
			.map(|(id, img)| (img.transient(), img.atime, *id))
			.collect();
		// Transient and older images go first.
		candidates.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
		let mut left = candidates.len();
		for (_, _, id) in candidates {
			if self.used_storage <= self.storage_limit {
				break;
			}
			self.remove_image(id);
			left -= 1;
		}
		if left == 0 || self.images.is_empty() {
			// Nothing else can be evicted, so the accounting is restarted
			// rather than left over the quota forever.
			self.used_storage = 0;
		}
	}

	/// Remove the placements the predicate accepts, and then any image the
	/// client can no longer refer to.
	///
	/// `free` also drops the images whose placements are all gone (only the
	/// uppercase delete specifiers do that), and when `only_matched` is false
	/// every image that ends up without placements is dropped even if nothing
	/// matched.
	fn filter_placements(
		&mut self,
		free: bool,
		only_matched: bool,
		predicate: impl Fn(&Image, &Placement) -> bool,
	) -> bool {
		let image_ids: Vec<u64> = self.images.keys().copied().collect();
		let mut removed_any = false;
		for image_id in image_ids {
			let mut matched = false;
			let ref_ids: Vec<u64> = self.images[&image_id].placements.keys().copied().collect();
			for ref_id in ref_ids {
				let hit = {
					let image = &self.images[&image_id];
					image
						.placements
						.get(&ref_id)
						.is_some_and(|p| predicate(image, p))
				};
				if hit {
					self
						.images
						.get_mut(&image_id)
						.expect("the image exists")
						.placements
						.remove(&ref_id);
					matched = true;
					removed_any = true;
					self.touch();
				}
			}
			if (!only_matched || matched) && self.images[&image_id].placements.is_empty() {
				let image = &self.images[&image_id];
				if free || image.client_id == 0 {
					self.remove_image(image_id);
				}
			}
		}
		removed_any
	}

	/// Note that something the renderer draws changed.
	const fn touch(&mut self) {
		self.generation = self.generation.wrapping_add(1);
		if self.generation == 0 {
			self.generation = 1;
		}
	}

	/// The manager's logical clock, used to order images by last use.
	const fn next_clock(&mut self) -> u64 {
		self.clock += 1;
		self.clock
	}

	// }}}

	// Screen behavior {{{

	/// Move the placements along with the text. Cell images move with the
	/// placeholder text they belong to, and every non-virtual placement moves.
	pub fn scroll(&mut self, scroll: &Scroll, cell: CellSize) {
		if self.images.is_empty() {
			return;
		}
		self.touch();
		let mut empty = Vec::new();
		for (&image_id, image) in &mut self.images {
			image.placements.retain(|_, placement| {
				if placement.is_virtual {
					return true;
				}
				match scroll.margins {
					None => {
						placement.start_row += scroll.amount;
						placement.start_row + placement.effective_num_rows as i32 > scroll.limit
					},
					Some((top, bottom)) => !scroll_with_margins(placement, scroll, top, bottom, cell),
				}
			});
			if image.placements.is_empty() && image.client_id == 0 && image.client_number == 0 {
				empty.push(image_id);
			}
		}
		for image_id in empty {
			self.remove_image(image_id);
		}
	}

	/// Remove every placement that is visible on screen; with `all` set, the
	/// ones in scrollback go as well and the images are freed.
	///
	/// The screen calls this on a hard reset (with `all` false, so that images
	/// in scrollback survive), on `ED 2` (false) and `ED 3` (true), and when the
	/// alternate screen is entered (true).
	pub fn clear(&mut self, all: bool) {
		self.filter_placements(true, false, |_, placement| {
			!placement.is_virtual
				&& (all || placement.start_row + placement.effective_num_rows as i32 > 0)
		});
	}

	/// Shift the placements up when the screen shrinks by whole rows without
	/// changing its width, as kitty does.
	pub fn resize(
		&mut self,
		old_columns: i32,
		columns: i32,
		content_lines_before: i32,
		content_lines_after: i32,
	) {
		self.touch();
		if columns != old_columns || content_lines_before <= content_lines_after {
			return;
		}
		let shrink = content_lines_before - content_lines_after;
		for image in self.images.values_mut() {
			for placement in image.placements.values_mut() {
				if placement.is_virtual || placement.is_cell_image() {
					continue;
				}
				placement.start_row -= shrink;
			}
		}
	}

	/// The first cell, as (row, column), of every placement that sits on a
	/// line, for [`Self::set_rows`] to put back once the lines moved.
	pub fn cells(&self) -> impl Iterator<Item = (i32, i32)> {
		self
			.images
			.values()
			.flat_map(|image| image.placements.values())
			.filter(|placement| !placement.is_virtual && !placement.is_cell_image())
			.map(|placement| (placement.start_row, placement.start_column))
	}

	/// Moves the placements of [`Self::cells`] to `rows`, in its order.
	pub fn set_rows(&mut self, rows: impl IntoIterator<Item = i32>) {
		self.touch();
		self
			.images
			.values_mut()
			.flat_map(|image| image.placements.values_mut())
			.filter(|placement| !placement.is_virtual && !placement.is_cell_image())
			.zip(rows)
			.for_each(|(placement, row)| placement.start_row = row);
	}

	/// Recompute the cell based sizes after the cell size in pixels changed.
	pub fn rescale(&mut self, cell: CellSize) {
		self.touch();
		for image in self.images.values_mut() {
			for placement in image.placements.values_mut() {
				if placement.is_virtual || placement.is_cell_image() {
					continue;
				}
				placement.cell_x_offset = placement.cell_x_offset.min(cell.width.saturating_sub(1));
				placement.cell_y_offset = placement.cell_y_offset.min(cell.height.saturating_sub(1));
				placement::update_dest_rect(placement, cell);
			}
		}
	}

	/// Drop the placements created for Unicode placeholder cells in the given
	/// rows, so that the row can be scanned again.
	pub fn remove_cell_images(&mut self, top: i32, bottom: i32) {
		self.filter_placements(false, false, |_, placement| {
			placement.is_cell_image() && placement.start_row >= top && placement.last_row() <= bottom
		});
	}

	/// Drop every placement created for Unicode placeholder cells.
	pub fn remove_all_cell_images(&mut self) {
		self.filter_placements(false, false, |_, placement| placement.is_cell_image());
	}

	/// Draw the Unicode placeholders of one row: drop the cell images the row
	/// had, scan its cells and create a placement per run of placeholders.
	///
	/// Returns whether the row contains any placeholder cells, which the caller
	/// can cache to skip scanning rows that never had one.
	pub fn update_row_placeholders(&mut self, row: i32, line: &Line, cell: CellSize) -> bool {
		self.remove_cell_images(row, row);
		let spans = placeholders_in_row(line);
		if spans.is_empty() {
			return false;
		}
		for span in spans {
			let run = CellImage {
				row,
				col: span.start_col as i32,
				img_col: span.src_col,
				img_row: span.src_row,
				columns: span.len,
				rows: 1,
			};
			self.put_cell_image(span.image_id, span.placement_id, run, cell);
		}
		true
	}

	/// Create the placement for one run of Unicode placeholder cells, as a real
	/// placement of the image the virtual placement belongs to.
	///
	/// `img_col` and `img_row` are the source cell of the image to show at
	/// `col`/`row`, and the run is fitted into the rectangle of `columns` by
	/// `rows` cells that the virtual placement described, with the aspect ratio
	/// preserved.
	fn put_cell_image(
		&mut self,
		image_id: u32,
		placement_id: u32,
		cells: CellImage,
		cell: CellSize,
	) {
		let CellImage { row, col, img_col, img_row, columns, rows } = cells;
		let Some(image_internal_id) = self.image_by_client_id(image_id) else {
			return;
		};
		let virtual_ref = {
			let image = &self.images[&image_internal_id];
			if placement_id != 0 {
				image
					.placements
					.values()
					.find(|p| p.is_virtual && p.client_id == placement_id)
					.map(|p| (p.internal_id, p.num_cols, p.num_rows))
			} else {
				image
					.placements
					.values()
					.find(|p| p.is_virtual)
					.map(|p| (p.internal_id, p.num_cols, p.num_rows))
			}
		};
		let Some((virtual_id, virtual_cols, virtual_rows)) = virtual_ref else {
			return;
		};
		let (image_width, image_height) = {
			let image = &self.images[&image_internal_id];
			(image.width, image.height)
		};
		let cw = cell.width.max(1);
		let ch = cell.height.max(1);
		let image_columns = if virtual_cols == 0 {
			image_width.div_ceil(cw)
		} else {
			virtual_cols
		};
		let image_rows = if virtual_rows == 0 {
			image_height.div_ceil(ch)
		} else {
			virtual_rows
		};
		let mut placement = Placement::new(0);
		placement.cell_of = virtual_id;
		placement.start_row = row;
		placement.start_column = col;
		placement.num_cols = columns;
		placement.num_rows = rows;
		// The image is fitted into the box the virtual placement describes,
		// keeping the aspect ratio and centering it.
		let box_width = (u64::from(image_columns) * u64::from(cw)) as f32;
		let box_height = (u64::from(image_rows) * u64::from(ch)) as f32;
		let (x_scale, y_scale, x_offset, y_offset) =
			if image_width as f32 * box_height > image_height as f32 * box_width {
				let scale = box_width / (image_width.max(1) as f32);
				(scale, scale, 0.0, (box_height - image_height as f32 * scale) / 2.0)
			} else {
				let scale = box_height / (image_height.max(1) as f32);
				(scale, scale, (box_width - image_width as f32 * scale) / 2.0, 0.0)
			};
		let x_dst = (img_col.saturating_mul(cw)) as f32;
		let y_dst = (img_row.saturating_mul(ch)) as f32;
		let w_dst = (columns.saturating_mul(cw)) as f32;
		let h_dst = (rows.saturating_mul(ch)) as f32;
		placement.src_x = (x_dst - x_offset) / x_scale;
		placement.src_y = (y_dst - y_offset) / y_scale;
		placement.src_width = w_dst / x_scale;
		placement.src_height = h_dst / y_scale;
		if placement.src_x < 0.0 {
			placement.src_width += placement.src_x;
			placement.cell_x_offset = (-placement.src_x * x_scale) as u32;
			placement.src_x = 0.0;
			let column_offset = placement.cell_x_offset / cw;
			placement.cell_x_offset %= cw;
			placement.start_column += column_offset as i32;
			if placement.num_cols <= column_offset {
				return;
			}
			placement.num_cols -= column_offset;
		}
		if placement.src_y < 0.0 {
			placement.src_height += placement.src_y;
			placement.cell_y_offset = (-placement.src_y * y_scale) as u32;
			placement.src_y = 0.0;
			let row_offset = placement.cell_y_offset / ch;
			placement.cell_y_offset %= ch;
			placement.start_row += row_offset as i32;
			if placement.num_rows <= row_offset {
				return;
			}
			placement.num_rows -= row_offset;
		}
		if placement.src_x + placement.src_width > image_width as f32 {
			let redundant_w = placement.src_x + placement.src_width - image_width as f32;
			let redundant_cols = (redundant_w * x_scale) as u32 / cw;
			if placement.num_cols <= redundant_cols {
				return;
			}
			placement.src_width -= redundant_cols as f32 * cw as f32 / x_scale;
			placement.num_cols -= redundant_cols;
		}
		if placement.src_y + placement.src_height > image_height as f32 {
			let redundant_h = placement.src_y + placement.src_height - image_height as f32;
			let redundant_rows = (redundant_h * y_scale) as u32 / ch;
			if placement.num_rows <= redundant_rows {
				return;
			}
			placement.src_height -= redundant_rows as f32 * ch as f32 / y_scale;
			placement.num_rows -= redundant_rows;
		}
		// The text is drawn on top of a placeholder image.
		placement.z_index = -1;
		placement::update_dest_rect(&mut placement, cell);
		let atime = self.next_clock();
		let image = self
			.images
			.get_mut(&image_internal_id)
			.expect("the image exists");
		let internal_id = image.next_ref_id();
		placement.internal_id = internal_id;
		image.placements.insert(internal_id, placement);
		image.atime = atime;
		self.touch();
	}

	/// Every placement a renderer can draw, sorted the way they stack: by
	/// z-index, then image, then placement.
	///
	/// Placements whose chain of parents is broken are dropped, and so are the
	/// images that end up without placements, exactly as kitty does when it
	/// builds its layer list.
	pub fn visible_placements(&mut self) -> Vec<PlacementView> {
		if self.images.is_empty() {
			return Vec::new();
		}
		// Building the layer list is what tells kitty whether an animated image
		// is on screen, so animations are (re)started from here too.
		for image in self.images.values_mut() {
			image.is_drawn = false;
		}
		let mut broken: Vec<(u64, u64)> = Vec::new();
		loop {
			broken.clear();
			for (&image_id, image) in &self.images {
				for (&ref_id, placement) in &image.placements {
					if !placement.is_virtual
						&& placement::resolve_position(&self.images, placement) == Resolved::Broken
					{
						broken.push((image_id, ref_id));
					}
				}
			}
			if broken.is_empty() {
				break;
			}
			for (image_id, ref_id) in &broken {
				let image_removed = if let Some(image) = self.images.get_mut(image_id) {
					image.placements.remove(ref_id);
					true
				} else {
					false
				};
				if image_removed {
					self.touch();
					if self.images[image_id].placements.is_empty() {
						self.remove_image(*image_id);
					}
				}
			}
		}
		let mut views = Vec::new();
		let mut drawn: Vec<u64> = Vec::new();
		for (image_id, image) in &self.images {
			for placement in image.placements.values() {
				if placement.is_virtual {
					continue;
				}
				let (row, col) = match placement::resolve_position(&self.images, placement) {
					Resolved::At { row, col } => (row, col),
					Resolved::Invisible | Resolved::Broken => continue,
				};
				if drawn.last() != Some(image_id) {
					drawn.push(*image_id);
				}
				views.push(PlacementView {
					image_id: image.client_id,
					image_internal_id: *image_id,
					placement_id: placement.client_id,
					placement_internal_id: placement.internal_id,
					row,
					col,
					cols: placement.effective_num_cols,
					rows: placement.effective_num_rows,
					num_cols: placement.num_cols,
					num_rows: placement.num_rows,
					cell_x_offset: placement.cell_x_offset,
					cell_y_offset: placement.cell_y_offset,
					src_x: placement.src_x,
					src_y: placement.src_y,
					src_width: placement.src_width,
					src_height: placement.src_height,
					z_index: placement.z_index,
					is_cell_image: placement.is_cell_image(),
					image_width: image.width,
					image_height: image.height,
					pixels: Arc::clone(&image.current_frame().data),
				});
			}
		}
		for image_id in drawn {
			if let Some(image) = self.images.get_mut(&image_id) {
				image.is_drawn = true;
			}
		}
		views.sort_by_key(|v| (v.z_index, v.image_internal_id, v.placement_internal_id));
		views
	}

	// }}}
}

/// Whether an image's id falls inside the range a `d=r` command gives.
const fn image_in_id_range(image: &Image, cmd: &Command) -> bool {
	image.client_id != 0 && cmd.x <= image.client_id && image.client_id <= cmd.y
}

/// Whether a placement covers the given column, counting the cells a `d`
/// command names from one.
const fn column_matches(placement: &Placement, column: u32) -> bool {
	let column = column as i32 - 1;
	placement.start_column <= column
		&& column < placement.start_column + placement.effective_num_cols as i32
}

/// Whether a placement covers the given row, counting the cells a `d` command
/// names from one.
const fn row_matches(placement: &Placement, row: u32) -> bool {
	let row = row as i32 - 1;
	placement.start_row <= row && row < placement.start_row + placement.effective_num_rows as i32
}

/// Scroll a placement that is inside the scrolling region, clipping it when it
/// runs against a margin. Returns whether it must be dropped.
fn scroll_with_margins(
	placement: &mut Placement,
	scroll: &Scroll,
	top: u32,
	bottom: u32,
	cell: CellSize,
) -> bool {
	let (top, bottom) = (top as i32, bottom as i32);
	let within = placement.start_row >= top && placement.last_row() <= bottom;
	if !within {
		return false;
	}
	placement.start_row += scroll.amount;
	if placement.last_row() < top || placement.start_row > bottom {
		return true;
	}
	let scale = placement::src_pixels_per_screen_pixel(placement, cell);
	if placement.start_row < top {
		// The image moved up and its top rows left the region.
		let clipped_rows = (top - placement.start_row) as u32;
		let clip_amount =
			scale * (cell.height as f32 * clipped_rows as f32 - placement.cell_y_offset as f32);
		if placement.src_height <= clip_amount {
			return true;
		}
		placement.src_y += clip_amount;
		placement.src_height -= clip_amount;
		placement.effective_num_rows = placement.effective_num_rows.saturating_sub(clipped_rows);
		if placement.num_rows != 0 {
			placement.num_rows = placement.num_rows.saturating_sub(clipped_rows);
		}
		placement.cell_y_offset = 0;
		placement.start_row += clipped_rows as i32;
	} else if placement.last_row() > bottom {
		// The image moved down and its bottom rows left the region.
		let clipped_rows = (placement.last_row() - bottom) as u32;
		let visible_height_px = (cell.height as f32).mul_add(
			(placement.effective_num_rows.saturating_sub(clipped_rows)) as f32,
			-(placement.cell_y_offset as f32),
		);
		let new_src_height = scale * visible_height_px;
		if new_src_height <= 0.0 {
			return true;
		}
		let clip_amount = placement.src_height - new_src_height;
		if clip_amount > 0.0 {
			placement.src_height -= clip_amount;
		}
		placement.effective_num_rows = placement.effective_num_rows.saturating_sub(clipped_rows);
		if placement.num_rows != 0 {
			placement.num_rows = placement.num_rows.saturating_sub(clipped_rows);
		}
	}
	placement.last_row() < top || placement.start_row > bottom
}

/// The file name a medium's payload holds: the bytes up to the first NUL.
fn medium_name(payload: &[u8]) -> String {
	let end = payload
		.iter()
		.position(|&b| b == 0)
		.unwrap_or(payload.len());
	String::from_utf8_lossy(&payload[..end]).into_owned()
}

/// Expand three byte per pixel RGB into four byte per pixel RGBA.
fn expand_rgb_to_rgba(data: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(data.len() / 3 * 4);
	let (pixels, _rest) = data.as_chunks::<3>();
	for pixel in pixels {
		out.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
	}
	out
}

/// The gap a frame gets for a `z` key: positive values are milliseconds,
/// negative ones make the frame gapless and zero means "not specified", which
/// kitty turns into its default gap.
const fn gap_for(z: i32) -> u32 {
	if z > 0 {
		z as u32
	} else if z < 0 {
		0
	} else {
		DEFAULT_GAP
	}
}

/// Fill an RGBA8 canvas with the `0xRRGGBBAA` color `bgcolor`, as kitty
/// fills a frame's canvas when the `Y` key gives a background color.
fn fill_bgcolor(canvas: &mut [u8], bgcolor: u32) {
	bytemuck::cast_slice_mut::<u8, Rgba8>(canvas).fill(Rgba8::from_u32(bgcolor));
}

/// Blend one source pixel onto a destination pixel in place, with float
/// arithmetic and truncation: a transparent source leaves the destination
/// alone.
fn alpha_blend(dest: &mut Rgba8, src: Rgba8) {
	if src.a() == 0 {
		return;
	}
	let (Rgba8(d), Rgba8(s)) = (*dest, src);
	let (dest_a, src_a) = (Rgba::from(*dest).a(), Rgba::from(src).a());
	let alpha = src_a + dest_a * (1.0 - src_a);
	let a = (255.0 * alpha) as u8;
	if a == 0 {
		*dest = Rgba8::TRANSPARENT;
		return;
	}
	let channel = |c: usize| {
		((f32::from(s[c]) * src_a + f32::from(d[c]) * dest_a * (1.0 - src_a)) / alpha) as u8
	};
	*dest = Rgba8([channel(0), channel(1), channel(2), a]);
}

/// One run of Unicode placeholder cells: where it sits on the grid and which
/// part of the image's cell box it shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CellImage {
	/// The grid row of the run's first cell (negative in the scrollback).
	row:     i32,
	/// The grid column of the run's first cell.
	col:     i32,
	/// The column of the image's cell box the run starts at.
	img_col: u32,
	/// The row of the image's cell box the run starts at.
	img_row: u32,
	/// How many cells wide the run is.
	columns: u32,
	/// How many cells tall the run is.
	rows:    u32,
}

/// The rectangle a client transmitted for one animation frame: its pixels,
/// already expanded to RGBA8, plus the composition hints kitty applies to it.
#[derive(Clone, Copy, Debug)]
struct TransmittedFrame<'a> {
	/// The RGBA8 pixels of the rectangle.
	pixels:      &'a [u8],
	/// How many pixels wide the rectangle is.
	width:       u32,
	/// How many pixels tall the rectangle is.
	height:      u32,
	/// Whether the data has no transparency at all.
	is_opaque:   bool,
	/// Whether the rectangle is alpha blended over its canvas (kitty's `X`).
	alpha_blend: bool,
	/// How long the frame is shown, in milliseconds.
	gap:         u32,
	/// Whether the client hinted that the frame is transient (`N=1`).
	transient:   bool,
}

/// A rectangle of pixels: where it starts and how big it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
	/// The left edge, in pixels.
	x:      u32,
	/// The top edge, in pixels.
	y:      u32,
	/// How many pixels wide the rectangle is.
	width:  u32,
	/// How many pixels tall the rectangle is.
	height: u32,
}

/// A rectangle of RGBA8 pixels inside a buffer, with the buffer's row stride.
#[derive(Clone, Copy, Debug)]
struct Blit<'a> {
	/// The pixels of the buffer the rectangle lives in.
	pixels: &'a [u8],
	/// How many pixels one row of that buffer holds.
	stride: u32,
	/// The rectangle to copy.
	rect:   Rect,
}

/// Copy the rectangle of `src` onto (`dest_x`, `dest_y`) of a `dest_stride` by
/// `dest_h` RGBA8 canvas, clipping whatever runs past the canvas; with `blend`
/// each pixel is alpha blended over the canvas, otherwise it replaces it.
///
/// This is both of kitty's composition helpers: the animation path passes the
/// rectangle a frame transmitted as the source (its stride is the rectangle's
/// own width), and the `a=c` path passes a rectangle of one frame (stride =
/// the image width) at the destination offset.
fn blit(
	dest: &mut [u8],
	dest_stride: u32,
	dest_h: u32,
	dest_at: (u32, u32),
	src: Blit<'_>,
	blend: bool,
) {
	let (dest_x, dest_y) = dest_at;
	if dest_x >= dest_stride || dest_y >= dest_h {
		return;
	}
	let rows = src.rect.height.min(dest_h - dest_y);
	let columns = src.rect.width.min(dest_stride - dest_x);
	for row in 0..rows {
		let dest_start = ((row + dest_y) as usize * dest_stride as usize + dest_x as usize) * 4;
		let src_start = ((row + src.rect.y) as usize * src.stride as usize + src.rect.x as usize) * 4;
		let length = columns as usize * 4;
		let (Some(dest_row), Some(src_row)) = (
			dest.get_mut(dest_start..dest_start + length),
			src.pixels.get(src_start..src_start + length),
		) else {
			return;
		};
		if blend {
			let dest_row = bytemuck::cast_slice_mut::<u8, Rgba8>(dest_row);
			for (dest_pixel, &src_pixel) in dest_row.iter_mut().zip(bytemuck::cast_slice(src_row)) {
				alpha_blend(dest_pixel, src_pixel);
			}
		} else {
			dest_row.copy_from_slice(src_row);
		}
	}
}

/// An upload in progress: the chunked payload as it arrives, or the data read
/// from a file, shared memory object or temporary file.
#[derive(Debug, Default)]
struct LoadData {
	/// The bytes collected so far.
	buf:              Vec<u8>,
	/// How much room kitty's bookkeeping thinks the buffer has, which decides
	/// when a chunk is refused as too big.
	buf_capacity:     usize,
	/// How many bytes the finished data must have.
	data_size:        usize,
	/// Whether the data is four byte aligned, as the GPU path wants it.
	is_4byte_aligned: bool,
	/// Whether the data has no alpha channel.
	is_opaque:        bool,
	/// Whether every chunk has arrived.
	completed:        bool,
	/// The width the data describes, as declared or as decoded from a PNG.
	width:            u32,
	/// The height the data describes, as declared or as decoded from a PNG.
	height:           u32,
	/// The command that started the upload; its keys are echoed in the reply and
	/// reused by the chunks that follow.
	start_command:    Command,
	/// The image the upload belongs to, while an upload is in progress.
	loading_for:      Option<LoadingFor>,
	/// Whether the image for the last chunked upload was removed before the
	/// upload finished, so trailing chunks are rejected without creating an
	/// anonymous image.
	aborted:          bool,
}

/// Which image an upload in progress belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LoadingFor {
	/// The internal id of the image.
	image:    u64,
	/// The frame being loaded, zero for the root frame.
	frame_id: u32,
}

impl LoadData {
	/// Forget everything, including which command started the upload.
	fn clear(&mut self) {
		*self = Self::default();
	}

	/// Free the collected data, keeping the upload bookkeeping, as kitty does.
	fn release_buffers(&mut self) {
		self.buf = Vec::new();
		self.buf_capacity = 0;
		self.loading_for = None;
	}
}

/// A stored image, as the renderer sees it.
#[derive(Clone, Debug)]
pub struct ImageView<'a> {
	/// The id the client gave the image, zero when it gave none.
	pub id:              u32,
	/// The manager's own id for the image.
	pub internal_id:     u64,
	/// Width in pixels.
	pub width:           u32,
	/// Height in pixels.
	pub height:          u32,
	/// The id of the frame that is currently displayed.
	pub frame_id:        u32,
	/// Whether the frame has no transparency at all, so a renderer can skip
	/// blending it.
	pub is_opaque:       bool,
	/// The RGBA8 pixels, shared with the manager.
	pub pixels:          &'a Arc<Vec<u8>>,
	/// Whether the image asked to be evicted first.
	pub transient:       bool,
	/// How many placements the image has.
	pub placement_count: usize,
	/// How many bytes of the storage quota the image accounts for.
	pub used_storage:    usize,
	/// Whether the image's data has been decoded and stored.
	pub loaded:          bool,
}

impl<'a> ImageView<'a> {
	/// Describe one stored image.
	fn new(image: &'a Image) -> Self {
		Self {
			id:              image.client_id,
			internal_id:     image.internal_id,
			width:           image.width,
			height:          image.height,
			frame_id:        image.current_frame().id,
			is_opaque:       image.current_frame().is_opaque,
			pixels:          &image.current_frame().data,
			transient:       image.transient(),
			placement_count: image.placements.len(),
			used_storage:    image.used_storage,
			loaded:          image.root_frame_data_loaded,
		}
	}
}

/// One placement, as the renderer sees it.
#[derive(Clone, Debug)]
pub struct PlacementView {
	/// The id of the image, zero when the client gave the image no id.
	pub image_id:              u32,
	/// The manager's id of the image.
	pub image_internal_id:     u64,
	/// The id the client gave the placement, zero when it gave none.
	pub placement_id:          u32,
	/// The manager's id of the placement.
	pub placement_internal_id: u64,
	/// The row of the first cell, zero at the top of the screen; negative rows
	/// are in scrollback and the caller has to add its own scroll offset when
	/// drawing.
	pub row:                   i32,
	/// The column of the first cell.
	pub col:                   i32,
	/// How many cells wide the placement is.
	pub cols:                  u32,
	/// How many cells tall the placement is.
	pub rows:                  u32,
	/// The width in cells the client asked for, zero when the image's own
	/// size decides.
	pub num_cols:              u32,
	/// The height in cells the client asked for, zero when the image's own
	/// size decides.
	pub num_rows:              u32,
	/// The pixel offset inside the first cell, horizontally.
	pub cell_x_offset:         u32,
	/// The pixel offset inside the first cell, vertically.
	pub cell_y_offset:         u32,
	/// The left edge of the source rectangle in pixels.
	pub src_x:                 f32,
	/// The top edge of the source rectangle in pixels.
	pub src_y:                 f32,
	/// The width of the source rectangle in pixels.
	pub src_width:             f32,
	/// The height of the source rectangle in pixels.
	pub src_height:            f32,
	/// The stacking order: negative values are drawn below the text.
	pub z_index:               i32,
	/// Whether the placement exists only for Unicode placeholder cells.
	pub is_cell_image:         bool,
	/// The width of the image in pixels.
	pub image_width:           u32,
	/// The height of the image in pixels.
	pub image_height:          u32,
	/// The RGBA8 pixels of the image, shared with the manager; the allocation
	/// identifies the frame, a changed frame gets a new one.
	pub pixels:                Arc<Vec<u8>>,
}

impl PlacementView {
	/// The rectangle the source rectangle is drawn into, as
	/// `[left, top, right, bottom]` pixels of `cell`-sized cells from the
	/// viewport's top-left corner: kitty's layer geometry. A size the client
	/// asked for in cells stretches the image to it (one side alone keeps
	/// the aspect ratio); otherwise it is drawn one image pixel per cell
	/// pixel.
	#[must_use]
	pub fn dest_rect(&self, cell: CellSize) -> stencil_math::Rect {
		let (cw, ch) = (cell.width as f32, cell.height as f32);
		let left = self.col as f32 * cw + self.cell_x_offset as f32;
		let top = self.row as f32 * ch + self.cell_y_offset as f32;
		let aspect = if self.src_width > 0.0 && self.src_height > 0.0 {
			self.src_width / self.src_height
		} else {
			1.0
		};
		let (right, bottom) = if self.num_rows > 0 {
			let bottom = (self.row as f32 + self.num_rows as f32) * ch;
			let right = if self.num_cols > 0 {
				(self.col as f32 + self.num_cols as f32) * cw
			} else {
				left + (bottom - top) * aspect
			};
			(right, bottom)
		} else {
			let right = if self.num_cols > 0 {
				(self.col as f32 + self.num_cols as f32) * cw
			} else {
				left + self.src_width
			};
			(right, top + (right - left) / aspect)
		};
		stencil_math::Rect::from_corners(
			stencil_math::Vec2::new(left, top),
			stencil_math::Vec2::new(right, bottom),
		)
	}

	/// The source rectangle as fractions of the image, top-left origin, the
	/// form a GPU wants.
	#[must_use]
	pub fn normalized_src_rect(&self) -> (f32, f32, f32, f32) {
		let width = if self.image_width == 0 {
			1.0
		} else {
			self.image_width as f32
		};
		let height = if self.image_height == 0 {
			1.0
		} else {
			self.image_height as f32
		};
		(
			self.src_x / width,
			self.src_y / height,
			(self.src_x + self.src_width) / width,
			(self.src_y + self.src_height) / height,
		)
	}
}

#[cfg(test)]
mod tests {
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::{placeholder::PLACEHOLDER_CHAR, *};
	use crate::cell::{Cell, Pen, Style};

	/// A screen of ten by five cells of 10x20 pixels with the cursor at home.
	fn ctx() -> Ctx {
		Ctx {
			cursor_row: 0,
			cursor_col: 0,
			rows:       5,
			cols:       10,
			cell:       CellSize::new(10, 20),
		}
	}

	/// The same screen with the cursor elsewhere.
	fn ctx_at(row: u32, col: u32) -> Ctx {
		Ctx { cursor_row: row, cursor_col: col, ..ctx() }
	}

	/// The body of an `APC G … ST` code: the parser hands us everything after
	/// the `G`, with the payload base64 encoded as the protocol requires.
	fn body(command: &str, payload: &[u8]) -> Vec<u8> {
		let mut out = command.as_bytes().to_vec();
		if !payload.is_empty() {
			out.push(b';');
			out.extend_from_slice(STANDARD.encode(payload).as_bytes());
		}
		out
	}

	/// Run one command.
	fn send(game: &mut Graphics, ctx: &Ctx, command: &str, payload: &[u8]) -> Outcome {
		game.handle_command(&body(command, payload), ctx)
	}

	/// The bytes of the reply, which must be there.
	fn reply(outcome: &Outcome) -> String {
		String::from_utf8(outcome.reply.clone().expect("a reply")).expect("ascii")
	}

	/// The pixels of an image, for comparisons.
	fn pixels(game: &Graphics, id: u32) -> Vec<u8> {
		game
			.image_by_id(id)
			.expect("the image is stored")
			.pixels
			.to_vec()
	}

	/// An RGB payload of all ones.
	fn rgb(width: u32, height: u32) -> Vec<u8> {
		vec![7; width as usize * height as usize * 3]
	}

	/// An RGBA payload of all ones.
	fn rgba(width: u32, height: u32) -> Vec<u8> {
		vec![9; width as usize * height as usize * 4]
	}

	/// Load a one cell image and display it at the given cursor position.
	fn place(game: &mut Graphics, id: u32, row: u32, col: u32, z: i32) {
		let outcome =
			send(game, &ctx_at(row, col), &format!("a=T,f=24,i={id},s=10,v=20,z={z}"), &rgb(10, 20));
		assert_eq!(reply(&outcome), format!("\u{1b}_Gi={id};OK\u{1b}\\"));
	}

	/// A placeholder cell showing the given column of an image named by an 8-bit
	/// foreground color, drawn without diacritics.
	fn placeholder(image_id: u8, marks: &str) -> (Cell, &str) {
		let pen = Pen { fg: crate::cell::Color::Indexed(image_id), ..Pen::default() };
		(Cell::text(PLACEHOLDER_CHAR, Style::new(&pen), 0), marks)
	}

	/// A row of `cells`, each with its diacritics.
	fn row(cells: &[(Cell, &str)]) -> Line {
		let mut line = Line::from_cells(cells.iter().map(|&(cell, _)| cell).collect());
		for (col, &(_, marks)) in cells.iter().enumerate() {
			line.set_extra(col, Some(marks));
		}
		line
	}

	/// Encode a PNG with the given raw image data.
	fn png(
		width: u32,
		height: u32,
		color: png::ColorType,
		depth: png::BitDepth,
		data: &[u8],
	) -> Vec<u8> {
		let mut out = Vec::new();
		let mut encoder = png::Encoder::new(&mut out, width, height);
		encoder.set_color(color);
		encoder.set_depth(depth);
		if color == png::ColorType::Indexed {
			encoder.set_palette(vec![255, 0, 0, 0, 0, 255]);
		}
		let mut writer = encoder.write_header().expect("a valid PNG header");
		writer.write_image_data(data).expect("valid PNG data");
		drop(writer);
		out
	}

	#[test]
	fn direct_rgb_and_rgba_transmissions_load_images() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=5,s=2,v=1", &[255, 0, 0, 0, 0, 255]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=5;OK\u{1b}\\");
		// Nothing is placed yet, so a renderer has nothing new to draw.
		assert!(!outcome.changed);
		let image = game.image_by_id(5).expect("the image is stored");
		assert_eq!((image.width, image.height), (2, 1));
		assert!(image.is_opaque, "RGB has no alpha channel");
		assert_eq!(image.pixels.as_slice(), &[255, 0, 0, 255, 0, 0, 255, 255]);
		assert_eq!(image.used_storage, 6);
		// RGBA keeps its alpha channel and is not opaque.
		let outcome = send(&mut game, &ctx, "a=t,f=32,i=6,s=1,v=1", &[1, 2, 3, 128]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=6;OK\u{1b}\\");
		let image = game.image_by_id(6).expect("the image is stored");
		assert!(!image.is_opaque);
		assert_eq!(image.pixels.as_slice(), &[1, 2, 3, 128]);
		assert_eq!(image.used_storage, 4);
		assert_eq!(game.used_storage(), 10);
	}

	#[test]
	fn chunked_transmissions_are_assembled_and_reply_once() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let data = rgba(2, 2);
		assert!(
			send(&mut game, &ctx, "a=t,f=32,i=1,s=2,v=2,m=1", &data[0..4])
				.reply
				.is_none()
		);
		assert!(send(&mut game, &ctx, "m=1", &data[4..8]).reply.is_none());
		assert!(send(&mut game, &ctx, "m=1", &data[8..12]).reply.is_none());
		let last = send(&mut game, &ctx, "m=0", &data[12..16]);
		assert_eq!(reply(&last), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert_eq!(pixels(&game, 1), data);
		assert_eq!(game.image_count(), 1);
	}

	#[test]
	fn a_finished_upload_is_stored_in_the_buffer_it_arrived_in() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let data = rgba(2, 2);
		send(&mut game, &ctx, "a=t,f=32,i=1,s=2,v=2,m=1", &data[0..8]);
		let buffer = game.loading.buf.as_ptr();
		send(&mut game, &ctx, "m=0", &data[8..16]);
		let image = game.image_by_id(1).expect("the image is stored");
		assert_eq!(image.pixels.as_slice(), data);
		assert_eq!(image.pixels.as_ptr(), buffer, "the pixels are not copied");
		assert_eq!(image.pixels.capacity(), data.len(), "the buffer has no slack");
	}

	#[test]
	fn chunks_decode_into_the_reserved_buffer_without_regrowing_it() {
		let mut game = Graphics::new();
		let ctx = ctx();
		// 4000 bytes: the last chunk is padded, as a client's would be.
		let data: Vec<u8> = (0..=255u8).cycle().take(4000).collect();
		let mut chunks = data.chunks(768);
		send(&mut game, &ctx, "a=t,f=32,i=1,s=40,v=25,m=1", chunks.next().unwrap());
		let buffer = game.loading.buf.as_ptr();
		assert_eq!(game.loading.buf.capacity(), data.len());
		let last = chunks.len() - 1;
		for (i, chunk) in chunks.enumerate() {
			let more = if i == last { "m=0" } else { "m=1" };
			send(&mut game, &ctx, more, chunk);
			if i != last {
				assert_eq!(game.loading.buf.as_ptr(), buffer, "chunk {i} regrew the buffer");
			}
		}
		let image = game.image_by_id(1).expect("the image is stored");
		assert_eq!(image.pixels.as_slice(), data);
		assert_eq!(image.pixels.as_ptr(), buffer, "the buffer never moved");
		assert_eq!(image.pixels.capacity(), data.len(), "the buffer never grew");
	}

	// macOS rounds a shared memory object up to whole pages.
	#[cfg(unix)]
	#[test]
	fn shared_memory_padding_is_not_part_of_the_image() {
		let mut game = Graphics::new();
		let data = rgba(2, 2);
		let mut object = data.clone();
		object.resize(data.len() + 100, 0);
		let name = format!("/stencil-pad-{}", std::process::id());
		media::write_shm(&name, &object).expect("a shared memory object");
		let outcome = send(&mut game, &ctx(), "a=t,t=s,f=32,i=1,s=2,v=2", name.as_bytes());
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert_eq!(pixels(&game, 1), data);
	}

	#[test]
	fn a_delete_aborts_an_upload_in_progress() {
		let mut game = Graphics::new();
		let ctx = ctx();
		assert!(
			send(&mut game, &ctx, "a=t,f=32,i=1,s=2,v=2,m=1", &[1, 2, 3, 4])
				.reply
				.is_none()
		);
		assert!(send(&mut game, &ctx, "m=1", &[5, 6, 7, 8]).reply.is_none());
		send(&mut game, &ctx, "a=d", &[]);
		// The interrupted upload is forgotten, a fresh one starts from scratch.
		assert!(
			send(&mut game, &ctx, "a=t,f=32,i=1,s=2,v=2,m=1", &[1, 2, 3, 4])
				.reply
				.is_none()
		);
		assert!(send(&mut game, &ctx, "m=1", &[5, 6, 7, 8]).reply.is_none());
		assert!(
			send(&mut game, &ctx, "m=1", &[9, 10, 11, 12])
				.reply
				.is_none()
		);
		let last = send(&mut game, &ctx, "m=0", &[13, 14, 15, 16]);
		assert_eq!(reply(&last), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert_eq!(pixels(&game, 1), vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
	}

	#[test]
	fn a_chunked_upload_that_stops_short_is_refused() {
		let mut game = Graphics::new();
		let ctx = ctx();
		assert!(
			send(&mut game, &ctx, "a=t,f=32,i=1,s=2,v=2,m=1", &[1, 2, 3, 4])
				.reply
				.is_none()
		);
		let outcome = send(&mut game, &ctx, "m=0", &[5, 6, 7, 8]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;ENODATA:Insufficient image data: 8 < 16\u{1b}\\");
		// The image object stays behind, empty, until the next upload trims it.
		assert_eq!(game.image_count(), 1);
		assert!(!game.image_by_id(1).unwrap().loaded);
		send(&mut game, &ctx, "a=t,f=32,i=2,s=1,v=1", &[1, 2, 3, 4]);
		assert_eq!(game.image_count(), 1);
		assert!(game.image_by_id(2).is_some());
	}

	#[test]
	fn zlib_and_png_transmissions() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let raw = rgba(4, 4);
		let deflated = miniz_oxide::deflate::compress_to_vec_zlib(&raw, 6);
		let outcome = send(&mut game, &ctx, "a=t,f=32,i=1,s=4,v=4,o=z", &deflated);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert_eq!(pixels(&game, 1), raw);
		// Chunked and compressed at the same time.
		let half = deflated.len() / 2;
		assert!(
			send(&mut game, &ctx, "a=t,f=32,i=2,s=4,v=4,o=z,m=1", &deflated[..half])
				.reply
				.is_none()
		);
		let outcome = send(&mut game, &ctx, "m=0", &deflated[half..]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=2;OK\u{1b}\\");
		assert_eq!(pixels(&game, 2), raw);
		// A compressed stream that holds less than the declared image is refused.
		let small = miniz_oxide::deflate::compress_to_vec_zlib(&rgba(2, 2), 6);
		let outcome = send(&mut game, &ctx, "a=t,f=32,i=3,s=4,v=4,o=z", &small);
		assert_eq!(
			reply(&outcome),
			"\u{1b}_Gi=3;EINVAL:Image data size post inflation does not match expected size\u{1b}\\"
		);
	}

	#[test]
	fn png_images_are_expanded_to_rgba() {
		let mut game = Graphics::new();
		let ctx = ctx();
		// RGBA stays as it is.
		let data = png(2, 1, png::ColorType::Rgba, png::BitDepth::Eight, &[1, 2, 3, 4, 5, 6, 7, 8]);
		let outcome = send(&mut game, &ctx, "a=t,f=100,i=1", &data);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert_eq!(pixels(&game, 1), vec![1, 2, 3, 4, 5, 6, 7, 8]);
		assert!(!game.image_by_id(1).unwrap().is_opaque);
		// RGB gains an opaque alpha channel.
		let data = png(2, 1, png::ColorType::Rgb, png::BitDepth::Eight, &[1, 2, 3, 4, 5, 6]);
		assert_eq!(reply(&send(&mut game, &ctx, "a=t,f=100,i=2", &data)), "\u{1b}_Gi=2;OK\u{1b}\\");
		assert_eq!(pixels(&game, 2), vec![1, 2, 3, 255, 4, 5, 6, 255]);
		// Grayscale is expanded to three equal channels.
		let data = png(2, 1, png::ColorType::Grayscale, png::BitDepth::Eight, &[9, 200]);
		assert_eq!(reply(&send(&mut game, &ctx, "a=t,f=100,i=3", &data)), "\u{1b}_Gi=3;OK\u{1b}\\");
		assert_eq!(pixels(&game, 3), vec![9, 9, 9, 255, 200, 200, 200, 255]);
		// A palette is expanded through its colors.
		let data = png(2, 1, png::ColorType::Indexed, png::BitDepth::Eight, &[0, 1]);
		assert_eq!(reply(&send(&mut game, &ctx, "a=t,f=100,i=4", &data)), "\u{1b}_Gi=4;OK\u{1b}\\");
		assert_eq!(pixels(&game, 4), vec![255, 0, 0, 255, 0, 0, 255, 255]);
		// Sixteen bit samples are stripped to the high byte.
		let data = png(1, 1, png::ColorType::Rgb, png::BitDepth::Sixteen, &[
			0xff, 0x00, 0x80, 0x00, 0x00, 0xff,
		]);
		assert_eq!(reply(&send(&mut game, &ctx, "a=t,f=100,i=5", &data)), "\u{1b}_Gi=5;OK\u{1b}\\");
		assert_eq!(pixels(&game, 5), vec![0xff, 0x80, 0x00, 255]);
	}

	#[test]
	fn broken_png_data_reports_the_kitty_error_code() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let outcome = send(&mut game, &ctx, "a=t,f=100,i=1,S=20", &[b'a'; 20]);
		assert!(reply(&outcome).starts_with("\u{1b}_Gi=1;EBADPNG:"), "{}", reply(&outcome));
		// The image object exists but has no data in it.
		assert_eq!(game.image_count(), 1);
		assert!(!game.image_by_id(1).unwrap().loaded);
	}

	#[test]
	fn files_shared_memory_and_temp_files_are_media_too() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let dir = std::env::temp_dir();
		let path = dir.join("stencil-graphics-media");
		std::fs::write(&path, rgb(2, 1)).unwrap();
		let name = path.to_str().unwrap();
		// A plain file is read and left alone.
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=1,s=2,v=1,t=f", name.as_bytes());
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert!(path.exists());
		// The size and offset keys select part of it.
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=2,s=1,v=1,t=f,S=3,O=3", name.as_bytes());
		assert_eq!(reply(&outcome), "\u{1b}_Gi=2;OK\u{1b}\\");
		assert_eq!(pixels(&game, 2), vec![7, 7, 7, 255]);
		// A temporary file carrying the marker is deleted, one without is not.
		let temp = dir.join("tty-graphics-protocol-stencil");
		std::fs::write(&temp, rgb(2, 1)).unwrap();
		let outcome =
			send(&mut game, &ctx, "a=t,f=24,i=3,s=2,v=1,t=t", temp.to_str().unwrap().as_bytes());
		assert_eq!(reply(&outcome), "\u{1b}_Gi=3;OK\u{1b}\\");
		assert!(!temp.exists(), "the temporary file must have been deleted");
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=4,s=2,v=1,t=t", name.as_bytes());
		assert_eq!(reply(&outcome), "\u{1b}_Gi=4;OK\u{1b}\\");
		assert!(path.exists());
		let _ = std::fs::remove_file(&path);
		// A file that is not there, and a name that is too long.
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=5,s=1,v=1,t=f", b"/definitely/not/here");
		assert!(
			reply(&outcome).starts_with("\u{1b}_Gi=5;EBADF:Failed to open file"),
			"{}",
			reply(&outcome)
		);
		let long = vec![b'x'; 2049];
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=6,s=1,v=1,t=f", &long);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=6;EINVAL:Filename too long\u{1b}\\");
		// A directory and a device file are refused for security.
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=7,s=1,v=1,t=f", b"/dev/null");
		assert_eq!(reply(&outcome), "\u{1b}_Gi=7;EPERM:Permission denied to read image file\u{1b}\\");
	}

	#[test]
	fn the_query_action_reports_support_without_storing_anything() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let outcome = send(&mut game, &ctx, "a=q,i=31,f=24,s=1,v=1", &[1, 2, 3]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=31;OK\u{1b}\\");
		assert_eq!(game.image_count(), 0);
		// Data that is too short is reported.
		let outcome = send(&mut game, &ctx, "a=q,i=31,f=24,s=2,v=1", &[1, 2, 3]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=31;ENODATA:Insufficient image data: 3 < 6\u{1b}\\");
		assert_eq!(game.image_count(), 0);
		// q=1 silences the success but never the failure.
		assert!(
			send(&mut game, &ctx, "a=q,i=31,f=24,s=1,v=1,q=1", &[1, 2, 3])
				.reply
				.is_none()
		);
		let outcome = send(&mut game, &ctx, "a=q,i=31,f=24,s=2,v=1,q=1", &[1, 2, 3]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=31;ENODATA:Insufficient image data: 3 < 6\u{1b}\\");
		// A query without an id cannot be answered.
		let outcome = send(&mut game, &ctx, "a=q,f=24,s=1,v=1", &[1, 2, 3]);
		assert!(outcome.reply.is_none());
		assert_eq!(outcome.error, Some(ParseError::QueryWithoutImageId));
	}

	#[test]
	fn invalid_commands_are_answered_with_kitty_error_replies() {
		let mut game = Graphics::new();
		let ctx = ctx();
		// An id and a number at the same time.
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=3,I=4,s=1,v=1", &[1, 2, 3]);
		assert_eq!(
			reply(&outcome),
			"\u{1b}_Gi=3,I=4;EINVAL:Must not specify both image id and image number\u{1b}\\"
		);
		// An unknown format.
		let outcome = send(&mut game, &ctx, "a=t,f=99,i=3,s=1,v=1", &[1, 2, 3]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=3;EINVAL:Unknown image format: 99\u{1b}\\");
		// Zero and oversized dimensions.
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=3", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=3;EINVAL:Zero width/height not allowed\u{1b}\\");
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=3,s=10001,v=1", &[1, 2, 3]);
		assert_eq!(
			reply(&outcome),
			"\u{1b}_Gi=3;EINVAL:Image too large, width or height greater than 10000\u{1b}\\"
		);
		// Too little data, then more data than the image can hold.
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=3,s=2,v=2", &[1, 2, 3]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=3;ENODATA:Insufficient image data: 3 < 12\u{1b}\\");
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=3,s=1,v=1", &[1; 14]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=3;EFBIG:Too much data\u{1b}\\");
		// A malformed control block is dropped without a reply, as kitty does.
		let outcome = game.handle_command(b"a=t,f=24,i=3,k=1", &ctx);
		assert!(outcome.reply.is_none());
		assert_eq!(outcome.error, Some(ParseError::InvalidKey(b'k')));
		assert!(!game.image_by_id(3).unwrap().loaded, "nothing was stored for it");
		// A put without an image id cannot be answered either.
		let outcome = send(&mut game, &ctx, "a=p,c=1,r=1", &[]);
		assert!(outcome.reply.is_none());
		assert_eq!(outcome.error, Some(ParseError::PutWithoutImage));
		// Every rejected upload left an image behind with no data in it.
		assert_eq!(game.image_count(), 1);
		assert!(!game.image_by_id(3).unwrap().loaded);
	}

	#[test]
	fn quoting_an_image_by_number_allocates_an_id() {
		let mut game = Graphics::new();
		let ctx = ctx();
		// The first number gets id 1, and the reply names both.
		let outcome = send(&mut game, &ctx, "a=t,f=24,I=7,s=1,v=1", &[1, 2, 3]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1,I=7;OK\u{1b}\\");
		// A second image with the same number is a new image.
		let outcome = send(&mut game, &ctx, "a=t,f=24,I=7,s=1,v=1", &[4, 5, 6]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=2,I=7;OK\u{1b}\\");
		assert_eq!(game.image_count(), 2);
		// A placement can name the image by number too.
		let outcome = send(&mut game, &ctx, "a=p,I=7,c=1,r=1", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=2,I=7;OK\u{1b}\\");
		// Deleting by number hits the newest image only.
		send(&mut game, &ctx, "a=d,d=N,I=7", &[]);
		assert_eq!(game.image_count(), 1);
		assert_eq!(pixels(&game, 1), vec![1, 2, 3, 255]);
		let outcome = send(&mut game, &ctx, "a=p,I=7", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1,I=7;OK\u{1b}\\");
	}

	#[test]
	fn placements_report_their_position_size_and_cursor_movement() {
		let mut game = Graphics::new();
		let ctx = ctx();
		// A ten by twenty pixel image covers one cell here.
		let outcome = send(&mut game, &ctx, "a=T,f=24,i=1,s=10,v=20", &rgb(10, 20));
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert_eq!((outcome.cursor_dx, outcome.cursor_dy), (1, 0));
		let views = game.visible_placements();
		assert_eq!(views.len(), 1);
		assert_eq!((views[0].row, views[0].col), (0, 0));
		assert_eq!((views[0].cols, views[0].rows), (1, 1));
		assert_eq!(views[0].normalized_src_rect(), (0.0, 0.0, 1.0, 1.0));
		assert_eq!(views[0].image_id, 1);
		// Asking for three columns and two rows moves the cursor past them.
		let outcome = send(&mut game, &ctx_at(1, 2), "a=p,i=1,c=3,r=2", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert_eq!((outcome.cursor_dx, outcome.cursor_dy), (3, 1));
		// C=1 leaves the cursor where it is.
		let outcome = send(&mut game, &ctx, "a=p,i=1,c=3,r=2,C=1", &[]);
		assert!(!outcome.cursor_moved());
		// A source rectangle and the pixel offset inside the cell.
		let outcome = send(&mut game, &ctx, "a=p,i=1,x=2,y=1,w=3,h=5,X=4,Y=5", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		let view = game.visible_placements().pop().expect("a placement");
		assert_eq!((view.src_x, view.src_y, view.src_width, view.src_height), (2.0, 1.0, 3.0, 5.0));
		assert_eq!((view.cell_x_offset, view.cell_y_offset), (4, 5));
		let normalized = view.normalized_src_rect();
		assert!(
			(normalized.0 - 0.2).abs() < 1e-6 && (normalized.3 - 0.3).abs() < 1e-6,
			"{normalized:?}"
		);
	}

	#[test]
	fn a_huge_size_at_a_huge_offset_can_be_drawn() {
		let mut game = Graphics::new();
		send(&mut game, &ctx(), "a=T,f=24,i=1,p=1,s=1,v=1", &rgb(1, 1));
		let relative = "a=p,i=1,p=2,P=1,Q=1,H=1073741824,V=1073741824,c=4294967295,r=4294967295";
		send(&mut game, &ctx(), relative, b"");
		let views = game.visible_placements();
		let view = views
			.iter()
			.find(|v| v.placement_id == 2)
			.expect("a placement");
		assert_eq!((view.row, view.col), (1 << 30, 1 << 30));
		let rect = view.dest_rect(ctx().cell);
		assert!(rect.w > 0.0 && rect.h > 0.0);
	}

	#[test]
	fn a_restored_placement_has_a_bounded_size() {
		let mut game = Graphics::new();
		send(&mut game, &ctx(), "a=T,f=24,i=1,s=1,v=1,c=1,r=1", &rgb(1, 1));
		let mut saved = game.save_snapshot().expect("a snapshot");
		// What a version without the bound saved for `c=4294967295,r=2147483648`.
		let placement = &mut saved.images[0].placements[0];
		(placement.num_cols, placement.effective_num_cols) = (u32::MAX, u32::MAX);
		(placement.num_rows, placement.effective_num_rows) = (1 << 31, 1 << 31);
		let mut restored = Graphics::new();
		assert!(restored.restore_snapshot(saved));
		let view = restored.visible_placements().pop().expect("a placement");
		let max = placement::MAX_CELLS;
		assert_eq!((view.num_cols, view.num_rows, view.cols, view.rows), (max, max, max, max));
	}

	#[test]
	fn dest_rect_stretches_only_to_the_cells_asked_for() {
		let mut game = Graphics::new();
		// A 40x20 image on 10x20 cells, placed at row 1, column 2 with a
		// 3x4 pixel offset inside the cell.
		send(&mut game, &ctx(), "a=t,f=24,i=1,s=40,v=20", &rgb(40, 20));
		let at = ctx_at(1, 2);
		send(&mut game, &at, "a=p,i=1,p=1,X=3,Y=4", &[]);
		send(&mut game, &at, "a=p,i=1,p=2,X=3,Y=4,c=6", &[]);
		send(&mut game, &at, "a=p,i=1,p=3,X=3,Y=4,r=2", &[]);
		send(&mut game, &at, "a=p,i=1,p=4,X=3,Y=4,c=3,r=1", &[]);
		let cell = CellSize::new(10, 20);
		let mut rect = |p: u32| {
			game
				.visible_placements()
				.into_iter()
				.find(|v| v.placement_id == p)
				.expect("the placement")
				.dest_rect(cell)
		};
		// No size: one image pixel per cell pixel.
		assert_eq!(rect(1), stencil_math::Rect::new(23.0, 24.0, 40.0, 20.0));
		// Columns alone: up to the last column, the height kept in ratio.
		assert_eq!(rect(2), stencil_math::Rect::new(23.0, 24.0, 57.0, 28.5));
		// Rows alone: down to the last row, the width kept in ratio.
		assert_eq!(rect(3), stencil_math::Rect::new(23.0, 24.0, 72.0, 36.0));
		// Both: stretched to the cells whatever the ratio.
		assert_eq!(rect(4), stencil_math::Rect::new(23.0, 24.0, 27.0, 16.0));
	}

	#[test]
	fn a_placement_replaces_the_one_with_the_same_placement_id() {
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 0);
		send(&mut game, &ctx_at(2, 3), "a=p,i=1,p=9,c=1,r=1", &[]);
		assert_eq!(game.visible_placements().len(), 2);
		let outcome = send(&mut game, &ctx_at(4, 0), "a=p,i=1,p=9,c=1,r=1", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1,p=9;OK\u{1b}\\");
		let views = game.visible_placements();
		assert_eq!(views.len(), 2, "the placement was moved, not duplicated");
		let moved = views
			.iter()
			.find(|v| v.placement_id == 9)
			.expect("the placement");
		assert_eq!((moved.row, moved.col), (4, 0));
	}

	#[test]
	fn deleting_placements_by_every_specifier() {
		// d=a and d=A remove the placements, the capital one frees the data too.
		let mut game = Graphics::new();
		let ctx = ctx();
		place(&mut game, 1, 0, 0, 0);
		place(&mut game, 2, 2, 3, -1);
		assert_eq!(game.visible_placements().len(), 2);
		send(&mut game, &ctx, "a=d", &[]);
		assert!(game.visible_placements().is_empty());
		assert_eq!(game.image_count(), 2, "the data survives a lowercase delete");
		send(&mut game, &ctx, "a=d,d=A", &[]);
		assert_eq!(game.image_count(), 0);

		// d=a also leaves images with no id alone when they still have a
		// placement in scrollback.
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 0);
		game.scroll(&Scroll { amount: -1, limit: -100, margins: None }, ctx.cell);
		send(&mut game, &ctx, "a=d", &[]);
		assert_eq!(game.visible_placements().len(), 1, "the placement in scrollback stays");
		assert_eq!(game.visible_placements()[0].row, -1);

		// d=i with an id, and d=i with a placement id.
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 0);
		send(&mut game, &ctx_at(2, 0), "a=p,i=1,p=5,c=1,r=1", &[]);
		assert_eq!(game.visible_placements().len(), 2);
		send(&mut game, &ctx, "a=d,d=i,i=1,p=5", &[]);
		assert_eq!(game.visible_placements().len(), 1);
		assert_eq!(game.image_count(), 1);
		send(&mut game, &ctx, "a=d,d=I,i=1", &[]);
		assert_eq!(game.image_count(), 0);

		// d=n and d=N work on the image number.
		let mut game = Graphics::new();
		let outcome = send(&mut game, &ctx, "a=T,f=24,I=4,s=10,v=20", &rgb(10, 20));
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1,I=4;OK\u{1b}\\");
		send(&mut game, &ctx, "a=d,d=n,I=4", &[]);
		assert_eq!(game.visible_placements().len(), 0);
		assert_eq!(game.image_count(), 1);
		send(&mut game, &ctx, "a=d,d=N,I=4", &[]);
		assert_eq!(game.image_count(), 0);

		// d=c and d=C use the cursor cell.
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 0);
		place(&mut game, 2, 2, 0, 0);
		send(&mut game, &ctx_at(0, 5), "a=d,d=c", &[]);
		assert_eq!(game.visible_placements().len(), 2, "nothing is at that cell");
		send(&mut game, &ctx_at(2, 0), "a=d,d=C", &[]);
		assert_eq!(game.visible_placements().len(), 1);
		assert_eq!(game.image_count(), 1, "the capital specifier frees the image");

		// d=p and d=P use a cell given by x and y.
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 0);
		place(&mut game, 2, 1, 2, 0);
		send(&mut game, &ctx, "a=d,d=p,x=3,y=2", &[]);
		assert_eq!(game.visible_placements().len(), 1);
		assert_eq!(game.image_count(), 2);
		send(&mut game, &ctx, "a=d,d=P,x=1,y=1", &[]);
		assert_eq!(game.visible_placements().len(), 0);
		assert_eq!(game.image_count(), 1);

		// d=q and d=Q additionally match the z-index.
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 0);
		place(&mut game, 2, 0, 0, -1);
		send(&mut game, &ctx, "a=d,d=q,x=1,y=1,z=0", &[]);
		assert_eq!(game.visible_placements().len(), 1);
		assert_eq!(game.visible_placements()[0].z_index, -1);
		send(&mut game, &ctx, "a=d,d=Q,x=1,y=1,z=-1", &[]);
		assert_eq!(game.visible_placements().len(), 0);

		// d=x, d=y and d=z match a column, a row and a z-index.
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 0);
		place(&mut game, 2, 1, 3, 7);
		send(&mut game, &ctx, "a=d,d=x,x=2", &[]);
		assert_eq!(game.visible_placements().len(), 2, "no placement covers column 2");
		send(&mut game, &ctx, "a=d,d=X,x=4", &[]);
		assert_eq!(game.visible_placements().len(), 1);
		send(&mut game, &ctx, "a=d,d=Y,y=1", &[]);
		assert_eq!(game.visible_placements().len(), 0);
		let mut game = Graphics::new();
		place(&mut game, 1, 0, 0, 3);
		place(&mut game, 2, 0, 0, 4);
		send(&mut game, &ctx, "a=d,d=Z,z=3", &[]);
		assert_eq!(game.visible_placements().len(), 1);
		assert_eq!(game.visible_placements()[0].z_index, 4);
	}

	#[test]
	fn deleting_a_range_of_image_ids() {
		let mut game = Graphics::new();
		let ctx = ctx();
		place(&mut game, 1, 0, 0, 0);
		place(&mut game, 2, 1, 0, 0);
		place(&mut game, 3, 2, 0, 0);
		// Everything up to and including id 2 loses its data.
		send(&mut game, &ctx, "a=d,d=R,x=1,y=2", &[]);
		assert_eq!(game.image_count(), 1);
		assert!(game.image_by_id(3).is_some());
		// The lowercase form only removes the placements.
		send(&mut game, &ctx, "a=d,d=r,x=3,y=3", &[]);
		assert_eq!(game.image_count(), 1);
		assert!(game.visible_placements().is_empty());
		send(&mut game, &ctx, "a=d,d=I,i=3", &[]);
		assert_eq!(game.image_count(), 0);
	}

	#[test]
	fn deleting_an_image_without_placements_frees_it_at_once() {
		let mut game = Graphics::new();
		let ctx = ctx();
		send(&mut game, &ctx, "a=t,f=24,i=1,s=10,v=20", &rgb(10, 20));
		assert_eq!(game.image_count(), 1);
		send(&mut game, &ctx, "a=d,d=I,i=1", &[]);
		assert_eq!(game.image_count(), 0);
		// The same for a range and for an image number.
		send(&mut game, &ctx, "a=t,f=24,i=5,s=10,v=20", &rgb(10, 20));
		send(&mut game, &ctx, "a=d,d=R,x=5,y=9", &[]);
		assert_eq!(game.image_count(), 0);
		send(&mut game, &ctx, "a=t,f=24,I=6,s=10,v=20", &rgb(10, 20));
		send(&mut game, &ctx, "a=d,d=N,I=6", &[]);
		assert_eq!(game.image_count(), 0);
	}

	#[test]
	fn frame_deletion_is_accepted_and_changes_nothing() {
		let mut game = Graphics::new();
		let ctx = ctx();
		place(&mut game, 1, 0, 0, 0);
		let generation = game.generation();
		let outcome = send(&mut game, &ctx, "a=d,d=f,i=1", &[]);
		assert!(outcome.reply.is_none());
		assert_eq!(game.generation(), generation);
		assert_eq!(game.visible_placements().len(), 1);
	}

	#[test]
	fn scrolling_moves_placements_and_drops_them_at_the_limit() {
		let mut game = Graphics::new();
		let ctx = ctx();
		place(&mut game, 1, 0, 0, 0);
		game.scroll(&Scroll { amount: -1, limit: -100, margins: None }, ctx.cell);
		assert_eq!(game.visible_placements()[0].row, -1);
		// The image has an id, so its data stays even when it scrolls away.
		game.scroll(&Scroll { amount: -101, limit: -100, margins: None }, ctx.cell);
		assert!(game.visible_placements().is_empty());
		assert_eq!(game.image_count(), 1);
		// An image without an id goes with its last placement.
		let mut game = Graphics::new();
		send(&mut game, &ctx, "a=T,f=24,s=10,v=20", &rgb(10, 20));
		assert_eq!(game.image_count(), 1);
		game.scroll(&Scroll { amount: -101, limit: -100, margins: None }, ctx.cell);
		assert_eq!(game.image_count(), 0);
	}

	#[test]
	fn margins_keep_placements_outside_the_region_in_place() {
		let mut game = Graphics::new();
		let ctx = Ctx { rows: 5, cols: 10, cell: CellSize::new(10, 20), ..ctx() };
		place(&mut game, 1, 0, 0, 0);
		place(&mut game, 2, 4, 0, 0);
		// Scroll the region of rows 1..=3 only.
		game.scroll(&Scroll { amount: -1, limit: -100, margins: Some((1, 3)) }, ctx.cell);
		let views = game.visible_placements();
		assert_eq!(views.len(), 2);
		assert_eq!(views.iter().map(|v| v.row).collect::<Vec<_>>(), vec![0, 4]);
	}

	#[test]
	fn a_placement_is_clipped_when_it_scrolls_against_a_margin() {
		let cell = CellSize::new(10, 20);
		let mut game = Graphics::new();
		let ctx = Ctx { rows: 5, cols: 10, cell, ..ctx() };
		// A ten by forty pixel image covering one column and two rows.
		let outcome = send(&mut game, &ctx, "a=T,f=24,i=1,s=10,v=40,c=1", &rgb(10, 40));
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		let view = game.visible_placements().pop().expect("a placement");
		assert_eq!((view.rows, view.normalized_src_rect()), (2, (0.0, 0.0, 1.0, 1.0)));
		// Moving up by one row clips the top row away.
		game.scroll(&Scroll { amount: -1, limit: -100, margins: Some((0, 3)) }, cell);
		let view = game
			.visible_placements()
			.pop()
			.expect("the clipped placement");
		assert_eq!((view.row, view.rows), (0, 1));
		assert_eq!(view.normalized_src_rect(), (0.0, 0.5, 1.0, 1.0));
		// Moving up again leaves nothing of it.
		game.scroll(&Scroll { amount: -1, limit: -100, margins: Some((0, 3)) }, cell);
		assert!(game.visible_placements().is_empty());
		// The same at the bottom margin: an image on rows 1 and 2 of a region
		// that ends at row 2 loses its last row when it is pushed down.
		let mut game = Graphics::new();
		send(&mut game, &ctx_at(1, 0), "a=T,f=24,i=1,s=10,v=40,c=1", &rgb(10, 40));
		game.scroll(&Scroll { amount: 1, limit: -100, margins: Some((0, 2)) }, cell);
		let view = game
			.visible_placements()
			.pop()
			.expect("the clipped placement");
		assert_eq!((view.row, view.rows), (2, 1));
		assert_eq!(view.normalized_src_rect(), (0.0, 0.0, 1.0, 0.5));
	}

	#[test]
	fn clearing_keeps_or_drops_placements_in_scrollback() {
		let mut game = Graphics::new();
		let ctx = ctx();
		place(&mut game, 1, 0, 0, 0);
		game.scroll(&Scroll { amount: -1, limit: -100, margins: None }, ctx.cell);
		place(&mut game, 2, 0, 0, 0);
		assert_eq!(game.visible_placements().len(), 2);
		// A soft clear keeps what is in scrollback.
		game.clear(false);
		let views = game.visible_placements();
		assert_eq!(views.len(), 1);
		assert_eq!(views[0].row, -1);
		assert_eq!(game.image_count(), 1);
		// A hard clear takes everything.
		place(&mut game, 3, 1, 1, 0);
		game.clear(true);
		assert!(game.visible_placements().is_empty());
		assert_eq!(game.image_count(), 0);
	}

	#[test]
	fn cleared_frame_chunks_inherit_quiet_unless_overridden() {
		let mut game = Graphics::new();
		let ctx = ctx();
		send(&mut game, &ctx, "a=t,i=2,s=1,v=1", &rgba(1, 1));
		send(&mut game, &ctx, "a=f,i=2,s=1,v=1,m=1,q=2", &[]);
		game.clear(false);

		assert!(send(&mut game, &ctx, "m=1", &[1, 2]).reply.is_none());
		let last = send(&mut game, &ctx, "m=0,q=1", &[3, 4]);
		assert!(reply(&last).starts_with("\u{1b}_Gi=2,r=2;ENOENT:"));
	}

	#[test]
	fn clearing_aborts_in_progress_chunked_uploads() {
		let mut game = Graphics::new();
		let ctx = ctx();

		// Start a chunked root transmit without placing the image, clear the
		// screen, and send a trailing continuation chunk: preserve the EILSEQ
		// error for the original image ID and leave no empty image behind.
		let _ = send(&mut game, &ctx, "a=t,f=32,i=1,s=1,v=1,m=1", &[]);
		assert!(game.loading.loading_for.is_some());
		assert_eq!(game.image_count(), 1);

		game.clear(false);
		assert!(game.loading.loading_for.is_none());
		assert_eq!(game.image_count(), 0);

		let trailing = send(&mut game, &ctx, "m=0", &[0, 0, 0, 255]);
		assert!(reply(&trailing).starts_with("\u{1b}_Gi=1;EILSEQ:"));
		assert!(game.loading.loading_for.is_none());
		assert_eq!(game.image_count(), 0);

		// Start another chunked transmit, clear, and send a=f with no id/number
		// (ignored cleanly) and with the dropped id (ENOENT).
		let _ = send(&mut game, &ctx, "a=t,f=32,i=1,s=1,v=1,m=1", &[]);
		game.clear(false);
		let no_id = send(&mut game, &ctx, "a=f", &[]);
		assert!(no_id.reply.is_none());
		assert_eq!(game.image_count(), 0);

		let missing = send(&mut game, &ctx, "a=f,i=1", &[]);
		assert!(reply(&missing).starts_with("\u{1b}_Gi=1;ENOENT:"));
		assert_eq!(game.image_count(), 0);

		// Start a chunked animation frame upload on an unplaced image, then clear
		// and continue: reject with ENOENT and leave no empty image behind.
		let ok = send(&mut game, &ctx, "a=t,f=32,i=2,s=1,v=1", &[0, 0, 0, 255]);
		assert_eq!(reply(&ok), "\u{1b}_Gi=2;OK\u{1b}\\");
		let _ = send(&mut game, &ctx, "a=f,i=2,s=1,v=1,m=1", &[]);
		assert!(game.loading.loading_for.is_some());

		game.clear(false);
		assert!(game.loading.loading_for.is_none());
		assert_eq!(game.image_count(), 0);

		let cont = send(&mut game, &ctx, "m=0", &[0, 0, 0, 255]);
		assert!(game.loading.loading_for.is_none());
		assert_eq!(game.image_count(), 0);
		assert!(reply(&cont).starts_with("\u{1b}_Gi=2,r=2;ENOENT:"));

		// End-to-end through Screen::feed with ED 2, ED 3, and RIS.
		for reset in [b"\x1b[2J".as_slice(), b"\x1b[3J".as_slice(), b"\x1bc".as_slice()] {
			let mut screen = crate::Screen::new(80, 24);
			screen.feed(b"\x1b_Ga=t,f=32,i=1,s=1,v=1,m=1;\x1b\\");
			screen.feed(reset);
			let _ = screen.take_replies();
			screen.feed(b"\x1b_Ga=f;\x1b\\");
			assert!(screen.take_replies().is_empty());
			screen.feed(b"\x1b_Ga=f,i=1;\x1b\\");
			let replies = screen.take_replies();
			assert!(
				std::str::from_utf8(&replies)
					.unwrap_or("")
					.starts_with("\u{1b}_Gi=1;ENOENT:")
			);
		}
	}

	#[test]
	fn resizing_shifts_placements_and_rescaling_recomputes_cells() {
		let mut game = Graphics::new();
		place(&mut game, 1, 3, 0, 0);
		// Losing two rows of content moves the placement up with the text.
		game.resize(10, 10, 5, 3);
		assert_eq!(game.visible_placements()[0].row, 1);
		// A wider screen does not shift anything.
		game.resize(10, 20, 5, 3);
		assert_eq!(game.visible_placements()[0].row, 1);
		// Doubling the cell width halves what one cell can hold.
		game.rescale(CellSize::new(20, 20));
		assert_eq!(game.visible_placements()[0].cols, 1);
		game.rescale(CellSize::new(5, 20));
		assert_eq!(game.visible_placements()[0].cols, 2);
	}

	#[test]
	fn the_storage_quota_evicts_the_least_useful_image() {
		let mut game = Graphics::new();
		let ctx = ctx();
		game.set_storage_limit(72);
		// Two 4x3 RGB images of 36 bytes each fill the quota.
		for id in 1..=2 {
			let outcome = send(&mut game, &ctx, &format!("a=T,f=24,i={id},s=4,v=3"), &rgb(4, 3));
			assert_eq!(reply(&outcome), format!("\u{1b}_Gi={id};OK\u{1b}\\"));
		}
		assert_eq!(game.used_storage(), 72);
		assert_eq!(game.image_count(), 2);
		// A third one pushes the oldest out.
		let outcome = send(&mut game, &ctx, "a=T,f=24,i=3,s=4,v=3", &rgb(4, 3));
		assert_eq!(reply(&outcome), "\u{1b}_Gi=3;OK\u{1b}\\");
		assert_eq!(game.image_count(), 2);
		assert!(game.image_by_id(1).is_none(), "the oldest image goes first");
		assert!(game.image_by_id(2).is_some());
		assert!(game.image_by_id(3).is_some());
		assert_eq!(game.used_storage(), 72);
		assert_eq!(game.visible_placements().len(), 2);
	}

	#[test]
	fn transient_images_are_evicted_before_older_permanent_ones() {
		let mut game = Graphics::new();
		let ctx = ctx();
		game.set_storage_limit(72);
		send(&mut game, &ctx, "a=T,f=24,i=1,s=4,v=3", &rgb(4, 3));
		send(&mut game, &ctx, "a=T,f=24,i=2,N=1,s=4,v=3", &rgb(4, 3));
		assert_eq!(game.image_count(), 2);
		send(&mut game, &ctx, "a=T,f=24,i=3,s=4,v=3", &rgb(4, 3));
		assert_eq!(game.image_count(), 2);
		assert!(game.image_by_id(1).is_some(), "the older permanent image survives");
		assert!(game.image_by_id(2).is_none(), "the newer transient image goes first");
		assert!(game.image_by_id(3).is_some());
	}

	#[test]
	fn re_transmitting_an_id_replaces_the_image_and_its_placements() {
		let mut game = Graphics::new();
		let ctx = ctx();
		place(&mut game, 1, 0, 0, 0);
		let outcome = send(&mut game, &ctx, "a=t,f=24,i=1,s=1,v=1", &[1, 2, 3]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1;OK\u{1b}\\");
		assert!(game.visible_placements().is_empty(), "the placements are gone");
		assert_eq!(game.image_count(), 1);
		assert_eq!(pixels(&game, 1), vec![1, 2, 3, 255]);
		assert_eq!(game.used_storage(), 3);
	}

	#[test]
	fn a_huge_virtual_placement_maps_the_first_cell_to_the_image() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let keys = "a=T,U=1,q=2,i=42,c=2147483649,r=2147483649,s=1,v=2,f=24";
		send(&mut game, &ctx, keys, &rgb(1, 2));
		let cells = [placeholder(42, "\u{305}\u{305}")];
		assert!(game.update_row_placeholders(0, &row(&cells), ctx.cell));
		let view = game.visible_placements().pop().expect("a cell image");
		let fraction = 1.0 / (1_u32 << 30) as f32;
		assert_eq!(view.normalized_src_rect(), (0.0, 0.0, fraction, fraction));
	}

	#[test]
	fn unicode_placeholders_become_cell_images() {
		let mut game = Graphics::new();
		let ctx = ctx();
		// A twenty by twenty pixel image with a virtual four by two placement.
		let outcome = send(&mut game, &ctx, "a=T,U=1,q=2,i=42,c=4,r=2,s=20,f=24,v=20", &rgb(20, 20));
		assert!(outcome.reply.is_none(), "q=2 silences the reply");
		assert!(outcome.placeholders_changed);
		assert!(game.visible_placements().is_empty(), "virtual placements are invisible");
		// Two placeholder cells that show the first two columns of the first row.
		let cells = [placeholder(42, "\u{305}\u{305}"), placeholder(42, "\u{305}\u{30d}")];
		assert!(game.update_row_placeholders(0, &row(&cells), ctx.cell));
		let views = game.visible_placements();
		assert_eq!(views.len(), 1);
		assert!(views[0].is_cell_image);
		assert_eq!((views[0].row, views[0].col, views[0].cols, views[0].rows), (0, 0, 2, 1));
		assert_eq!(views[0].z_index, -1, "text is drawn on top of a placeholder");
		assert_eq!(views[0].normalized_src_rect(), (0.0, 0.0, 0.5, 0.5));
		// A row diacritic on the second line shows the second row of the box.
		let cells = [placeholder(42, "\u{30d}\u{305}"), placeholder(42, "\u{30d}\u{30d}")];
		assert!(game.update_row_placeholders(1, &row(&cells), ctx.cell));
		let views = game.visible_placements();
		assert_eq!(views.len(), 2);
		let second = views.iter().find(|v| v.row == 1).expect("the second row");
		assert_eq!(second.normalized_src_rect(), (0.0, 0.5, 0.5, 1.0));
		// Erasing the placeholders takes the cell images away.
		assert!(!game.update_row_placeholders(0, &Line::default(), ctx.cell));
		assert_eq!(game.visible_placements().len(), 1);
		// The image itself is still stored, only its cell images are gone.
		assert_eq!(game.image_count(), 1);
	}

	#[test]
	fn placeholders_name_the_image_with_the_high_byte_diacritic() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let image_id = (2 << 24) + 42;
		let outcome = send(
			&mut game,
			&ctx,
			&format!("a=T,U=1,q=2,i={image_id},c=2,r=2,s=20,f=24,v=20"),
			&rgb(20, 20),
		);
		assert!(outcome.reply.is_none());
		// The third diacritic carries the most significant byte (2, plus one).
		let cells =
			[placeholder(42, "\u{305}\u{305}\u{30e}"), placeholder(42, "\u{305}\u{30d}\u{30e}")];
		assert!(game.update_row_placeholders(0, &row(&cells), ctx.cell));
		assert_eq!(game.visible_placements().len(), 1);
	}

	#[test]
	fn placeholders_without_a_matching_image_draw_nothing() {
		let mut game = Graphics::new();
		let ctx = ctx();
		assert!(game.update_row_placeholders(0, &row(&[placeholder(9, "\u{305}\u{305}")]), ctx.cell));
		assert!(game.visible_placements().is_empty());
		assert_eq!(game.image_count(), 0);
	}

	#[test]
	fn relative_placements_follow_their_parent() {
		let mut game = Graphics::new();
		let ctx = ctx();
		// Place image 1 at (1, 0) with placement id 1.
		let outcome = send(&mut game, &ctx_at(1, 0), "a=T,f=24,i=1,p=1,s=10,v=20", &rgb(10, 20));
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1,p=1;OK\u{1b}\\");
		// A child three columns right and two rows down of it.
		let outcome = send(&mut game, &ctx, "a=p,i=1,p=2,P=1,Q=1,H=3,V=2,c=1,r=1", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1,p=2;OK\u{1b}\\");
		assert!(!outcome.cursor_moved(), "a relative placement never moves the cursor");
		let views = game.visible_placements();
		assert_eq!(views.len(), 2);
		let child = views
			.iter()
			.find(|v| v.placement_id == 2)
			.expect("the child");
		assert_eq!((child.row, child.col), (3, 3));
		// The parent's first placement is used when no placement id is given.
		let outcome = send(&mut game, &ctx, "a=p,i=1,p=3,P=1,V=1,c=1,r=1", &[]);
		assert_eq!(reply(&outcome), "\u{1b}_Gi=1,p=3;OK\u{1b}\\");
		let child = game
			.visible_placements()
			.into_iter()
			.find(|v| v.placement_id == 3)
			.expect("the child");
		assert_eq!((child.row, child.col), (2, 0));
		// A parent that does not exist is refused.
		let outcome = send(&mut game, &ctx, "a=p,i=1,p=4,P=99,c=1,r=1", &[]);
		assert_eq!(
			reply(&outcome),
			"\u{1b}_Gi=1,p=4;ENOPARENT:Put command refers to a parent image with id: 99 that does \
			 not exist\u{1b}\\"
		);
		let outcome = send(&mut game, &ctx, "a=p,i=1,p=4,P=1,Q=99,c=1,r=1", &[]);
		assert_eq!(
			reply(&outcome),
			"\u{1b}_Gi=1,p=4;ENOPARENT:Put command refers to a parent image placement with id: 1 and \
			 placement id: 99 that does not exist\u{1b}\\"
		);
		// A placement cannot be its own parent.
		let outcome = send(&mut game, &ctx, "a=p,i=1,p=1,P=1,Q=1,c=1,r=1", &[]);
		assert_eq!(
			reply(&outcome),
			"\u{1b}_Gi=1,p=1;EINVAL:Put command refers to itself as its own parent\u{1b}\\"
		);
		// A parent that has no placement cannot be one either.
		send(&mut game, &ctx, "a=t,f=24,i=8,s=10,v=20", &rgb(10, 20));
		let outcome = send(&mut game, &ctx, "a=p,i=1,p=4,P=8,c=1,r=1", &[]);
		assert_eq!(
			reply(&outcome),
			"\u{1b}_Gi=1,p=4;ENOPARENT:Put command refers to a parent image with id: 8 that has no \
			 placements\u{1b}\\"
		);
	}

	#[test]
	fn cycles_and_too_deep_chains_are_refused() {
		let mut game = Graphics::new();
		let ctx = ctx();
		send(&mut game, &ctx, "a=T,f=24,i=1,p=1,s=10,v=20", &rgb(10, 20));
		send(&mut game, &ctx, "a=p,i=1,p=2,P=1,Q=1,c=1,r=1", &[]);
		// Placement 1 cannot become a child of its own child.
		let outcome = send(&mut game, &ctx, "a=p,i=1,p=1,P=1,Q=2,c=1,r=1", &[]);
		assert!(
			reply(&outcome).contains(";ECYCLE:This parent reference creates a cycle"),
			"{}",
			reply(&outcome)
		);
		// Chains of up to eight parents are allowed, the ninth is not.
		let mut last = 2;
		for id in 3..=10 {
			let outcome =
				send(&mut game, &ctx, &format!("a=p,i=1,p={id},P=1,Q={last},H=1,c=1,r=1"), &[]);
			let text = reply(&outcome);
			if id < 10 {
				assert_eq!(text, format!("\u{1b}_Gi=1,p={id};OK\u{1b}\\"), "{text}");
			} else {
				assert_eq!(
					text,
					format!("\u{1b}_Gi=1,p={id};ETOODEEP:Too many levels of parent references\u{1b}\\")
				);
			}
			last = id;
		}
	}

	#[test]
	fn deleting_a_parent_takes_its_children_with_it() {
		let mut game = Graphics::new();
		let ctx = ctx();
		send(&mut game, &ctx, "a=T,f=24,i=1,p=1,s=10,v=20", &rgb(10, 20));
		send(&mut game, &ctx, "a=T,f=24,i=2,p=2,s=10,v=20", &rgb(10, 20));
		send(&mut game, &ctx, "a=p,i=1,p=3,P=2,Q=2,V=1,c=1,r=1", &[]);
		send(&mut game, &ctx, "a=p,i=1,p=4,P=1,Q=3,V=1,c=1,r=1", &[]);
		assert_eq!(game.visible_placements().len(), 4);
		send(&mut game, &ctx, "a=d,d=i,i=2,p=2", &[]);
		// The child of the deleted placement and the grandchild go with it; the
		// lowercase specifier keeps both images and their other placements.
		assert_eq!(game.visible_placements().len(), 1);
		assert_eq!(game.image_count(), 2);
	}

	#[test]
	fn the_generation_counter_tracks_changes() {
		let mut game = Graphics::new();
		let ctx = ctx();
		let start = game.generation();
		place(&mut game, 1, 0, 0, 0);
		let after = game.generation();
		assert!(after > start);
		// Reading the placements of an unchanged screen does not count as a
		// change.
		game.visible_placements();
		assert_eq!(game.generation(), after);
		// Neither does a malformed command.
		game.handle_command(b"nonsense", &ctx);
		assert_eq!(game.generation(), after);
		send(&mut game, &ctx, "a=d,d=A", &[]);
		assert!(game.generation() > after);
	}

	#[test]
	fn placements_are_sorted_the_way_they_stack() {
		let mut game = Graphics::new();
		place(&mut game, 3, 0, 0, 5);
		place(&mut game, 2, 0, 0, -1);
		place(&mut game, 1, 0, 0, 5);
		let views = game.visible_placements();
		let order: Vec<(i32, u32)> = views.iter().map(|v| (v.z_index, v.image_id)).collect();
		// Images with the same z-index stack in the order they were created.
		assert_eq!(order, vec![(-1, 2), (5, 3), (5, 1)]);
	}

	#[test]
	fn cell_images_are_dropped_before_a_row_is_rescanned() {
		let mut game = Graphics::new();
		let ctx = ctx();
		send(&mut game, &ctx, "a=T,U=1,q=2,i=42,c=4,r=2,s=20,f=24,v=20", &rgb(20, 20));
		let cells = [placeholder(42, "\u{305}\u{305}"), placeholder(42, "\u{305}\u{30d}")];
		game.update_row_placeholders(0, &row(&cells), ctx.cell);
		game.update_row_placeholders(1, &row(&cells), ctx.cell);
		assert_eq!(game.visible_placements().len(), 2);
		// Removing one row leaves the other one alone.
		game.remove_cell_images(0, 0);
		let views = game.visible_placements();
		assert_eq!(views.len(), 1);
		assert_eq!(views[0].row, 1);
		game.remove_all_cell_images();
		assert!(game.visible_placements().is_empty());
		// The virtual placement survives all of that.
		assert_eq!(game.image_count(), 1);
	}

	#[test]
	fn frame_upload_interrupted_by_transmit_does_not_hang_animation() {
		// Exact Screen-level repro from #1091: must not hang in
		// `graphics_animate`.
		let mut screen = crate::Screen::new(80, 24);
		screen.feed(
			concat!(
				"\x1b_Ga=T,i=1,f=32,s=1,v=1;AAAAAA==\x1b\\",
				"\x1b_Ga=f,i=1,f=32,s=1,v=1,z=-1;AAAAAA==\x1b\\",
				"\x1b_Ga=a,i=1,r=1,z=100,s=3\x1b\\",
				"\x1b_Ga=f,i=1,f=32,s=1,v=1,m=1;AAA=\x1b\\",
				"\x1b_Ga=t,m=0;AAA=\x1b\\",
			)
			.as_bytes(),
		);
		let _ = screen.graphics_animate(1000.0);

		// Verify Graphics invariants directly: root_frame.gap,
		// animation_duration, and used_storage stay consistent and animate()
		// returns cleanly.
		let mut g = Graphics::new();
		let c = ctx();
		let _ = send(&mut g, &c, "a=T,i=1,f=32,s=1,v=1", &[0, 0, 0, 0]);
		let _ = send(&mut g, &c, "a=f,i=1,f=32,s=1,v=1,z=-1", &[0, 0, 0, 0]);
		let _ = send(&mut g, &c, "a=a,i=1,r=1,z=100,s=3", &[]);
		let storage_before = g.used_storage;
		let _ = g.handle_command(b"a=f,i=1,f=32,s=1,v=1,m=1;AAA=", &c);
		let _ = g.handle_command(b"a=t,m=0;AAA=", &c);
		let img = g
			.images
			.values_mut()
			.find(|i| i.client_id == 1)
			.expect("image 1 remains");
		img.is_drawn = true;
		assert_eq!(img.root_frame.gap, 100);
		assert_eq!(img.animation_duration, 100);
		assert_eq!(g.used_storage, storage_before);
		assert_eq!(g.animate(1000.0), Some(1100.0));
	}

	#[test]
	fn animate_terminates_when_all_frame_gaps_are_zero() {
		let mut g = Graphics::new();
		let c = ctx();
		let _ = send(&mut g, &c, "a=T,i=1,f=32,s=1,v=1", &[0, 0, 0, 0]);
		let _ = send(&mut g, &c, "a=f,i=1,f=32,s=1,v=1,z=-1", &[0, 0, 0, 0]);
		let _ = send(&mut g, &c, "a=a,i=1,s=3", &[]);
		// Simulate stale/desynced `animation_duration` with all zero gaps.
		let img = g.images.values_mut().next().expect("image exists");
		img.is_drawn = true;
		img.animation_duration = 100;
		assert_eq!(g.animate(1000.0), None);
		assert_eq!(g.images.values().next().unwrap().animation_duration, 0);
	}

	#[test]
	fn store_root_frame_subtracts_gap_set_between_transmit_chunks() {
		let mut g = Graphics::new();
		let c = ctx();
		let _ = g.handle_command(b"a=t,i=1,f=32,s=1,v=1,m=1;AAA=", &c);
		let _ = g.handle_command(b"a=a,i=1,r=1,z=100", &c);
		let _ = g.handle_command(b"m=0;AAA=", &c);
		let img = g
			.images
			.values()
			.find(|i| i.client_id == 1)
			.expect("image 1 loaded");
		assert!(img.root_frame_data_loaded);
		assert_eq!(img.root_frame.gap, 0);
		assert_eq!(img.animation_duration, 0);
	}

	#[test]
	fn transmit_interrupted_by_frame_upload_updates_target_image_only() {
		let mut g = Graphics::new();
		let c = ctx();
		let _ = send(&mut g, &c, "a=T,i=2,f=32,s=1,v=1", &[0, 0, 0, 0]);
		// Start a chunked transmit for image 1, then interrupt with an invalid
		// a=f to verify the abandoned transmit buffer is released immediately.
		let _ = g.handle_command(b"a=t,i=1,f=32,s=1,v=1,m=1;AAA=", &c);
		assert!(!g.loading.buf.is_empty());
		let _ = g.handle_command(b"a=f,i=999,f=32,s=1,v=1;AAAAAA==", &c);
		assert!(g.loading.buf.is_empty());
		assert!(g.loading.loading_for.is_none());

		// Start another chunked transmit for image 1, then interrupt with a valid
		// complete a=f targeting image 2: the frame must land on image 2 while
		// image 1 remains unloaded.
		let _ = g.handle_command(b"a=t,i=1,f=32,s=1,v=1,m=1;AAA=", &c);
		let _ = g.handle_command(b"a=f,i=2,f=32,s=1,v=1;AAAAAA==", &c);
		let img2 = g
			.images
			.values()
			.find(|i| i.client_id == 2)
			.expect("image 2 exists");
		assert_eq!(img2.frames.len(), 1);
		assert!(
			g.images
				.values()
				.find(|i| i.client_id == 1)
				.is_none_or(|i| !i.root_frame_data_loaded)
		);
	}
}
