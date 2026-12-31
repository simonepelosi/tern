//! Path statements: their operations (`--`, `|-`, `..controls..`,
//! `rectangle`, `circle`, `arc`, `grid`, `to`, `edge`, `plot`, nodes,
//! path-level `\foreach`) built into segments, then drawn: the path, its
//! arrow tips, its edges, plot marks and its nodes, in TikZ's order.

use std::borrow::Cow;

use stencil_math::DAffine2;

use crate::{
	Error,
	coord::{Target, number, user},
	draw::{self, Bounds, Fill, Item, Shape, Stroke},
	expr,
	geom::{self, Along, P, Seg, angle, dir},
	interp::{Ctx, Interp, fmt_num, iterations, list_items},
	node::{Geom, typeset},
	scan::{self, Cursor},
	style::{Of, ShapeKind, Style, Use, anchor_facing, placement},
	syntax,
};

/// Control distance of curved `to` paths per point of their length.
const BEND: f64 = 0.3915;
/// Least control distance of a loop (5mm).
const LOOP: f64 = 14.226;
/// Catmull-Rom factor of `smooth` plots (TikZ's tension 0.55, over 3).
const SMOOTH: f64 = 0.55 / 3.0;
/// Most grid lines one `grid` draws.
const GRID: usize = 2000;
/// Ten turns in either direction, at most forty quarter-arc cubics.
const ARC_SWEEP: f64 = 3600.0;

/// A path under construction.
struct Builder {
	/// The path's options (mid-path options update them).
	ctx:   Ctx,
	/// Its segments.
	segs:  Vec<Seg>,
	/// The end of the open subpath, if one is open.
	pen:   Option<P>,
	/// The open subpath's start.
	start: Option<P>,
	/// The current point.
	cur:   Option<Target>,
	/// What `+(…)` is relative to.
	base:  P,
	/// The segment drawn last.
	last:  Option<Along>,
	/// Nodes, drawn over the path.
	after: Vec<Item>,
	/// Edges with their styles, drawn after the path.
	edges: Vec<(Vec<Seg>, Style)>,
	/// Plot points to mark, with the plot's style.
	marks: Vec<(Vec<P>, Style)>,
}

impl Builder {
	/// Makes `p` the pen position, starting a subpath there unless the
	/// open one ends at it.
	fn ensure(&mut self, p: P) {
		if self.pen.is_some_and(|q| q.distance(p) < 1e-9) {
			return;
		}
		if let Some(Seg::Move(m)) = self.segs.last_mut() {
			*m = p;
		} else {
			self.segs.push(Seg::Move(p));
		}
		self.start = Some(p);
		self.pen = Some(p);
	}

	/// Moves to `t` without drawing.
	const fn move_to(&mut self, t: Target) {
		self.cur = Some(t);
		self.base = t.p;
		self.pen = None;
	}

	/// Draws a straight line to `t` (between node borders).
	fn line_to(&mut self, t: Target) {
		let Some(from) = self.cur else {
			self.move_to(t);
			return;
		};
		let a = from.toward(t.aim());
		let b = t.toward(from.aim());
		self.ensure(a);
		self.segs.push(Seg::Line(b));
		self.pen = Some(b);
		self.last = Some(Along::Line(a, b));
		self.cur = Some(t);
	}

	/// Closes the open subpath.
	fn cycle(&mut self) {
		if let (Some(start), Some(pen)) = (self.start, self.pen) {
			self.segs.push(Seg::Close);
			self.last = Some(Along::Line(pen, start));
			self.pen = Some(start);
			self.cur = Some(Target::at(start));
		}
	}

	/// The current point, or the origin.
	fn here(&self) -> Target {
		self.cur.unwrap_or(Target::at(P::ZERO))
	}
}

/// A node or coordinate as written in a path.
#[derive(Default)]
struct NodeSpec {
	opts:  Vec<String>,
	name:  Option<String>,
	at:    Option<String>,
	text:  Option<String>,
	point: bool,
}

/// The start, the segment and the course of a `to` or `edge` path from
/// `from` to `to` in `st` (straight, bent, or a loop).
fn to_path(from: Target, to: Target, st: &Style) -> (P, Seg, Along) {
	let curve = |a: P, out: f64, b: P, inn: f64, d: f64| {
		let (c1, c2) = (a + dir(out) * d, b + dir(inn) * d);
		(a, Seg::Cubic(c1, c2, b), Along::Curve(vec![[a, c1, c2, b]]))
	};
	if let Some((out, inn)) = st.looped {
		let a = from.node.map_or(from.p, |n| n.border_at(out));
		let b = to.node.map_or(to.p, |n| n.border_at(inn));
		let d = (BEND * st.looseness * a.distance(b)).max(LOOP);
		return curve(a, out, b, inn, d);
	}
	if st.bend.is_none() && st.out.is_none() && st.in_.is_none() {
		let a = from.toward(to.aim());
		let b = to.toward(from.aim());
		return (a, Seg::Line(b), Along::Line(a, b));
	}
	let theta = angle(to.aim() - from.aim());
	let bend = st.bend.unwrap_or(0.0);
	let out = st.out.unwrap_or(theta + bend);
	let inn = st.in_.unwrap_or(theta + 180.0 - bend);
	let a = from.node.map_or(from.p, |n| n.border_at(out));
	let b = to.node.map_or(to.p, |n| n.border_at(inn));
	curve(a, out, b, inn, BEND * st.looseness * a.distance(b))
}

/// The axis vectors of radius text `r` (`1`, `2pt`, `1 and 2`), or of
/// the style's radii, under `ctx`.
fn radii(ctx: &Ctx, r: Option<&str>) -> Result<(P, P), Error> {
	let (rx, ry) = match r {
		Some(r) => match r.split_once(" and ") {
			Some((x, y)) => (x.to_owned(), y.to_owned()),
			None => (r.to_owned(), r.to_owned()),
		},
		None => match &ctx.style.radius {
			(Some(x), Some(y)) => (x.clone(), y.clone()),
			(Some(r), None) | (None, Some(r)) => (r.clone(), r.clone()),
			(None, None) => return Err(syntax("missing radius", "")),
		},
	};
	let axis = |text: &str, k: usize| -> Result<P, Error> {
		let v = expr::eval(scan::unbrace(text))?;
		Ok(ctx.ctm.transform_vector2(ctx.along(k, v)))
	};
	Ok((axis(&rx, 0)?, axis(&ry, 1)?))
}

/// The cubic pieces of a Catmull-Rom curve through `pts`, closed when
/// `closed`.
fn smooth(pts: &[P], closed: bool) -> Vec<[P; 4]> {
	let n = pts.len();
	let get = |i: isize| -> P {
		if closed {
			pts[i.rem_euclid(n as isize) as usize]
		} else {
			pts[i.clamp(0, n as isize - 1) as usize]
		}
	};
	let count = if closed { n } else { n - 1 };
	(0..count as isize)
		.map(|i| {
			let (p0, p1, p2, p3) = (get(i - 1), get(i), get(i + 1), get(i + 2));
			[p1, p1 + (p2 - p0) * SMOOTH, p2 - (p3 - p1) * SMOOTH, p2]
		})
		.collect()
}

/// A plot mark `name` at `p` of radius `r`: its outline and whether it
/// is filled.
fn mark(name: &str, p: P, r: f64) -> (Vec<Seg>, bool) {
	let at = |x: f64, y: f64| p + P::new(x * r, y * r);
	let polygon = |pts: &[(f64, f64)]| {
		let mut segs: Vec<Seg> = pts
			.iter()
			.enumerate()
			.map(|(i, &(x, y))| {
				if i == 0 {
					Seg::Move(at(x, y))
				} else {
					Seg::Line(at(x, y))
				}
			})
			.collect();
		segs.push(Seg::Close);
		segs
	};
	let filled = name.ends_with('*');
	match name.trim_end_matches('*') {
		"x" => (
			vec![
				Seg::Move(at(-1.0, -1.0)),
				Seg::Line(at(1.0, 1.0)),
				Seg::Move(at(-1.0, 1.0)),
				Seg::Line(at(1.0, -1.0)),
			],
			false,
		),
		"+" => (
			vec![
				Seg::Move(at(-1.0, 0.0)),
				Seg::Line(at(1.0, 0.0)),
				Seg::Move(at(0.0, -1.0)),
				Seg::Line(at(0.0, 1.0)),
			],
			false,
		),
		"-" => (vec![Seg::Move(at(-1.0, 0.0)), Seg::Line(at(1.0, 0.0))], false),
		"|" => (vec![Seg::Move(at(0.0, -1.0)), Seg::Line(at(0.0, 1.0))], false),
		"square" => (polygon(&[(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]), filled),
		"triangle" => (polygon(&[(0.0, 1.0), (-0.866, -0.5), (0.866, -0.5)]), filled),
		"diamond" => (polygon(&[(0.0, 1.0), (1.0, 0.0), (0.0, -1.0), (-1.0, 0.0)]), filled),
		"o" => (geom::ellipse(p, P::X * r, P::Y * r), false),
		_ => (geom::ellipse(p, P::X * r, P::Y * r), true),
	}
}

/// The quadratic Bézier from `a` through control `q` to `b` as a cubic.
fn quad(a: P, q: P, b: P) -> Seg {
	Seg::Cubic(a + (q - a) * (2.0 / 3.0), b + (q - b) * (2.0 / 3.0), b)
}

impl Interp {
	/// Runs path statement `\cmd text` (`text` without its `;`).
	pub(crate) fn path(&mut self, cmd: &str, text: &str) -> Result<(), Error> {
		let mut ctx = self.ctx().clone();
		self.apply_style(&mut ctx, "every path", None, false)?;
		let st = &mut ctx.style;
		match cmd {
			"draw" => st.draw = Use::Current,
			"fill" => st.fill = Use::Current,
			"filldraw" => (st.draw, st.fill) = (Use::Current, Use::Current),
			"pattern" => (st.fill, st.fill_opacity) = (Use::Current, 0.25),
			"shade" | "shadedraw" => {
				self.apply(&mut ctx, "shade", false)?;
				if cmd == "shadedraw" {
					ctx.style.draw = Use::Current;
				}
			},
			"clip" => st.clip = true,
			"useasboundingbox" => st.bounding_box = true,
			_ => {},
		}
		let text: Cow<'_, str> = match cmd {
			"node" | "coordinate" => Cow::Owned(format!("{cmd} {text}")),
			_ => Cow::Borrowed(text),
		};
		let mut b = Builder {
			ctx,
			segs: Vec::new(),
			pen: None,
			start: None,
			cur: None,
			base: P::ZERO,
			last: None,
			after: Vec::new(),
			edges: Vec::new(),
			marks: Vec::new(),
		};
		self.ops(&mut b, &text)?;
		self.emit(b);
		Ok(())
	}

	/// Builds the operations of `text` into `b`.
	fn ops(&mut self, b: &mut Builder, text: &str) -> Result<(), Error> {
		let mut cur = Cursor::new(text);
		while let Some(next) = cur.peek() {
			self.work()?;
			match next {
				b'[' => {
					let opts = cur.group(b'[', b']')?;
					let mut ctx = b.ctx.clone();
					self.apply(&mut ctx, opts, false)?;
					b.ctx = ctx;
				},
				b'(' | b'+' => {
					let t = self.coordinate(&mut cur, b)?;
					b.move_to(t);
				},
				b'{' | b'}' => cur.pos += 1,
				b'\\' => {
					if cur.control_word() != Some("foreach") {
						return Err(syntax("unknown path command", cur.rest()));
					}
					let (vars, opts, list) = self.foreach_head(&mut cur)?;
					let body = cur.group(b'{', b'}')?;
					for bindings in iterations(&vars, opts, &list)? {
						let mut text = Cow::Borrowed(body);
						for (name, value) in &bindings {
							text = Cow::Owned(scan::substitute(&text, name, value).into_owned());
						}
						self.ops(b, &text)?;
					}
				},
				_ if cur.eat("--") => {
					let pending = Self::pending(&mut cur)?;
					if cur.eat_word("cycle") {
						b.cycle();
					} else if cur.eat_word("plot") {
						self.plot(&mut cur, b, true)?;
					} else {
						let t = self.coordinate(&mut cur, b)?;
						b.line_to(t);
					}
					self.place_all(b, pending)?;
				},
				_ if cur.eat("-|") || cur.eat("|-") => {
					let horizontal = cur.src[..cur.pos].ends_with("-|");
					let pending = Self::pending(&mut cur)?;
					let t = self.coordinate(&mut cur, b)?;
					let from = b.here();
					let (f, g) = (from.aim(), t.aim());
					let c = if horizontal {
						P::new(g.x, f.y)
					} else {
						P::new(f.x, g.y)
					};
					let (s, e) = (from.toward(c), t.toward(c));
					b.ensure(s);
					b.segs.extend([Seg::Line(c), Seg::Line(e)]);
					b.pen = Some(e);
					b.last = Some(Along::Corner(s, c, e));
					b.cur = Some(t);
					b.base = t.p;
					self.place_all(b, pending)?;
				},
				_ if cur.eat("..") => {
					if !cur.eat_word("controls") {
						return Err(syntax("expected `controls`", cur.rest()));
					}
					let c1 = Self::raw_coordinate(&mut cur)?;
					let c2 = if cur.eat_word("and") {
						Self::raw_coordinate(&mut cur)?
					} else {
						c1
					};
					if !cur.eat("..") {
						return Err(syntax("expected `..`", cur.rest()));
					}
					let pending = Self::pending(&mut cur)?;
					let from = b.here();
					let t = self.coordinate(&mut cur, b)?;
					let c1 = self.relative(c1, from.p, &b.ctx)?;
					let c2 = self.relative(c2, t.p, &b.ctx)?;
					let (s, e) = (from.toward(c1), t.toward(c2));
					b.ensure(s);
					b.segs.push(Seg::Cubic(c1, c2, e));
					b.pen = Some(e);
					b.last = Some(Along::Curve(vec![[s, c1, c2, e]]));
					b.cur = Some(t);
					self.place_all(b, pending)?;
				},
				_ => self.word(&mut cur, b)?,
			}
		}
		Ok(())
	}

	/// A word operation (`node`, `rectangle`, `circle`, `to`, …).
	#[expect(clippy::too_many_lines, reason = "one arm per path operation")]
	fn word(&mut self, cur: &mut Cursor<'_>, b: &mut Builder) -> Result<(), Error> {
		if cur.eat_word("node") {
			let spec = Self::node_spec(cur, false)?;
			let (ctx, last, here) = (b.ctx.clone(), b.last.clone(), b.here());
			return self.place(&mut b.after, spec, &ctx, last.as_ref(), here, None);
		}
		if cur.eat_word("coordinate") {
			let spec = Self::node_spec(cur, true)?;
			let (ctx, last, here) = (b.ctx.clone(), b.last.clone(), b.here());
			return self.place(&mut b.after, spec, &ctx, last.as_ref(), here, None);
		}
		if cur.eat_word("rectangle") {
			let pending = Self::pending(cur)?;
			let t = self.coordinate(cur, b)?;
			let inv = b.ctx.ctm.inverse();
			let (ua, ub) = (inv.transform_point2(b.here().aim()), inv.transform_point2(t.aim()));
			let corners =
				[ua, P::new(ub.x, ua.y), ub, P::new(ua.x, ub.y)].map(|u| b.ctx.ctm.transform_point2(u));
			b.pen = None;
			b.ensure(corners[0]);
			b.segs.extend(corners[1..].iter().map(|&p| Seg::Line(p)));
			b.segs.push(Seg::Close);
			b.pen = None;
			b.last = Some(Along::Line(corners[0], corners[2]));
			b.cur = Some(t);
			b.base = t.p;
			return self.place_all(b, pending);
		}
		if cur.eat_word("circle") || cur.eat_word("ellipse") {
			let mut ctx = b.ctx.clone();
			if let Some(opts) = cur.options()? {
				self.apply(&mut ctx, opts, false)?;
			}
			let r = if cur.peek() == Some(b'(') {
				Some(cur.group(b'(', b')')?)
			} else {
				None
			};
			let (ax, ay) = radii(&ctx, r)?;
			let c = b.here().aim();
			b.segs.extend(geom::ellipse(c, ax, ay));
			b.pen = None;
			return Ok(());
		}
		if cur.eat_word("arc") {
			let near = cur.rest();
			let mut ctx = b.ctx.clone();
			if let Some(opts) = cur.options()? {
				self.apply(&mut ctx, opts, false)?;
			}
			let (mut s, mut e, delta) = ctx.style.arc;
			let r = if cur.peek() == Some(b'(') {
				let spec = cur.group(b'(', b')')?;
				let parts = scan::split_top(spec, b':');
				let [start, end, radius] = parts.as_slice() else {
					return Err(syntax("expected `start:end:radius`", spec));
				};
				(s, e) = (Some(number(start)?), Some(number(end)?));
				Some(*radius)
			} else {
				None
			};
			let (s, e) = match (s, e, delta) {
				(Some(s), Some(e), _) => (s, e),
				(Some(s), None, Some(d)) => (s, s + d),
				(None, Some(e), Some(d)) => (e - d, e),
				_ => return Err(syntax("missing arc angles", cur.rest())),
			};
			if !(-ARC_SWEEP..=ARC_SWEEP).contains(&(e - s)) {
				return Err(syntax("arc sweep too large", near));
			}
			let (ax, ay) = radii(&ctx, r)?;
			let p0 = b.pen.unwrap_or_else(|| b.here().p);
			let (sr, er) = (s.to_radians(), e.to_radians());
			let c = p0 - ax * sr.cos() - ay * sr.sin();
			let pieces = geom::arc(c, ax, ay, sr, er);
			b.ensure(p0);
			let mut from = p0;
			let mut along = Vec::with_capacity(pieces.len());
			for [c1, c2, end] in pieces {
				b.segs.push(Seg::Cubic(c1, c2, end));
				along.push([from, c1, c2, end]);
				from = end;
			}
			b.pen = Some(from);
			b.cur = Some(Target::at(from));
			b.base = from;
			b.last = Some(Along::Curve(along));
			return Ok(());
		}
		if cur.eat_word("grid") {
			let mut ctx = b.ctx.clone();
			if let Some(opts) = cur.options()? {
				self.apply(&mut ctx, opts, false)?;
			}
			let t = self.coordinate(cur, b)?;
			let inv = ctx.ctm.inverse();
			let (ua, ub) = (inv.transform_point2(b.here().aim()), inv.transform_point2(t.aim()));
			let (lo, hi) = (ua.min(ub), ua.max(ub));
			let step = |(v, dim): (f64, bool), unit: f64| if dim { v } else { v * unit };
			let sx = step(ctx.style.step.0, ctx.units[0].x.abs());
			let sy = step(ctx.style.step.1, ctx.units[1].y.abs());
			let mut lines = 0;
			for (axis, s) in [(0, sx), (1, sy)] {
				if s <= 1e-9 {
					continue;
				}
				let (from, to) = if axis == 0 {
					(lo.x, hi.x)
				} else {
					(lo.y, hi.y)
				};
				let (first, last) = ((from / s - 1e-9).ceil(), (to / s + 1e-9).floor());
				let count = (last - first + 1.0).max(0.0);
				if !first.is_finite() || !last.is_finite() || count > (GRID - lines) as f64 {
					return Err(syntax("grid too fine", cur.rest()));
				}
				let count = count as usize;
				lines += count;
				for i in 0..count {
					let v = (first + i as f64) * s;
					let (a, z) = if axis == 0 {
						(P::new(v, lo.y), P::new(v, hi.y))
					} else {
						(P::new(lo.x, v), P::new(hi.x, v))
					};
					b.segs.push(Seg::Move(ctx.ctm.transform_point2(a)));
					b.segs.push(Seg::Line(ctx.ctm.transform_point2(z)));
				}
			}
			b.pen = None;
			b.cur = Some(t);
			b.base = t.p;
			return Ok(());
		}
		if cur.eat_word("to") {
			let mut ctx = b.ctx.clone();
			if let Some(opts) = cur.options()? {
				self.apply(&mut ctx, opts, false)?;
			}
			let pending = Self::pending(cur)?;
			let from = b.here();
			let t = self.coordinate(cur, b)?;
			let (a, seg, along) = to_path(from, t, &ctx.style);
			b.ensure(a);
			b.segs.push(seg);
			b.pen = seg_end(seg);
			b.last = Some(along);
			b.cur = Some(t);
			b.base = t.p;
			return self.place_all(b, pending);
		}
		if cur.eat_word("edge") {
			let mut ctx = b.ctx.clone();
			ctx.style.pos = None;
			self.apply_style(&mut ctx, "every edge", None, false)?;
			if let Some(opts) = cur.options()? {
				self.apply(&mut ctx, opts, false)?;
			}
			let pending = Self::pending(cur)?;
			let from = b.here();
			let base = b.base;
			let t = self.coordinate(cur, b)?;
			b.base = base;
			let (a, seg, along) = to_path(from, t, &ctx.style);
			for spec in pending {
				self.place(&mut b.after, spec, &ctx, Some(&along), from, Some(0.5))?;
			}
			b.edges.push((vec![Seg::Move(a), seg], ctx.style));
			return Ok(());
		}
		if cur.eat_word("plot") {
			return self.plot(cur, b, false);
		}
		if cur.eat_word("parabola") {
			let bend = if cur.eat_word("bend") {
				Some(self.coordinate(cur, b)?.p)
			} else {
				None
			};
			let from = b.here().p;
			let t = self.coordinate(cur, b)?;
			let vertex = bend.unwrap_or(from);
			b.ensure(from);
			if vertex.distance(from) > 1e-9 {
				b.segs
					.push(quad(from, P::new(f64::midpoint(from.x, vertex.x), vertex.y), vertex));
			}
			b.segs
				.push(quad(vertex, P::new(f64::midpoint(vertex.x, t.p.x), vertex.y), t.p));
			b.pen = Some(t.p);
			b.cur = Some(t);
			b.base = t.p;
			return Ok(());
		}
		Err(syntax("unknown path operation", cur.rest()))
	}

	/// Reads a coordinate (`(…)`, `+(…)`, `++(…)`; `()` is the current
	/// point) as a path reaches it.
	fn coordinate(&self, cur: &mut Cursor<'_>, b: &mut Builder) -> Result<Target, Error> {
		let rel = if cur.eat("++") {
			Some(true)
		} else if cur.eat("+") {
			Some(false)
		} else {
			None
		};
		let inner = cur.group(b'(', b')')?;
		if inner.trim().is_empty() {
			return Ok(b.here());
		}
		let t = match rel {
			None => self.target(inner, &b.ctx)?,
			Some(_) => Target::at(b.base + b.ctx.ctm.transform_vector2(user(inner, &b.ctx)?)),
		};
		if rel != Some(false) {
			b.base = t.p;
		}
		Ok(t)
	}

	/// Reads a control point as written: whether it is relative, and its
	/// text.
	fn raw_coordinate<'a>(cur: &mut Cursor<'a>) -> Result<(bool, &'a str), Error> {
		let rel = cur.eat("++") || cur.eat("+");
		Ok((rel, cur.group(b'(', b')')?))
	}

	/// The canvas point of control point `(rel, text)`, relative to `to`
	/// when `rel`.
	fn relative(&self, (rel, text): (bool, &str), to: P, ctx: &Ctx) -> Result<P, Error> {
		if rel {
			Ok(to + ctx.ctm.transform_vector2(user(text, ctx)?))
		} else {
			Ok(self.target(text, ctx)?.p)
		}
	}

	/// The nodes written between an operation and its target.
	fn pending(cur: &mut Cursor<'_>) -> Result<Vec<NodeSpec>, Error> {
		let mut out = Vec::new();
		loop {
			if cur.eat_word("node") {
				out.push(Self::node_spec(cur, false)?);
			} else if cur.eat_word("coordinate") {
				out.push(Self::node_spec(cur, true)?);
			} else {
				return Ok(out);
			}
		}
	}

	/// Places nodes written between an operation and its target along the
	/// segment it drew (midway unless they say).
	fn place_all(&mut self, b: &mut Builder, pending: Vec<NodeSpec>) -> Result<(), Error> {
		if pending.is_empty() {
			return Ok(());
		}
		let (ctx, last, here) = (b.ctx.clone(), b.last.clone(), b.here());
		for spec in pending {
			self.place(&mut b.after, spec, &ctx, last.as_ref(), here, Some(0.5))?;
		}
		Ok(())
	}

	/// Reads a node (`[opts] (name) at (p) {text}`, in any order before the
	/// text) or, `point`, a coordinate.
	fn node_spec(cur: &mut Cursor<'_>, point: bool) -> Result<NodeSpec, Error> {
		let mut spec = NodeSpec { point, ..NodeSpec::default() };
		loop {
			match cur.peek() {
				Some(b'[') => spec.opts.push(cur.group(b'[', b']')?.to_owned()),
				Some(b'(') => spec.name = Some(cur.group(b'(', b')')?.trim().to_owned()),
				Some(b'{') if !point => {
					spec.text = Some(cur.group(b'{', b'}')?.to_owned());
					return Ok(spec);
				},
				_ if cur.eat_word("at") => spec.at = Some(cur.group(b'(', b')')?.to_owned()),
				_ if !point => return Err(syntax("expected node text", cur.rest())),
				_ => return Ok(spec),
			}
		}
	}

	/// Places node `spec` of a path in `ctx`: at its `at`, else along
	/// `along` at its `pos` (or `default`), else at `here`.
	fn place(
		&mut self,
		out: &mut Vec<Item>,
		spec: NodeSpec,
		ctx: &Ctx,
		along: Option<&Along>,
		here: Target,
		default: Option<f64>,
	) -> Result<(), Error> {
		let mut nctx = ctx.clone();
		nctx.style = ctx.style.for_node();
		self.apply_style(&mut nctx, "every node", None, true)?;
		for opts in &spec.opts {
			self.apply(&mut nctx, opts, true)?;
		}
		if spec.point {
			nctx.style.shape = ShapeKind::Point;
		}
		let on = nctx
			.style
			.pos
			.or(default)
			.and_then(|t| along.map(|a| (a.at(t), a.dir(t))));
		let at = match (&spec.at, on) {
			(Some(at), _) => self.target(at, ctx)?.p,
			(None, Some((p, _))) => p,
			(None, None) => here.p,
		};
		self.node(out, nctx, spec.name, spec.text.as_deref(), at, on.map(|(_, d)| d))?;
		Ok(())
	}

	/// Draws a node into `out` and names it: its outline and text in
	/// `ctx`, at `at` (by its anchor), turned along `along` when sloped.
	pub(crate) fn node(
		&mut self,
		out: &mut Vec<Item>,
		ctx: Ctx,
		name: Option<String>,
		text: Option<&str>,
		at: P,
		along: Option<P>,
	) -> Result<Geom, Error> {
		let st = &ctx.style;
		let mut lin = if st.transform_shape {
			let [a, b, _] = ctx.ctm.to_cols_array_2d();
			DAffine2::from_cols(P::from_array(a), P::from_array(b), P::ZERO)
		} else {
			DAffine2::IDENTITY
		};
		let mut turn = st.node_rotate;
		if st.sloped
			&& let Some(d) = along
		{
			let mut a = angle(d);
			if a > 90.0 {
				a -= 180.0;
			} else if a <= -90.0 {
				a += 180.0;
			}
			turn += a;
		}
		lin = lin
			* DAffine2::from_angle(turn.to_radians())
			* DAffine2::from_scale(P::new(st.node_scale.0, st.node_scale.1));
		let axes = (lin.transform_vector2(P::X), lin.transform_vector2(P::Y));
		let point = st.shape == ShapeKind::Point;
		let text = if point {
			None
		} else {
			Some(typeset(text.unwrap_or_default(), st))
		};
		let mut g = match &text {
			Some(text) => Geom::around(text, st, axes),
			None => Geom::point(P::ZERO),
		};
		let mut anchor = st.anchor.clone();
		if anchor.is_none()
			&& let (Some(left), Some(d)) = (st.auto, along)
		{
			let side = if left { d.perp() } else { -d.perp() };
			anchor = Some(anchor_facing((side.x, side.y)).to_owned());
		}
		let at = match &st.of {
			Some(of) => self.beside(of, st, &mut anchor)?,
			None => at,
		};
		g.place(at + st.node_shift, anchor.as_deref());
		if let Some(name) = name.or_else(|| st.name.clone()) {
			self.nodes.insert(name, g);
		}
		if point {
			return Ok(g);
		}
		let stroke = st.draw.ink(st.color).map(|ink| Stroke::of(st, ink));
		let fill = match st.shade {
			Some(shade) => Some(Fill::Shade(shade, st.fill_opacity)),
			None => st
				.fill
				.ink(st.color)
				.map(|ink| Fill::Ink(ink, st.fill_opacity)),
		};
		if stroke.is_some() || fill.is_some() {
			out.push(Item::Shape(Shape {
				segs: g.outline(st.rounded),
				fill,
				stroke,
				even_odd: false,
			}));
		}
		if let (Some(text), Some(ink)) = (text, st.text.ink(st.color)) {
			out.extend(
				g.text_items(text, ink, st.text_opacity)
					.into_iter()
					.map(Item::Text),
			);
		}
		// `every label` can give the generated node labels of its own.
		for label in &st.labels {
			self.work()?;
			self.nested("labels nested too deep", label, |this| this.label(out, &ctx, &g, label))?;
		}
		Ok(g)
	}

	/// Where a node placed beside another (`right=of a`) goes, setting the
	/// anchor it is placed by.
	fn beside(&self, of: &Of, st: &Style, anchor: &mut Option<String>) -> Result<P, Error> {
		let target = self
			.nodes
			.get(&of.node)
			.ok_or_else(|| syntax("unknown node", &of.node))?;
		let (dx, dy) = of.dist.unwrap_or(st.node_distance);
		let shift = P::new(of.dir.0 * dx, of.dir.1 * dy);
		if of.centers || st.on_grid {
			*anchor = Some("center".to_owned());
			return Ok(target.center + shift);
		}
		let side = anchor_facing((-of.dir.0, -of.dir.1));
		Ok(target.anchor(side).unwrap_or(target.center) + shift)
	}

	/// Draws label `spec` (`[opts]position:text`) of node `g`, drawn in
	/// `ctx`.
	fn label(&mut self, out: &mut Vec<Item>, ctx: &Ctx, g: &Geom, spec: &str) -> Result<(), Error> {
		let mut cur = Cursor::new(scan::unbrace(spec));
		let opts = cur.options()?;
		let rest = cur.rest().trim();
		let (dir, text) = match scan::find_top(rest, ":") {
			Some(at) => {
				let word = rest[..at].trim();
				match placement(word) {
					Some((d, _)) => (P::new(d.0, d.1), &rest[at + 1..]),
					None => match number(word) {
						Ok(deg) => (geom::dir(deg), &rest[at + 1..]),
						Err(_) => (P::Y, rest),
					},
				}
			},
			None => (P::Y, rest),
		};
		let toward =
			g.center + g.axes.0 * dir.x * g.half.x.max(1.0) + g.axes.1 * dir.y * g.half.y.max(1.0);
		let at = g.border_toward(toward);
		let defaults = Style::default();
		let mut lctx = ctx.clone();
		lctx.style = Style {
			shape: defaults.shape,
			inner_sep: defaults.inner_sep,
			min_size: defaults.min_size,
			node_rotate: 0.0,
			..ctx.style.for_node()
		};
		self.apply_style(&mut lctx, "every label", None, true)?;
		if let Some(opts) = opts {
			self.apply(&mut lctx, opts, true)?;
		}
		lctx.style.anchor = Some(anchor_facing((dir.x, dir.y)).to_owned());
		self.node(out, lctx, None, Some(text), at, None)?;
		Ok(())
	}

	/// A `plot` operation (`plot coordinates {…}`, `plot (x, y)`);
	/// `connect`: joined to the current point (`--plot`).
	fn plot(&mut self, cur: &mut Cursor<'_>, b: &mut Builder, connect: bool) -> Result<(), Error> {
		let mut ctx = b.ctx.clone();
		if let Some(opts) = cur.options()? {
			self.apply(&mut ctx, opts, false)?;
		}
		let mut pts = Vec::new();
		if cur.eat_word("coordinates") {
			let list = cur.group(b'{', b'}')?;
			let mut items = Cursor::new(list);
			while items.peek() == Some(b'(') {
				pts.push(self.target(items.group(b'(', b')')?, &ctx)?.p);
			}
		} else if cur.peek() == Some(b'(') {
			let spec = cur.group(b'(', b')')?;
			let st = &ctx.style;
			let ts: Vec<f64> = if let Some(list) = &st.samples_at {
				list_items(list)?
					.iter()
					.map(|t| number(t))
					.collect::<Result<_, _>>()?
			} else {
				let (a, z) = (number(&st.domain.0)?, number(&st.domain.1)?);
				let n = st.samples;
				(0..n)
					.map(|i| a + (z - a) * i as f64 / (n - 1) as f64)
					.collect()
			};
			let var = st.variable.clone();
			for t in ts {
				self.work()?;
				let text = scan::substitute(spec, &var, &format!("({})", fmt_num(t))).into_owned();
				pts.push(self.target(&text, &ctx)?.p);
			}
		} else {
			return Err(syntax("unsupported plot", cur.rest()));
		}
		let (Some(&first), Some(&end)) = (pts.first(), pts.last()) else {
			return Ok(());
		};
		if !ctx.style.only_marks {
			if connect {
				let from = b.here().p;
				b.ensure(from);
				b.segs.push(Seg::Line(first));
			} else {
				b.pen = None;
				b.ensure(first);
			}
			match ctx.style.smooth {
				Some(closed) if pts.len() > 2 => {
					let pieces = smooth(&pts, closed);
					b.segs
						.extend(pieces.iter().map(|p| Seg::Cubic(p[1], p[2], p[3])));
					if closed {
						b.segs.push(Seg::Close);
					}
					b.last = Some(Along::Curve(pieces));
				},
				_ => {
					b.segs.extend(pts[1..].iter().map(|&p| Seg::Line(p)));
					b.last = Some(Along::Line(first, end));
				},
			}
			b.pen = Some(end);
		}
		b.cur = Some(Target::at(end));
		b.base = end;
		if ctx.style.mark.is_some() {
			b.marks.push((pts, ctx.style));
		}
		Ok(())
	}

	/// Draws a built path: the path itself with its arrow tips, its edges,
	/// its plot marks, then its nodes; a clipping path clips the rest of
	/// the scope, a bounding-box path sets the picture's frame.
	fn emit(&mut self, b: Builder) {
		let Builder { ctx, segs, after, edges, marks, .. } = b;
		let st = &ctx.style;
		let mut segs = match st.rounded {
			Some(r) => draw::round_corners(&segs, r),
			None => segs,
		};
		let drawn = segs.iter().any(|s| !matches!(s, Seg::Move(_)));
		if st.bounding_box && drawn {
			let frame = Bounds::of(&segs);
			self.bbox = Some(match self.bbox {
				Some(mut b) => {
					b.union(frame);
					b
				},
				None => frame,
			});
		}
		let clip = (st.clip && drawn).then(|| segs.clone());
		let mut items = Vec::new();
		if drawn {
			items.extend(shape(&mut segs, st));
		}
		for (mut segs, est) in edges {
			items.extend(shape(&mut segs, &est));
		}
		for (pts, mst) in marks {
			let ink = mst.draw.ink(mst.color).unwrap_or(mst.color);
			for p in pts {
				let (segs, filled) = mark(mst.mark.as_deref().unwrap_or("*"), p, mst.mark_size);
				items.push(Item::Shape(Shape {
					segs,
					fill: filled.then_some(Fill::Ink(ink, mst.fill_opacity)),
					stroke: Some(Stroke { dash: None, ..Stroke::of(&mst, ink) }),
					even_odd: false,
				}));
			}
		}
		self.draw(items);
		self.draw(after);
		if let Some(clip) = clip {
			self.clip(clip);
		}
	}
}

/// The end point of `seg`.
const fn seg_end(seg: Seg) -> Option<P> {
	match seg {
		Seg::Move(p) | Seg::Line(p) | Seg::Cubic(_, _, p) => Some(p),
		Seg::Close => None,
	}
}

/// The shapes path `segs` draws in `st`: itself and its arrow tips
/// (shortening it into them).
fn shape(segs: &mut Vec<Seg>, st: &Style) -> Vec<Item> {
	let ink = st.draw.ink(st.color);
	let fill = match st.shade {
		Some(shade) => Some(Fill::Shade(shade, st.fill_opacity)),
		None => st
			.fill
			.ink(st.color)
			.map(|ink| Fill::Ink(ink, st.fill_opacity)),
	};
	if ink.is_none() && fill.is_none() {
		return Vec::new();
	}
	let tips = ink.map_or_default(|ink| draw::tips(segs, st, ink));
	let mut out = vec![Item::Shape(Shape {
		segs: std::mem::take(segs),
		fill,
		stroke: ink.map(|ink| Stroke::of(st, ink)),
		even_odd: st.even_odd,
	})];
	out.extend(tips.into_iter().map(Item::Shape));
	out
}
