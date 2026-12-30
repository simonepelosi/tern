//! Edits by shape id, for hosts that script a canvas (Tern's assistant).
//!
//! A [`Batch`] ([`Editor::batch`]) adds shapes in the current style, and
//! moves, resizes, rotates, restyles, retypes, locks, deletes and arranges
//! the shapes it names by id, without the pointer and without changing the
//! selection. Everything it does is one undo step, sealed when it drops;
//! [`Batch::abandon`] takes it all back. Points and boxes are page units.
//!
//! ```ignore
//! let mut batch = editor.batch(&mut measure);
//! let rect = DRect::new(0.0, 0.0, 160.0, 100.0);
//! let login = batch.add(Make::Geo { form: Form::Rect, rect, label: "Login".into() }, &[])?;
//! let home = batch.add(Make::Text { at: DVec2::new(300.0, 40.0), text: "Home".into(), width: None }, &[])?;
//! let to = End::Shape(home);
//! batch.add(Make::Arrow { from: End::Shape(login), to, label: String::new() }, &[])?;
//! batch.restyle(&[login], StyleEdit::Fill(Some(Color::Swatch(Swatch::PALE))))?;
//! ```

use std::sync::Arc;

use stencil_hash::HashSet;
use stencil_math::{DAffine2, DVec2};

use super::{
	Command, Core, Editor, Measure, StyleEdit, commands, edit, style,
	transform::{self, MIN_EXTENT},
};
use crate::{
	geom::{self, DRect},
	ink,
	model::{
		Align, Arrow, Asset, Bind, BoldSpans, Change, Curve, Form, Geo, Heads, Id, Image, InkPoint,
		Kind, Label, Line, Meta, Op, Pen, Polygon, Shape, Stroke, Terminal, Text, TextStyle, VAlign,
	},
};

/// What [`Batch::add`] makes.
#[derive(Clone, Debug, PartialEq)]
pub enum Make {
	/// A rectangle, ellipse, diamond or triangle filling `rect`.
	Geo {
		/// The outline.
		form:  Form,
		/// Its box.
		rect:  DRect,
		/// The text inside it (empty for none).
		label: String,
	},
	/// A text box with its top-left at `at`.
	Text {
		/// Its top-left.
		at:    DVec2,
		/// The text; not blank.
		text:  String,
		/// Where it wraps; `None` keeps it as wide as its longest line.
		width: Option<f64>,
	},
	/// An arrow from one end to the other.
	Arrow {
		/// The tail.
		from:  End,
		/// The tip.
		to:    End,
		/// The text on its middle (empty for none).
		label: String,
	},
	/// A straight line.
	Line {
		/// One end.
		from: DVec2,
		/// The other.
		to:   DVec2,
	},
	/// A closed polygon through three or more points.
	Polygon {
		/// Its vertices.
		points: Vec<DVec2>,
		/// The text inside it (empty for none).
		label:  String,
	},
	/// A smooth curve through two or more anchors.
	Curve {
		/// Its anchors.
		points: Vec<DVec2>,
		/// Back to the first anchor (three or more).
		closed: bool,
	},
	/// A freehand stroke through one or more points.
	Ink {
		/// Its samples.
		points: Vec<DVec2>,
		/// The pen or the highlighter.
		pen:    Pen,
	},
	/// An encoded image.
	Image {
		/// The file's bytes.
		bytes: Vec<u8>,
		/// Its top-left.
		at:    DVec2,
		/// Its width; `None`: its pixel width. The height keeps its
		/// proportions.
		width: Option<f64>,
	},
}

/// Where an arrow end goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum End {
	/// A page point.
	Point(DVec2),
	/// Attached to a shape: the end aims at its outline and follows it.
	Shape(Id),
}

/// Why a [`Batch`] refused an edit; what it did before stays until the
/// batch is abandoned.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScriptError {
	/// The document has no such shape.
	#[error("{}", stencil_i18n::tr!("error.missing", id = _0.to_string()))]
	Missing(Id),
	/// The shape, or a group it is in, is locked.
	#[error("{}", stencil_i18n::tr!("error.locked", id = _0.to_string()))]
	Locked(Id),
	/// Text went to a shape that shows none.
	#[error("{}", stencil_i18n::tr!("error.no_text", id = _0.to_string()))]
	NoText(Id),
	/// An arrow end went to a shape arrows don't attach to.
	#[error("{}", stencil_i18n::tr!("error.unbindable", id = _0.to_string()))]
	Unbindable(Id),
	/// The shape to add is malformed (says how).
	#[error("{0}")]
	Malformed(std::borrow::Cow<'static, str>),
	/// Image bytes the canvas does not read.
	#[error("{}", stencil_i18n::tr!("error.image"))]
	Image,
	/// The command is no arrangement, or not for these shapes (align takes
	/// two or more, distribute three, ungroup a group).
	#[error("{}", stencil_i18n::tr!("error.inapplicable", command = _0.id()))]
	Inapplicable(Command),
}

/// A scripted edit of an [`Editor`] ([`Editor::batch`]): one undo step,
/// sealed when it drops.
pub struct Batch<'a> {
	editor:  &'a mut Editor,
	measure: &'a mut dyn Measure,
}

impl Editor {
	/// Starts a scripted edit ([`Batch`]), text measured with `measure`; a
	/// gesture in progress finishes first.
	pub fn batch<'a>(&'a mut self, measure: &'a mut dyn Measure) -> Batch<'a> {
		self.settle();
		self.tools.finish(&mut self.core);
		self.core.mark();
		self.core.batching = true;
		Batch { editor: self, measure }
	}
}

impl Batch<'_> {
	/// The editor, with the batch's edits so far.
	#[must_use]
	pub const fn editor(&self) -> &Editor {
		self.editor
	}

	/// Adds a shape on the page above everything, in the current style with
	/// `style` over it; its id.
	///
	/// # Errors
	/// [`ScriptError::Malformed`] for a blank text box or too few points,
	/// [`ScriptError::Missing`] and [`ScriptError::Unbindable`] for an arrow
	/// end on a shape that is gone or takes no arrows (or both ends on one),
	/// [`ScriptError::Image`] for bytes that are no image.
	pub fn add(&mut self, make: Make, style: &[StyleEdit]) -> Result<Id, ScriptError> {
		let Self { editor, measure } = self;
		let core = &mut editor.core;
		let s = core.style;
		let stroke = Stroke { color: s.color, width: s.width, dash: s.dash };
		let label = |text: String| Label::new(text, s.text);
		let mut asset = None;
		let (kind, origin) = match make {
			Make::Geo { form, rect, label: text } => {
				let (w, h) = (rect.w.max(MIN_EXTENT), rect.h.max(MIN_EXTENT));
				let fill = s.fill.filter(|_| !form.is_open());
				let geo = if form == Form::Note {
					// A note in the note tool's own color and label size.
					let style = TextStyle { size: s.note_size, ..s.text };
					Geo {
						form,
						w,
						h,
						stroke: Stroke { color: s.note, ..stroke },
						fill: None,
						label: Label::new(text, style),
						fill_style: Default::default(),
						grown: DVec2::ZERO,
					}
				} else {
					Geo {
						form,
						w,
						h,
						stroke,
						fill,
						label: label(text),
						fill_style: s.fill_style,
						grown: DVec2::ZERO,
					}
				};
				(Kind::Geo(geo), rect.origin())
			},
			Make::Text { at, text, width } => {
				if text.trim().is_empty() {
					return Err(ScriptError::Malformed(stencil_i18n::tr!("error.empty_text")));
				}
				let style = TextStyle { align: Align::Start, valign: VAlign::Top, ..s.text };
				let w = width.unwrap_or(MIN_EXTENT).max(MIN_EXTENT);
				let text = Text {
					text,
					w,
					h: MIN_EXTENT,
					style,
					bold: BoldSpans::NONE,
					autosize: width.is_none(),
				};
				(Kind::Text(text), at)
			},
			Make::Arrow { from, to, label } => {
				let (tail, start) = end(core, from)?;
				let (tip, finish) = end(core, to)?;
				if let (Some(a), Some(b)) = (start, finish)
					&& a.target == b.target
				{
					return Err(ScriptError::Malformed(stencil_i18n::tr!("error.same_arrow_end")));
				}
				let arrow = Arrow {
					start: Terminal { point: DVec2::ZERO, bind: start },
					end: Terminal { point: tip - tail, bind: finish },
					route: s.route,
					bend: None,
					waypoints: Vec::new(),
					stroke,
					heads: s.heads,
					label: label.trim().to_owned(),
					label_at: 0.5,
				};
				(Kind::Arrow(arrow), tail)
			},
			Make::Line { from, to } => {
				let line = Line {
					start: DVec2::ZERO,
					end: to - from,
					stroke,
					heads: Heads::default(),
					waypoints: Vec::new(),
					spline: false,
				};
				(Kind::Line(line), from)
			},
			Make::Polygon { points, label: text } => {
				let (origin, points) = local(&points, 3, "error.polygon_points")?;
				(
					Kind::Polygon(Polygon {
						points,
						stroke,
						fill: s.fill,
						label: label(text),
						fill_style: s.fill_style,
						grown: DVec2::ZERO,
					}),
					origin,
				)
			},
			Make::Curve { points, closed } => {
				let (min, message) = if closed {
					(3, "error.closed_curve_points")
				} else {
					(2, "error.curve_points")
				};
				let (origin, points) = local(&points, min, message)?;
				let fill = s.fill.filter(|_| closed);
				(Kind::Curve(Curve { points, closed, stroke, fill, fill_style: s.fill_style }), origin)
			},
			Make::Ink { points, pen } => {
				let (origin, points) = local(&points, 1, "error.stroke_points")?;
				let (size, color) = match pen {
					Pen::Ink => (s.ink, s.color),
					Pen::Highlighter => (s.highlighter, s.marker),
				};
				let points: Arc<[InkPoint]> = points
					.iter()
					.map(|p| InkPoint { x: p.x as f32, y: p.y as f32, pressure: 0.5 })
					.collect();
				let ink = ink::params(ink::Input::Mouse, pen, s.brush, size).ink(pen, color, points);
				(Kind::Ink(ink), origin)
			},
			Make::Image { bytes, at, width } => {
				let found = Asset::image(bytes)
					.filter(|a| a.width > 0 && a.height > 0)
					.ok_or(ScriptError::Image)?;
				let (pw, ph) = (f64::from(found.width), f64::from(found.height));
				let w = width.unwrap_or(pw).max(MIN_EXTENT);
				let image = Image { asset: found.id, w, h: (w * ph / pw).max(MIN_EXTENT), crop: None };
				asset = Some(found);
				(Kind::Image(image), at)
			},
		};
		let id = core.ids.mint();
		let mut shape = Shape::new(id, core.top_index(None), kind);
		shape.x = origin.x;
		shape.y = origin.y;
		shape.opacity = s.opacity;
		for &edit in style {
			if let Some(next) = style::apply(&shape, edit) {
				shape = next;
			}
		}
		edit::fit(&mut shape, core.doc.meta().look, *measure);
		let mut ops: Vec<Op> = asset
			.filter(|a| core.doc.asset(a.id).is_none())
			.map(Op::PutAsset)
			.into_iter()
			.collect();
		ops.push(Op::Put(shape));
		core.commit(Change { ops });
		Ok(id)
	}

	/// Moves `ids`, with everything inside them, by `by`. Arrows among them
	/// let go of shapes that stay.
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for an id.
	pub fn translate(&mut self, ids: &[Id], by: DVec2) -> Result<(), ScriptError> {
		let roots = self.targets(ids)?;
		let core = &mut self.editor.core;
		let mut ops: Vec<Op> = roots
			.iter()
			.filter_map(|&id| core.doc.shape(id))
			.map(|s| Op::Put(transform::translate(core, s, by)))
			.collect();
		detach(core, &roots, &mut ops);
		core.commit(Change { ops });
		Ok(())
	}

	/// Moves and scales `ids` together so the box of their frames becomes
	/// `to` (groups scale their leaves; text keeps its size unless several
	/// shapes scale).
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for an id.
	pub fn reframe(&mut self, ids: &[Id], to: DRect) -> Result<(), ScriptError> {
		let roots = self.targets(ids)?;
		let core = &mut self.editor.core;
		let Some(from) = core.union_frame(&roots) else {
			return Ok(());
		};
		let factor = |to: f64, from: f64| {
			if from > f64::EPSILON {
				to.max(MIN_EXTENT) / from
			} else {
				1.0
			}
		};
		let m = DAffine2::from_translation(to.origin())
			* DAffine2::from_scale(DVec2::new(factor(to.w, from.w), factor(to.h, from.h)))
			* DAffine2::from_translation(-from.origin());
		let fonts = roots.len() > 1
			|| roots
				.iter()
				.any(|&id| matches!(core.doc.shape(id).map(|s| &s.kind), Some(Kind::Group)));
		let ops = core
			.leaves(&roots)
			.into_iter()
			.filter_map(|id| {
				let shape = core.doc.shape(id)?;
				Some(Op::Put(transform::scale(core, shape, core.doc.transform(id), &m, fonts)))
			})
			.collect();
		core.commit(Change { ops });
		Ok(())
	}

	/// Turns `ids` together by `angle` (radians, clockwise) about the center
	/// of their box.
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for an id.
	pub fn rotate(&mut self, ids: &[Id], angle: f64) -> Result<(), ScriptError> {
		let roots = self.targets(ids)?;
		let core = &mut self.editor.core;
		let Some(corners) = core.box_corners(&roots) else {
			return Ok(());
		};
		let pivot = (corners[0] + corners[2]) * 0.5;
		let ops = roots
			.iter()
			.filter_map(|&id| core.doc.shape(id))
			.map(|s| Op::Put(transform::rotate(core, s, pivot, angle)))
			.collect();
		core.commit(Change { ops });
		Ok(())
	}

	/// Applies `edit` to every unlocked shape among `ids` (and inside them)
	/// that has the field, as the style panel would, without changing the
	/// style new shapes take; how many changed.
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for an id.
	pub fn restyle(&mut self, ids: &[Id], edit: StyleEdit) -> Result<usize, ScriptError> {
		let roots = self.targets(ids)?;
		let Self { editor, measure } = self;
		let core = &mut editor.core;
		let look = core.doc.meta().look;
		let ops: Vec<Op> = core
			.leaves(&roots)
			.into_iter()
			.filter(|&id| !core.locked(id))
			.filter_map(|id| style::apply(core.doc.shape(id)?, edit))
			.map(|mut s| {
				if style::refits(edit) {
					edit::fit(&mut s, look, *measure);
				}
				Op::Put(s)
			})
			.collect();
		let changed = ops.len();
		core.commit(Change { ops });
		Ok(changed)
	}

	/// Shows `text` in shape `id`: a text box's text (refitted), a box or
	/// polygon's label, an arrow's label.
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for the id,
	/// [`ScriptError::NoText`] for a kind without text,
	/// [`ScriptError::Malformed`] for a blank text box (delete it instead).
	pub fn retext(&mut self, id: Id, text: &str) -> Result<(), ScriptError> {
		self.targets(&[id])?;
		let Self { editor, measure } = self;
		let core = &mut editor.core;
		let shape = core.doc.shape(id).ok_or(ScriptError::Missing(id))?;
		if matches!(shape.kind, Kind::Text(_)) && text.trim().is_empty() {
			return Err(ScriptError::Malformed(stencil_i18n::tr!("error.empty_text")));
		}
		let next = edit::retexted(shape, text.into(), core.doc.meta().look, *measure)
			.ok_or(ScriptError::NoText(id))?;
		if next != *shape {
			core.commit(Change::from(Op::Put(next)));
		}
		Ok(())
	}

	/// Gives image `id` new pixels: `bytes`, an encoded picture of the same
	/// pixel size as its own, so its box and crop stay as they are (a
	/// host's edit of the picture itself, such as Tern's annotator
	/// pixelating what it hides).
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for the id,
	/// [`ScriptError::Malformed`] for a shape that is no image, or a picture
	/// of another size, [`ScriptError::Image`] for bytes that are no image.
	pub fn repaint(&mut self, id: Id, bytes: Vec<u8>) -> Result<(), ScriptError> {
		self.targets(&[id])?;
		let core = &mut self.editor.core;
		let shape = core.doc.shape(id).ok_or(ScriptError::Missing(id))?;
		let Kind::Image(image) = &shape.kind else {
			return Err(ScriptError::Malformed(stencil_i18n::tr!("error.not_image")));
		};
		let asset = Asset::image(bytes).ok_or(ScriptError::Image)?;
		let same = core
			.doc
			.asset(image.asset)
			.is_some_and(|old| (old.width, old.height) == (asset.width, asset.height));
		if !same {
			return Err(ScriptError::Malformed(stencil_i18n::tr!("error.pixel_size")));
		}
		let next =
			Shape { kind: Kind::Image(Image { asset: asset.id, ..image.clone() }), ..shape.clone() };
		let mut ops = Vec::with_capacity(2);
		if core.doc.asset(asset.id).is_none() {
			ops.push(Op::PutAsset(asset));
		}
		ops.push(Op::Put(next));
		core.commit(Change { ops });
		Ok(())
	}

	/// Locks `ids` (they ignore the pointer and refuse every other edit
	/// here) or unlocks them.
	///
	/// # Errors
	/// [`ScriptError::Missing`] for an id.
	pub fn lock(&mut self, ids: &[Id], locked: bool) -> Result<(), ScriptError> {
		let core = &mut self.editor.core;
		let mut ops = Vec::with_capacity(ids.len());
		for &id in ids {
			let shape = core.doc.shape(id).ok_or(ScriptError::Missing(id))?;
			if shape.locked != locked {
				ops.push(Op::Put(Shape { locked, ..shape.clone() }));
			}
		}
		core.commit(Change { ops });
		Ok(())
	}

	/// Deletes `ids` with everything inside them (groups left empty go too).
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for an id.
	pub fn delete(&mut self, ids: &[Id]) -> Result<(), ScriptError> {
		let roots = self.targets(ids)?;
		self.editor.core.delete(&roots);
		Ok(())
	}

	/// Runs an arranging `command` on `ids` as if they were selected (group,
	/// ungroup, paint order, align, distribute, flip, duplicate), or sets
	/// the document's look or paper (`ids` unused). Returns what the command
	/// would have selected (the new group, the ungrouped shapes, the
	/// copies); the selection itself stays as it was. One that changes
	/// nothing (to the front of what is in front) is no error.
	///
	/// # Errors
	/// [`ScriptError::Missing`] or [`ScriptError::Locked`] for an id,
	/// [`ScriptError::Inapplicable`] for any other command, or one these
	/// shapes don't allow.
	pub fn run(&mut self, ids: &[Id], command: Command) -> Result<Vec<Id>, ScriptError> {
		use Command as C;
		match command {
			C::Look(look) => {
				let Self { editor, measure } = self;
				if editor.core.doc.meta().look != look {
					edit::set_look(&mut editor.core, look, *measure);
				}
				return Ok(Vec::new());
			},
			C::Paper(paper) => {
				let core = &mut self.editor.core;
				let meta = *core.doc.meta();
				if meta.paper != paper {
					core.commit(Change::from(Op::Meta(Meta { paper, ..meta })));
				}
				return Ok(Vec::new());
			},
			C::Group
			| C::Ungroup
			| C::Duplicate
			| C::BringToFront
			| C::BringForward
			| C::SendBackward
			| C::SendToBack
			| C::AlignLeft
			| C::AlignCenter
			| C::AlignRight
			| C::AlignTop
			| C::AlignMiddle
			| C::AlignBottom
			| C::DistributeH
			| C::DistributeV
			| C::FlipH
			| C::FlipV => {},
			_ => return Err(ScriptError::Inapplicable(command)),
		}
		let roots = self.targets(ids)?;
		let kept = std::mem::replace(&mut self.editor.core.selection, roots);
		let allowed = self.editor.can(command);
		if allowed {
			commands::run(&mut self.editor.cx(), command);
		}
		let core = &mut self.editor.core;
		let picked = std::mem::replace(&mut core.selection, kept);
		core.prune();
		if allowed {
			Ok(picked)
		} else {
			Err(ScriptError::Inapplicable(command))
		}
	}

	/// Takes back everything the batch did.
	pub fn abandon(self) {
		self.editor.core.bail();
	}

	/// `ids` without repeats or those inside another of them, once each is
	/// known to exist and be unlocked.
	fn targets(&self, ids: &[Id]) -> Result<Vec<Id>, ScriptError> {
		let core = &self.editor.core;
		let mut seen = HashSet::default();
		let mut unique = Vec::with_capacity(ids.len());
		for &id in ids {
			if core.doc.shape(id).is_none() {
				return Err(ScriptError::Missing(id));
			}
			if core.locked(id) {
				return Err(ScriptError::Locked(id));
			}
			if seen.insert(id) {
				unique.push(id);
			}
		}
		Ok(core.roots(&unique))
	}
}

impl Drop for Batch<'_> {
	fn drop(&mut self) {
		let core = &mut self.editor.core;
		core.batching = false;
		core.mark();
		core.prune();
		self.editor.sync();
	}
}

/// An arrow end's page point and attachment: a shape's end aims from its
/// frame's center.
fn end(core: &Core, end: End) -> Result<(DVec2, Option<Bind>), ScriptError> {
	match end {
		End::Point(p) => Ok((p, None)),
		End::Shape(id) => {
			let shape = core.doc.shape(id).ok_or(ScriptError::Missing(id))?;
			if !geom::can_bind(shape) {
				return Err(ScriptError::Unbindable(id));
			}
			let at = core
				.page_frame(id)
				.unwrap_or_else(|| core.doc.bounds(id))
				.center();
			Ok((at, Some(Bind { target: id, anchor: DVec2::splat(0.5), precise: false })))
		},
	}
}

/// `points` without consecutive repeats, relative to their box's top-left,
/// and that corner; refused with `message` when fewer than `min` remain.
fn local(points: &[DVec2], min: usize, message: &str) -> Result<(DVec2, Vec<DVec2>), ScriptError> {
	let mut kept = points.to_vec();
	kept.dedup();
	let origin = DRect::from_points(kept.iter().copied())
		.filter(|_| kept.len() >= min)
		.ok_or_else(|| ScriptError::Malformed(stencil_i18n::tr!(message)))?
		.origin();
	Ok((origin, kept.into_iter().map(|p| p - origin).collect()))
}

/// Lets arrow ends among the moving `roots` (and inside them) bound to
/// shapes that stay go, as a drag does, so they travel rather than snap
/// back: rewrites their records in `ops` (the moved ones) or adds them.
fn detach(core: &Core, roots: &[Id], ops: &mut Vec<Op>) {
	let moving: Vec<Id> = roots.iter().flat_map(|&id| core.subtree(id)).collect();
	let set: HashSet<Id> = moving.iter().copied().collect();
	let stays = |bind: Option<Bind>| bind.is_some_and(|b| !set.contains(&b.target));
	for id in moving {
		let Some(shape) = core.doc.shape(id) else {
			continue;
		};
		let Kind::Arrow(arrow) = &shape.kind else {
			continue;
		};
		if !stays(arrow.start.bind) && !stays(arrow.end.bind) {
			continue;
		}
		let at = ops
			.iter()
			.position(|op| matches!(op, Op::Put(s) if s.id == id))
			.unwrap_or_else(|| {
				ops.push(Op::Put(shape.clone()));
				ops.len() - 1
			});
		if let Op::Put(Shape { kind: Kind::Arrow(arrow), .. }) = &mut ops[at] {
			for end in [&mut arrow.start, &mut arrow.end] {
				if stays(end.bind) {
					end.bind = None;
				}
			}
		}
	}
}
