//! The interpreter: runs a picture's statements (paths, scopes, `\foreach`,
//! macro and style definitions) into the display list, resolving options
//! into styles and transformations.

use std::borrow::Cow;

use stencil_color::xcolor;
use stencil_hash::HashMap;
use stencil_math::DAffine2;

use crate::{
	Error,
	coord::{number, user},
	draw::{Bounds, Item},
	expr,
	geom::{P, Seg},
	node::{Geom, size_factor},
	scan::{self, Cursor},
	style::{
		self, CM, Ink, Of, Shading, ShapeKind, Style, Use, arrows, default_tip, named_dash,
		named_opacity, named_width, placement,
	},
	syntax,
};

/// Operations per picture, including loop rounds and generated labels.
const WORK: usize = 20_000;
/// Deepest nesting of styles, labels and `\foreach` bodies.
const DEPTH: usize = 32;

/// The options in force: the style, the transformation and the units.
#[derive(Clone, Debug)]
pub(crate) struct Ctx {
	/// What is drawn with.
	pub style: Style,
	/// User space (points) to canvas.
	pub ctm:   DAffine2,
	/// The x, y and z unit vectors, in points.
	pub units: [P; 3],
}

impl Default for Ctx {
	fn default() -> Self {
		Self {
			style: Style::default(),
			ctm:   DAffine2::IDENTITY,
			units: [P::new(CM, 0.0), P::new(0.0, CM), P::new(-0.385 * CM, -0.385 * CM)],
		}
	}
}

impl Ctx {
	/// The user-space vector of coordinate component `v` along axis `axis`
	/// (0 x, 1 y, 2 z): a length along the canvas axis, a number in units.
	pub fn along(&self, axis: usize, v: expr::Value) -> P {
		if !v.dim {
			return self.units[axis] * v.value;
		}
		match axis {
			0 => P::new(v.value, 0.0),
			1 => P::new(0.0, v.value),
			_ => self.units[2] * (v.value / CM),
		}
	}
}

/// A level of the scope stack.
struct Frame {
	/// The options in force.
	ctx:   Ctx,
	/// What it drew.
	items: Vec<Item>,
	/// The path clipping what it draws, if any.
	clip:  Option<Vec<Seg>>,
	/// Opened by a scope (`\begin{scope}`, `{`), not by a `\clip`, which
	/// ends with its scope.
	scope: bool,
}

/// A defined style: its body and the default of its `#1`.
struct Def {
	name:    String,
	body:    String,
	default: Option<String>,
}

/// The interpreter's state.
pub(crate) struct Interp {
	/// Named nodes and coordinates.
	pub nodes: HashMap<String, Geom>,
	/// Macros (`\def`, `\newcommand`, `\pgfmathsetmacro`) by name.
	macros:    Vec<(String, String)>,
	/// Styles (`name/.style`, `\tikzstyle`).
	styles:    Vec<Def>,
	/// Colors defined by name.
	colors:    Vec<(String, Ink)>,
	/// The scope stack; the first is the picture's.
	frames:    Vec<Frame>,
	/// The bounding box a path set (`\useasboundingbox`).
	pub bbox:  Option<Bounds>,
	/// Operations run so far.
	work:      usize,
	/// Nesting of styles, labels and loop bodies.
	depth:     usize,
}

#[test]
fn generated_labels_and_pins_spend_the_remaining_picture_work() {
	let mut picture = Interp::new(None).unwrap();
	// One statement, one node and room for just one generated label.
	picture.work = WORK - 3;
	assert!(picture.run(r"\node[label=above:A] {};").is_ok());

	let mut picture = Interp::new(None).unwrap();
	picture.work = WORK - 3;
	assert!(matches!(
		picture.run(r"\node[label=above:A,pin=below:B] {};"),
		Err(Error::Syntax { what: "too much to draw", .. })
	));
}

/// `text` with its runs of whitespace as single spaces.
fn squash(text: &str) -> Cow<'_, str> {
	let text = text.trim();
	if !text.contains(|c: char| c.is_whitespace() && c != ' ') && !text.contains("  ") {
		return Cow::Borrowed(text);
	}
	Cow::Owned(text.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// `v` as pgf writes a number: integers without a point, others to six
/// places, float noise dropped.
pub(crate) fn fmt_num(v: f64) -> String {
	let r = (v * 1e6).round() / 1e6;
	if r.fract() == 0.0 && r.abs() < 1e15 {
		(r as i64).to_string()
	} else {
		let mut s = format!("{r:.6}");
		while s.ends_with('0') {
			s.pop();
		}
		s
	}
}

impl Interp {
	/// A picture with options `opts` (the `tikzpicture`'s).
	pub fn new(opts: Option<&str>) -> Result<Self, Error> {
		let builtin = |name: &str, body: &str| Def {
			name:    name.to_owned(),
			body:    body.to_owned(),
			default: None,
		};
		let mut interp = Self {
			nodes:  HashMap::default(),
			macros: Vec::new(),
			styles: vec![
				builtin("help lines", "color=gray,line width=0.2pt"),
				builtin("every edge", "draw"),
			],
			colors: Vec::new(),
			frames: vec![Frame { ctx: Ctx::default(), items: Vec::new(), clip: None, scope: true }],
			bbox:   None,
			work:   0,
			depth:  0,
		};
		if let Some(opts) = opts {
			let mut ctx = interp.ctx().clone();
			interp.apply(&mut ctx, opts, false)?;
			interp.frame().ctx = ctx;
		}
		Ok(interp)
	}

	/// The innermost frame.
	fn frame(&mut self) -> &mut Frame {
		self.frames.last_mut().expect("the picture's frame stays")
	}

	/// The options in force.
	pub fn ctx(&self) -> &Ctx {
		&self.frames.last().expect("the picture's frame stays").ctx
	}

	/// Appends drawn items to the innermost frame.
	pub fn draw(&mut self, items: impl IntoIterator<Item = Item>) {
		self.frame().items.extend(items);
	}

	/// Clips what the rest of the current scope draws by `clip`.
	pub fn clip(&mut self, clip: Vec<Seg>) {
		let ctx = self.ctx().clone();
		self
			.frames
			.push(Frame { ctx, items: Vec::new(), clip: Some(clip), scope: false });
	}

	/// Counts one unit of work.
	///
	/// # Errors
	/// The picture ran past [`WORK`].
	pub const fn work(&mut self) -> Result<(), Error> {
		self.work += 1;
		if self.work > WORK {
			return Err(Error::Syntax { what: "too much to draw", near: String::new() });
		}
		Ok(())
	}

	/// Closes the innermost frame into its parent.
	fn pop(&mut self) {
		if self.frames.len() < 2 {
			return;
		}
		let frame = self.frames.pop().expect("checked above");
		let parent = self.frame();
		match frame.clip {
			Some(clip) => parent.items.push(Item::Clip { clip, items: frame.items }),
			None => parent.items.extend(frame.items),
		}
	}

	/// Ends the innermost scope (and the clips inside it).
	fn end_scope(&mut self) {
		while self.frames.len() > 1 {
			let scope = self.frames.last().is_some_and(|f| f.scope);
			self.pop();
			if scope {
				break;
			}
		}
	}

	/// Opens a scope with options `opts`.
	fn begin_scope(&mut self, opts: Option<&str>) -> Result<(), Error> {
		let mut ctx = self.ctx().clone();
		if let Some(opts) = opts {
			self.apply(&mut ctx, opts, false)?;
		}
		self
			.frames
			.push(Frame { ctx, items: Vec::new(), clip: None, scope: true });
		Ok(())
	}

	/// Everything drawn, the scopes closed.
	pub fn finish(mut self) -> Vec<Item> {
		while self.frames.len() > 1 {
			self.pop();
		}
		self.frames.pop().map_or_default(|f| f.items)
	}

	/// `text` with the macros defined so far expanded.
	pub fn expand<'t>(&self, text: &'t str) -> Cow<'t, str> {
		if self.macros.is_empty() || !text.contains('\\') {
			return Cow::Borrowed(text);
		}
		let mut cur = Cow::Borrowed(text);
		for _ in 0..8 {
			let mut changed = false;
			for (name, value) in self.macros.iter().rev() {
				let next = match scan::substitute(&cur, name, value) {
					Cow::Owned(next) => next,
					Cow::Borrowed(_) => continue,
				};
				cur = Cow::Owned(next);
				changed = true;
			}
			if !changed {
				break;
			}
		}
		cur
	}

	/// Defines macro `name` as `value`.
	fn define_macro(&mut self, name: &str, value: String) {
		let name = name.trim().trim_start_matches('\\').to_owned();
		self.macros.retain(|(n, _)| *n != name);
		self.macros.push((name, value));
	}

	/// Runs one level of nested input, sharing the depth limit across kinds.
	pub(crate) fn nested(
		&mut self,
		what: &'static str,
		input: &str,
		run: impl FnOnce(&mut Self) -> Result<(), Error>,
	) -> Result<(), Error> {
		if self.depth >= DEPTH {
			return Err(syntax(what, input));
		}
		self.depth += 1;
		let result = run(self);
		self.depth -= 1;
		result
	}

	/// Runs the statements of `body`.
	pub fn run(&mut self, body: &str) -> Result<(), Error> {
		self.nested("nested too deep", body, |this| this.statements(&mut Cursor::new(body)))
	}

	fn statements(&mut self, cur: &mut Cursor<'_>) -> Result<(), Error> {
		while !cur.at_end() {
			self.work()?;
			if cur.eat("{") {
				self.begin_scope(None)?;
				continue;
			}
			if cur.eat("}") {
				self.end_scope();
				continue;
			}
			if cur.eat(";") {
				continue;
			}
			let Some(name) = cur.control_word() else {
				// Stray text: skip to the next command.
				let rest = cur.rest();
				let first = rest.chars().next().map_or(1, char::len_utf8);
				cur.pos += rest[first..]
					.find(['\\', '{', '}', ';'])
					.map_or(rest.len(), |at| at + first);
				continue;
			};
			match name {
				"draw" | "fill" | "filldraw" | "path" | "shade" | "shadedraw" | "clip" | "node"
				| "coordinate" | "useasboundingbox" | "pattern" => {
					let text = cur.statement();
					let text = self.expand(text).into_owned();
					self.path(name, &text)?;
				},
				"matrix" | "pic" | "graph" | "datavisualization" | "addplot" => {
					cur.statement();
				},
				"foreach" => self.foreach(cur)?,
				"begin" => {
					let env = cur.group(b'{', b'}')?.trim();
					let opts = cur.options()?;
					match env {
						"scope" | "tikzpicture" | "pgfonlayer" | "pgfinterruptboundingbox" => {
							self.begin_scope(opts)?;
						},
						_ => {},
					}
				},
				"end" => {
					let env = cur.group(b'{', b'}')?.trim();
					if matches!(env, "scope" | "tikzpicture" | "pgfonlayer" | "pgfinterruptboundingbox")
					{
						self.end_scope();
					}
				},
				"tikzset" | "pgfkeys" => {
					let opts = cur.group(b'{', b'}')?;
					let mut ctx = self.ctx().clone();
					self.apply(&mut ctx, opts, false)?;
					self.frame().ctx = ctx;
				},
				"tikzstyle" => {
					let name = cur.group(b'{', b'}')?.to_owned();
					let append = cur.eat("+");
					if !cur.eat("=") {
						return Err(syntax("expected `=`", cur.rest()));
					}
					let body = cur.options()?.unwrap_or_default();
					self.define_style(&name, if append { "append style" } else { "style" }, Some(body));
				},
				"def" | "gdef" | "edef" | "xdef" => {
					let name = cur.argument()?;
					// Macros with parameters (`#1`) are not kept.
					let params = cur.rest().trim_start().starts_with('#');
					let rest = cur.rest();
					cur.pos += rest
						.find('{')
						.ok_or_else(|| syntax("expected a body", rest))?;
					let body = cur.group(b'{', b'}')?;
					if !params {
						let body = self.expand(body).into_owned();
						self.define_macro(name, body);
					}
				},
				"newcommand" | "renewcommand" | "providecommand" => {
					cur.eat("*");
					let name = scan::unbrace(cur.argument()?).to_owned();
					let params = cur.options()?.is_some_and(|n| n.trim() != "0");
					cur.options()?;
					let body = cur.argument()?;
					if !params {
						let body = self.expand(body).into_owned();
						self.define_macro(&name, body);
					}
				},
				"pgfmathsetmacro" | "pgfmathtruncatemacro" => {
					let truncate = name == "pgfmathtruncatemacro";
					let name = scan::unbrace(cur.argument()?).to_owned();
					let value = expr::eval(&self.expand(cur.argument()?))?;
					let mut text = if truncate {
						fmt_num(value.value.trunc())
					} else {
						fmt_num(value.value)
					};
					if value.dim {
						text.push_str("pt");
					}
					self.define_macro(&name, text);
				},
				"colorlet" => {
					let name = cur.group(b'{', b'}')?.trim().to_owned();
					let spec = cur.group(b'{', b'}')?;
					if let Some(ink) = Ink::parse(spec, &self.colors) {
						self.colors.push((name, ink));
					}
				},
				"definecolor" => {
					let name = cur.group(b'{', b'}')?.trim().to_owned();
					let model = cur.group(b'{', b'}')?;
					let spec = cur.group(b'{', b'}')?;
					if let Some(c) = xcolor::parse(Some(model), spec) {
						self.colors.push((name, Ink::Rgba(c)));
					}
				},
				_ => {
					// An unknown command: skip its arguments.
					while matches!(cur.peek(), Some(b'{' | b'[')) {
						if cur.peek() == Some(b'{') {
							cur.group(b'{', b'}')?;
						} else {
							cur.group(b'[', b']')?;
						}
					}
				},
			}
		}
		Ok(())
	}

	/// Runs a statement-level `\foreach` (its head read next by `cur`).
	fn foreach(&mut self, cur: &mut Cursor<'_>) -> Result<(), Error> {
		let (vars, opts, list) = self.foreach_head(cur)?;
		cur.skip_ws();
		let start = cur.pos;
		let body = if cur.peek() == Some(b'{') {
			cur.group(b'{', b'}')?
		} else {
			skip_unit(cur)?;
			&cur.src[start..cur.pos]
		};
		for bindings in iterations(&vars, opts, &list)? {
			self.work()?;
			let mut text = Cow::Borrowed(body);
			for (name, value) in &bindings {
				text = Cow::Owned(scan::substitute(&text, name, value).into_owned());
			}
			self.run(&text)?;
		}
		Ok(())
	}

	/// Reads a `\foreach` head after the command: its variables, options
	/// and list (expanded).
	pub fn foreach_head<'a>(
		&self,
		cur: &mut Cursor<'a>,
	) -> Result<(Vec<&'a str>, Option<&'a str>, String), Error> {
		let mut vars = Vec::new();
		loop {
			let var = cur
				.control_word()
				.ok_or_else(|| syntax("expected a variable", cur.rest()))?;
			vars.push(var);
			if !cur.eat("/") {
				break;
			}
		}
		let mut opts = cur.options()?;
		if !cur.eat_word("in") {
			return Err(syntax("expected `in`", cur.rest()));
		}
		let list = if cur.peek() == Some(b'{') {
			self.expand(cur.group(b'{', b'}')?).into_owned()
		} else {
			let start = cur.pos;
			cur.control_word()
				.ok_or_else(|| syntax("expected a list", cur.rest()))?;
			let name = &cur.src[start..cur.pos];
			scan::unbrace(&self.expand(name)).to_owned()
		};
		if opts.is_none() {
			opts = cur.options()?;
		}
		Ok((vars, opts, list))
	}

	/// Defines style `name` through handler `handler` (`style`, `append
	/// style`, `default`) with `value`.
	fn define_style(&mut self, name: &str, handler: &str, value: Option<&str>) {
		let name = squash(name).into_owned();
		let value = value.map_or_default(scan::unbrace);
		let existing = self.styles.iter().rposition(|d| d.name == name);
		match handler.trim() {
			"style" | "estyle" => {
				let default = existing.and_then(|at| self.styles[at].default.clone());
				self.styles.retain(|d| d.name != name);
				self
					.styles
					.push(Def { name, body: value.to_owned(), default });
			},
			"append style" | "prefix style" => match existing {
				Some(at) => {
					let body = &mut self.styles[at].body;
					if handler.trim() == "append style" {
						body.push(',');
						body.push_str(value);
					} else {
						*body = format!("{value},{body}");
					}
				},
				None => self
					.styles
					.push(Def { name, body: value.to_owned(), default: None }),
			},
			"default" => match existing {
				Some(at) => self.styles[at].default = Some(value.to_owned()),
				None => {
					self
						.styles
						.push(Def { name, body: String::new(), default: Some(value.to_owned()) });
				},
			},
			_ => {},
		}
	}

	/// Applies style `name` (with argument `value` for its `#1`) when it is
	/// defined; whether it was.
	pub fn apply_style(
		&mut self,
		ctx: &mut Ctx,
		name: &str,
		value: Option<&str>,
		node: bool,
	) -> Result<bool, Error> {
		let Some(def) = self.styles.iter().rev().find(|d| d.name == name) else {
			return Ok(false);
		};
		let arg = value.map(str::to_owned).or_else(|| def.default.clone());
		let body = match arg {
			Some(arg) if def.body.contains("#1") => def.body.replace("#1", &arg),
			_ => def.body.clone(),
		};
		self.apply(ctx, &body, node)?;
		Ok(true)
	}

	/// The ink color specification `spec` names.
	fn ink(&self, spec: &str) -> Option<Ink> {
		Ink::parse(scan::unbrace(spec), &self.colors)
	}

	/// How `spec` (`none`, a color) colors a stroke or fill.
	fn use_of(&self, spec: &str) -> Use {
		match spec.trim() {
			"none" => Use::Off,
			spec => self.ink(spec).map_or(Use::Current, Use::Ink),
		}
	}

	/// Applies option list `opts` to `ctx`; `node`: to a node (its own
	/// transformations turn and scale it rather than the picture).
	pub fn apply(&mut self, ctx: &mut Ctx, opts: &str, node: bool) -> Result<(), Error> {
		self.nested("styles nested too deep", opts, |this| {
			scan::split_top(opts, b',')
				.into_iter()
				.try_for_each(|item| this.key(ctx, item, node))
		})
	}

	/// Applies one option.
	#[expect(clippy::too_many_lines, reason = "one arm per TikZ key")]
	fn key(&mut self, ctx: &mut Ctx, item: &str, node: bool) -> Result<(), Error> {
		let (key, value) = match scan::find_top(item, "=") {
			Some(at) => (squash(&item[..at]), Some(scan::unbrace(&item[at + 1..]))),
			None => (squash(item), None),
		};
		if let Some((name, handler)) = key.split_once("/.") {
			self.define_style(name, handler, value);
			return Ok(());
		}
		let key = key.as_ref();
		let st = &mut ctx.style;
		match (key, value) {
			("draw", None) => st.draw = Use::Current,
			("draw", Some(v)) => st.draw = self.use_of(v),
			("fill", None) => st.fill = Use::Current,
			("fill", Some(v)) => st.fill = self.use_of(v),
			("color", Some(v)) => {
				if let Some(ink) = self.ink(v) {
					st.color = ink;
				}
			},
			("text", Some(v)) => st.text = self.use_of(v),
			("line width", Some(v)) => st.line_width = number(v)?.max(0.0),
			("dash pattern" | "dash", Some(v)) => st.dash = dash_pattern(v)?,
			("dash phase", Some(v)) => st.dash_phase = number(v)?,
			("line cap", Some(v)) => {
				st.cap = match v {
					"round" => "round",
					"rect" => "square",
					_ => "butt",
				};
			},
			("line join", Some(v)) => {
				st.join = match v {
					"round" => "round",
					"bevel" => "bevel",
					_ => "miter",
				};
			},
			("opacity", Some(v)) => {
				let o = number(v)?.clamp(0.0, 1.0);
				(st.draw_opacity, st.fill_opacity, st.text_opacity) = (o, o, o);
			},
			("draw opacity", Some(v)) => st.draw_opacity = number(v)?.clamp(0.0, 1.0),
			("fill opacity", Some(v)) => st.fill_opacity = number(v)?.clamp(0.0, 1.0),
			("text opacity", Some(v)) => st.text_opacity = number(v)?.clamp(0.0, 1.0),
			("rounded corners", v) => st.rounded = Some(v.map_or(Ok(4.0), number)?),
			("sharp corners", None) => st.rounded = None,
			("even odd rule", None) => st.even_odd = true,
			("nonzero rule", None) => st.even_odd = false,
			("arrows", Some(v)) => {
				if let Some((start, end)) = arrows(v) {
					(st.start_tips, st.end_tips) = (start, end);
				}
			},
			(">", Some(v)) => {
				if let Some(tip) = default_tip(v) {
					st.tip = tip;
				}
			},
			("shorten >", Some(v)) => st.shorten.1 = number(v)?,
			("shorten <", Some(v)) => st.shorten.0 = number(v)?,
			("shade", None) => {
				if st.shade.is_none() {
					st.shade = Some(Shading::Axis {
						from:       Ink::Rgba(stencil_color::Rgba8([255, 255, 255, 255])),
						mid:        None,
						to:         Ink::Rgba(stencil_color::Rgba8([128, 128, 128, 255])),
						horizontal: false,
					});
				}
			},
			("shading", Some(v)) => {
				let color = shade_color(st.shade.as_ref());
				st.shade = Some(match v {
					"ball" => Shading::Ball(color),
					"radial" => Shading::Radial { inner: color, outer: WHITE },
					_ => Shading::Axis {
						from:       WHITE,
						mid:        None,
						to:         color,
						horizontal: false,
					},
				});
			},
			(
				"left color" | "right color" | "top color" | "bottom color" | "middle color",
				Some(v),
			) => {
				if let Some(ink) = self.ink(v) {
					st.shade = Some(axis(st.shade, key, ink));
				}
			},
			("inner color" | "outer color", Some(v)) => {
				if let Some(ink) = self.ink(v) {
					let (mut inner, mut outer) = match st.shade {
						Some(Shading::Radial { inner, outer }) => (inner, outer),
						_ => (WHITE, WHITE),
					};
					if key == "inner color" {
						inner = ink;
					} else {
						outer = ink;
					}
					st.shade = Some(Shading::Radial { inner, outer });
				}
			},
			("ball color", Some(v)) => {
				if let Some(ink) = self.ink(v) {
					st.shade = Some(Shading::Ball(ink));
				}
			},
			("scale", Some(v)) => {
				let s = number(v)?;
				transform(
					ctx,
					node,
					|st| st.node_scale = (st.node_scale.0 * s, st.node_scale.1 * s),
					|| DAffine2::from_scale(P::splat(s)),
				);
			},
			("xscale", Some(v)) => {
				let s = number(v)?;
				transform(
					ctx,
					node,
					|st| st.node_scale.0 *= s,
					|| DAffine2::from_scale(P::new(s, 1.0)),
				);
			},
			("yscale", Some(v)) => {
				let s = number(v)?;
				transform(
					ctx,
					node,
					|st| st.node_scale.1 *= s,
					|| DAffine2::from_scale(P::new(1.0, s)),
				);
			},
			("rotate", Some(v)) => {
				let deg = number(v)?;
				transform(
					ctx,
					node,
					|st| st.node_rotate += deg,
					|| DAffine2::from_angle(deg.to_radians()),
				);
			},
			("xslant", Some(v)) => {
				let k = number(v)?;
				ctx.ctm *= DAffine2::from_cols(P::X, P::new(k, 1.0), P::ZERO);
			},
			("yslant", Some(v)) => {
				let k = number(v)?;
				ctx.ctm *= DAffine2::from_cols(P::new(1.0, k), P::Y, P::ZERO);
			},
			("xshift" | "yshift", Some(v)) => {
				let d = number(v)?;
				let by = if key == "xshift" {
					P::new(d, 0.0)
				} else {
					P::new(0.0, d)
				};
				shift(ctx, by, node);
			},
			("shift", Some(v)) => {
				let inner = v
					.trim()
					.strip_prefix('(')
					.and_then(|t| t.strip_suffix(')'))
					.unwrap_or(v);
				let p = self.target(inner, ctx)?.p;
				let by = ctx.ctm.inverse().transform_point2(p);
				shift(ctx, by, node);
			},
			("rotate around", Some(v)) => {
				let (deg, about) = v.split_once(':').ok_or_else(|| syntax("expected `:`", v))?;
				let deg = number(deg)?;
				let about = about.trim();
				let about = about
					.strip_prefix('(')
					.and_then(|t| t.strip_suffix(')'))
					.unwrap_or(about);
				let c = ctx
					.ctm
					.inverse()
					.transform_point2(self.target(about, ctx)?.p);
				ctx.ctm = ctx.ctm
					* DAffine2::from_translation(c)
					* DAffine2::from_angle(deg.to_radians())
					* DAffine2::from_translation(-c);
			},
			("x" | "y" | "z", Some(v)) => {
				let axis = match key {
					"x" => 0,
					"y" => 1,
					_ => 2,
				};
				ctx.units[axis] = if v.trim_start().starts_with('(') {
					let inner = v.trim().trim_start_matches('(').trim_end_matches(')');
					let base = Ctx { ctm: DAffine2::IDENTITY, ..ctx.clone() };
					user(inner, &base)?
				} else {
					let val = expr::eval(v)?;
					let len = if val.dim { val.value } else { val.value * CM };
					match axis {
						0 => P::new(len, 0.0),
						1 => P::new(0.0, len),
						_ => P::splat(-0.385 * len),
					}
				};
			},
			("transform shape", None) => st.transform_shape = true,
			("shape", Some(v)) => {
				if let Some(kind) = ShapeKind::named(v) {
					st.shape = kind;
				}
			},
			("inner sep", Some(v)) => {
				let s = number(v)?;
				st.inner_sep = (s, s);
			},
			("inner xsep", Some(v)) => st.inner_sep.0 = number(v)?,
			("inner ysep", Some(v)) => st.inner_sep.1 = number(v)?,
			("minimum size", Some(v)) => {
				let s = number(v)?;
				st.min_size = (s, s);
			},
			("minimum width", Some(v)) => st.min_size.0 = number(v)?,
			("minimum height", Some(v)) => st.min_size.1 = number(v)?,
			("align", Some(v)) => {
				st.align = match v {
					"left" | "flush left" => -1,
					"right" | "flush right" => 1,
					_ => 0,
				};
			},
			("anchor", Some(v)) => st.anchor = Some(v.to_owned()),
			("font", Some(v)) => font(st, v),
			("name", Some(v)) => st.name = Some(v.to_owned()),
			("label" | "pin", Some(v)) => st.labels.push(v.to_owned()),
			("node distance", Some(v)) => st.node_distance = pair(v)?,
			("on grid", None) => st.on_grid = true,
			("pos", Some(v)) => st.pos = Some(number(v)?),
			("midway", None) => st.pos = Some(0.5),
			("near start", None) => st.pos = Some(0.25),
			("near end", None) => st.pos = Some(0.75),
			("very near start", None) => st.pos = Some(0.125),
			("very near end", None) => st.pos = Some(0.875),
			("at start", None) => st.pos = Some(0.0),
			("at end", None) => st.pos = Some(1.0),
			("sloped", None) => st.sloped = true,
			("auto", v) => st.auto = Some(v != Some("right")),
			("swap" | "'", None) => st.auto = st.auto.map(|left| !left),
			("bend left", v) => st.bend = Some(v.map_or(Ok(30.0), number)?),
			("bend right", v) => st.bend = Some(-v.map_or(Ok(30.0), number)?),
			("out", Some(v)) => st.out = Some(number(v)?),
			("in", Some(v)) => st.in_ = Some(number(v)?),
			("looseness" | "in looseness" | "out looseness", Some(v)) => st.looseness = number(v)?,
			("loop" | "loop above", None) => st.looped = Some((105.0, 75.0)),
			("loop below", None) => st.looped = Some((285.0, 255.0)),
			("loop left", None) => st.looped = Some((195.0, 165.0)),
			("loop right", None) => st.looped = Some((15.0, -15.0)),
			("radius", Some(v)) => st.radius = (Some(v.to_owned()), Some(v.to_owned())),
			("x radius", Some(v)) => st.radius.0 = Some(v.to_owned()),
			("y radius", Some(v)) => st.radius.1 = Some(v.to_owned()),
			("start angle", Some(v)) => st.arc.0 = Some(number(v)?),
			("end angle", Some(v)) => st.arc.1 = Some(number(v)?),
			("delta angle", Some(v)) => st.arc.2 = Some(number(v)?),
			("step" | "xstep" | "ystep", Some(v)) => {
				let steps = if v.trim_start().starts_with('(') {
					let inner = v.trim().trim_start_matches('(').trim_end_matches(')');
					let base = Ctx { ctm: DAffine2::IDENTITY, ..ctx.clone() };
					let u = user(inner, &base)?;
					((u.x.abs(), true), (u.y.abs(), true))
				} else {
					let val = expr::eval(v)?;
					((val.value, val.dim), (val.value, val.dim))
				};
				let st = &mut ctx.style;
				match key {
					"xstep" => st.step.0 = steps.0,
					"ystep" => st.step.1 = steps.1,
					_ => st.step = steps,
				}
			},
			("domain", Some(v)) => {
				let at = scan::find_top(v, ":").ok_or_else(|| syntax("expected `:`", v))?;
				st.domain = (v[..at].trim().to_owned(), v[at + 1..].trim().to_owned());
			},
			("samples", Some(v)) => st.samples = (number(v)?.round() as usize).clamp(2, 10_000),
			("samples at", Some(v)) => st.samples_at = Some(v.to_owned()),
			("variable", Some(v)) => v
				.trim()
				.trim_start_matches('\\')
				.clone_into(&mut st.variable),
			("smooth", None) => st.smooth = Some(false),
			("smooth cycle", None) => st.smooth = Some(true),
			("sharp plot", None) => st.smooth = None,
			("mark", Some(v)) => st.mark = (v != "none").then(|| v.to_owned()),
			("mark size", Some(v)) => st.mark_size = number(v)?,
			("only marks", None) => st.only_marks = true,
			("clip", None) => st.clip = true,
			("use as bounding box", None) => st.bounding_box = true,
			(
				"above of" | "below of" | "left of" | "right of" | "above left of" | "above right of"
				| "below left of" | "below right of",
				Some(v),
			) => {
				let word = key.strip_suffix(" of").unwrap_or(key);
				if let Some((dir, _)) = placement(word) {
					st.of = Some(Of { dir, dist: None, node: v.to_owned(), centers: true });
				}
			},
			(word, value) if placement(word).is_some() => {
				let (dir, anchor) = placement(word).expect("checked by the guard");
				place(st, dir, anchor, value)?;
			},
			(key, value) => {
				if self.apply_style(ctx, key, value, node)? {
					return Ok(());
				}
				let st = &mut ctx.style;
				if value.is_some() {
					return Ok(());
				}
				if let Some(kind) = ShapeKind::named(key) {
					st.shape = kind;
				} else if let Some(width) = named_width(key) {
					st.line_width = width;
				} else if let Some(dash) = named_dash(key) {
					st.dash = (!dash.is_empty()).then_some(dash);
				} else if let Some(o) = named_opacity(key) {
					(st.draw_opacity, st.fill_opacity, st.text_opacity) = (o, o, o);
				} else if let Some(ink) = self.ink(key) {
					st.color = ink;
				} else if let Some((start, end)) = arrows(key) {
					(st.start_tips, st.end_tips) = (start, end);
				}
			},
		}
		Ok(())
	}
}

/// Shifts `ctx` by user-space vector `by`: the picture, or (`node`) a node.
fn shift(ctx: &mut Ctx, by: P, node: bool) {
	if node {
		ctx.style.node_shift += ctx.ctm.transform_vector2(by);
	} else {
		ctx.ctm *= DAffine2::from_translation(by);
	}
}

/// A length pair written `y and x` (TikZ's order), or one length for both,
/// as (x, y).
fn pair(v: &str) -> Result<(f64, f64), Error> {
	if let Some((y, x)) = v.split_once(" and ") {
		Ok((number(x)?, number(y)?))
	} else {
		let d = number(v)?;
		Ok((d, d))
	}
}

/// The variable bindings of each round of a `\foreach` over `list` with
/// options `opts` (`count`, `evaluate`, `remember`).
pub(crate) fn iterations(
	vars: &[&str],
	opts: Option<&str>,
	list: &str,
) -> Result<Vec<Vec<(String, String)>>, Error> {
	let items = list_items(list)?;
	let mut count: Option<(String, i64)> = None;
	let mut evaluate = Vec::new();
	let mut remember: Option<(String, String, String)> = None;
	for opt in opts.map_or_default(|o| scan::split_top(o, b',')) {
		let Some((key, value)) = opt.split_once('=') else {
			continue;
		};
		let value = value.trim();
		match key.trim() {
			"count" => {
				let (var, from) = value.split_once(" from ").unwrap_or((value, "1"));
				let from = number(from)? as i64;
				count = Some((var.trim().trim_start_matches('\\').to_owned(), from));
			},
			"evaluate" => {
				let (var, rest) = value.split_once(" as ").unwrap_or((value, ""));
				let (target, using) = rest.split_once(" using ").unwrap_or((rest, ""));
				let var = var.trim().trim_start_matches('\\').to_owned();
				let target = target.trim().trim_start_matches('\\');
				let target = if target.is_empty() {
					var.clone()
				} else {
					target.to_owned()
				};
				let using = if using.trim().is_empty() {
					format!("\\{var}")
				} else {
					using.trim().to_owned()
				};
				evaluate.push((target, using));
			},
			"remember" => {
				let (var, rest) = value.split_once(" as ").unwrap_or((value, ""));
				let (last, initially) = rest
					.split_once("(initially")
					.map_or((rest, "0"), |(last, init)| {
						(last, init.trim().trim_end_matches(')').trim())
					});
				remember = Some((
					var.trim().trim_start_matches('\\').to_owned(),
					last.trim().trim_start_matches('\\').to_owned(),
					initially.to_owned(),
				));
			},
			_ => {},
		}
	}
	let mut last = remember.as_ref().map(|(_, _, init)| init.clone());
	let mut rounds = Vec::with_capacity(items.len());
	for (i, item) in items.iter().enumerate() {
		let values = if vars.len() > 1 {
			scan::split_top(item, b'/')
		} else {
			vec![item.as_str()]
		};
		let mut bindings: Vec<(String, String)> = vars
			.iter()
			.enumerate()
			.map(|(k, var)| {
				let value = values
					.get(k)
					.or_else(|| values.last())
					.copied()
					.unwrap_or_default();
				((*var).to_owned(), scan::unbrace(value).to_owned())
			})
			.collect();
		if let Some((var, from)) = &count {
			bindings.push((var.clone(), (from + i as i64).to_string()));
		}
		for (target, using) in &evaluate {
			let mut text = Cow::Borrowed(using.as_str());
			for (name, value) in &bindings {
				text = Cow::Owned(scan::substitute(&text, name, value).into_owned());
			}
			let value = expr::eval(&text)?;
			bindings.retain(|(n, _)| n != target);
			bindings.push((target.clone(), fmt_num(value.value)));
		}
		if let Some((var, name, _)) = &remember {
			bindings.push((name.clone(), last.clone().unwrap_or_default()));
			last = bindings
				.iter()
				.find(|(n, _)| n == var)
				.map(|(_, v)| v.clone());
		}
		rounds.push(bindings);
	}
	Ok(rounds)
}

/// White, the color a shading's side takes until set.
const WHITE: Ink = Ink::Rgba(stencil_color::Rgba8([255, 255, 255, 255]));

/// The color shading `shade` mainly shows, for switching its kind.
const fn shade_color(shade: Option<&Shading>) -> Ink {
	match shade {
		Some(Shading::Axis { to, .. }) => *to,
		Some(Shading::Radial { inner, .. }) => *inner,
		Some(Shading::Ball(ink)) => *ink,
		None => Ink::Rgba(stencil_color::Rgba8([128, 128, 128, 255])),
	}
}

/// Axis shading `shade` with the color `key` names (`left color`, …) set
/// to `ink`.
fn axis(shade: Option<Shading>, key: &str, ink: Ink) -> Shading {
	let (mut from, mut mid, mut to, mut horizontal) = match shade {
		Some(Shading::Axis { from, mid, to, horizontal }) => (from, mid, to, horizontal),
		_ => (WHITE, None, WHITE, false),
	};
	match key {
		"left color" => (from, horizontal) = (ink, true),
		"right color" => (to, horizontal) = (ink, true),
		"bottom color" => (from, horizontal) = (ink, false),
		"top color" => (to, horizontal) = (ink, false),
		_ => mid = Some(ink),
	}
	Shading::Axis { from, mid, to, horizontal }
}

/// Applies a transformation option: to the node's own turn and scale
/// (`node`), else to the picture's transformation.
fn transform(
	ctx: &mut Ctx,
	node: bool,
	on_node: impl FnOnce(&mut Style),
	m: impl FnOnce() -> DAffine2,
) {
	if node {
		on_node(&mut ctx.style);
	} else {
		ctx.ctm *= m();
	}
}

/// Applies placement option `above`, `below left=2pt`, `right=of a`,
/// `above=1cm and 2cm of a`.
fn place(st: &mut Style, dir: (f64, f64), anchor: &str, value: Option<&str>) -> Result<(), Error> {
	st.anchor = Some(anchor.to_owned());
	let Some(value) = value else {
		return Ok(());
	};
	let of = value
		.strip_prefix("of ")
		.map(|n| ("", n))
		.or_else(|| value.split_once(" of "));
	if let Some((dist, name)) = of {
		let dist = if dist.trim().is_empty() {
			None
		} else {
			Some(pair(dist)?)
		};
		st.of = Some(Of { dir, dist, node: name.trim().to_owned(), centers: false });
		return Ok(());
	}
	let (dx, dy) = pair(value)?;
	st.node_shift += P::new(dir.0 * dx, dir.1 * dy);
	Ok(())
}

/// Applies `font=` value `v`: a size and a family or series.
fn font(st: &mut Style, v: &str) {
	let mut cur = Cursor::new(v);
	while let Some(name) = cur.control_word() {
		if let Some(f) = size_factor(name) {
			st.font_scale = f;
			continue;
		}
		st.font = match name {
			"bfseries" | "bf" => Some("textbf"),
			"itshape" | "it" | "em" | "slshape" => Some("textit"),
			"sffamily" | "sf" => Some("textsf"),
			"ttfamily" | "tt" => Some("texttt"),
			"rmfamily" | "normalfont" | "mdseries" | "upshape" => None,
			_ => st.font,
		};
	}
}

/// The lengths of dash pattern `v` (`on 2pt off 3pt on 1pt off 1pt`);
/// `None` for `none`.
fn dash_pattern(v: &str) -> Result<Option<Vec<style::Dash>>, Error> {
	if v.trim() == "none" {
		return Ok(None);
	}
	let mut out = Vec::new();
	let mut words = v.split_whitespace();
	while let Some(word) = words.next() {
		if word == "on" || word == "off" {
			let len = words.next().ok_or_else(|| syntax("expected a length", v))?;
			out.push(style::Dash::Pt(number(len)?.max(0.0)));
		}
	}
	Ok((!out.is_empty()).then_some(out))
}

/// The items of `\foreach` list `list`, its `a,...,b` and `a,b,...,c`
/// ranges written out.
pub(crate) fn list_items(list: &str) -> Result<Vec<String>, Error> {
	let parts = scan::split_top(list, b',');
	let mut out: Vec<String> = Vec::with_capacity(parts.len());
	let mut i = 0;
	while i < parts.len() {
		let part = parts[i];
		if part != "..." {
			out.push(part.to_owned());
			i += 1;
			continue;
		}
		let end = parts
			.get(i + 1)
			.ok_or_else(|| syntax("a range needs an end", list))?;
		let last = out
			.last()
			.ok_or_else(|| syntax("a range needs a start", list))?
			.clone();
		// Letters: `a,...,e`.
		if let (Some(a), Some(z)) = (single_letter(&last), single_letter(end)) {
			out.extend((a as u8 + 1..=z as u8).map(|c| char::from(c).to_string()));
			i += 2;
			continue;
		}
		let first = number(&last)?;
		let stop = number(end)?;
		let step = match out.len().checked_sub(2).map(|at| number(&out[at])) {
			Some(Ok(before)) => first - before,
			_ => {
				if stop >= first {
					1.0
				} else {
					-1.0
				}
			},
		};
		if step == 0.0 || (stop - first) * step < 0.0 {
			i += 2;
			continue;
		}
		let n = ((stop - first) / step + 1e-9).floor() as usize;
		if n > 10_000 {
			return Err(syntax("range too long", list));
		}
		out.extend((1..=n).map(|k| fmt_num(first + step * k as f64)));
		i += 2;
	}
	Ok(out)
}

/// The letter `s` is, when it is one ASCII letter.
fn single_letter(s: &str) -> Option<char> {
	let mut chars = s.chars();
	match (chars.next(), chars.next()) {
		(Some(c), None) if c.is_ascii_alphabetic() => Some(c),
		_ => None,
	}
}

/// Skips one statement-level unit: a `{…}` group, a `\foreach` with its
/// body, or a statement to its `;`.
fn skip_unit(cur: &mut Cursor<'_>) -> Result<(), Error> {
	if cur.peek() == Some(b'{') {
		cur.group(b'{', b'}')?;
		return Ok(());
	}
	let save = cur.pos;
	if cur.control_word() == Some("foreach") {
		// Variables, options, `in`, the list, then the body.
		while let Some(b) = cur.peek() {
			match b {
				b'{' | b'[' => {
					if b == b'{' {
						cur.group(b'{', b'}')?;
						break;
					}
					cur.group(b'[', b']')?;
				},
				_ => {
					let rest = cur.rest();
					cur.pos += rest.find(['{', '[']).unwrap_or(rest.len());
				},
			}
		}
		return skip_unit(cur);
	}
	cur.pos = save;
	cur.statement();
	Ok(())
}
