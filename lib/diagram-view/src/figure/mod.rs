//! SVG figures: the SVG documents an assistant writes in ```` ```svg ````
//! fences, drawn in place of their source (kit markdown's `figure.sfig`).
//!
//! A figure's source is turned into retained vector geometry in a job of the
//! user pool (parsing lays text out as outlines, too slow for a frame: in the
//! page fonts, characters they lack such as Chinese in the faces the text
//! stack falls back to). The element's painter draws that geometry over its
//! content box while the surrounding markdown streams. Once the view settles,
//! the drawing stays visible until its cached raster is ready.
//!
//! - Colors: the figure's `var(--token)` and `currentColor` take the theme
//!   palette the element's style holds in `--fig-<token>` ([`TOKENS`]); the
//!   palette is part of a drawing's identity, so a theme switch draws the
//!   figure again in its new colors.
//! - Streaming: a fence still being written draws [`repair`]ed partial sources,
//!   at most one in preparation per figure, the newest source replacing any
//!   queued one, and no more often than every [`STREAM_MS`]; the last drawing
//!   stays until the next lands, and one that does not parse is skipped. Its
//!   box comes from the root tag ([`root_size`]), complete before any content,
//!   so the layout holds still. The shapes each drawing adds are drawn on one
//!   after another at the stream's pace ([`pen`]); a figure first seen finished
//!   shows whole at once.
//! - A figure's state outlives the DOM rebuilt on each append: it is kept per
//!   markdown view root and fence position.
//! - No answer leaves a figure blank for good: a drawing still in preparation
//!   after [`LOST_MS`] is asked for again, and a failed drawing cached by
//!   another figure, or before the figure's last build, is asked for once more
//!   ([`request`]).
//!
//! [`settle_figures`] waits for pending drawings (offscreen captures).
//! wasm32 has no threads: there a drawing is prepared when the painter
//! collects it, one frame after the request.

mod pen;
mod source;

#[cfg(native)]
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::{
	cell::RefCell,
	collections::VecDeque,
	hash::{Hash, Hasher},
	rc::Rc,
	sync::{Arc, LazyLock},
};

use stencil_color::Rgba8;
use stencil_diagram::Fonts;
use stencil_hash::{HashMap, HashSet};
use stencil_math::Size;
use stencil_media::{Drawing, Error as SvgError, Look, Svg, WriteOptions};
#[cfg(native)]
use stencil_thread::Qos;
use stencil_ui::{ComputedStyle, Document, NodeId, PaintCx, Painted, VarColor, picture::Picture};

use self::pen::Pen;
pub use self::source::{Palette, TOKENS, label, repair, root_size, size};

/// Least time between two drawings of a figure still being written, in ms.
pub const STREAM_MS: f64 = 200.0;

/// Longest a drawing stays in preparation before its figure asks for it
/// again, in ms: a job whose answer never came would leave it blank.
const LOST_MS: f64 = 10_000.0;

/// Finished sources and drawings kept in each cache for figures mounted
/// again (a view scrolled back into its window, a theme switched back).
const KEEP: usize = 48;

/// The page fonts ([`crate::adopt_fonts`]) every figure parse draws text
/// with, loaded by the first.
static FONTS: LazyLock<Fonts> = LazyLock::new(crate::page_fonts);

#[cfg(wasm)]
type WebFonts = std::cell::LazyCell<Fonts, Box<dyn FnOnce() -> Fonts>>;

#[cfg(wasm)]
thread_local! {
	static WEB_FONTS: RefCell<(u64, Option<WebFonts>)> = const { RefCell::new((0, None)) };
}

/// The web page loads fonts after the first frame. Use its current
/// registrations and ask its loader about characters unique to a figure.
#[cfg(wasm)]
pub fn set_web_fonts(
	fonts: &stencil_ui::text::FontSystem,
	missing: impl FnMut(char) + Send + 'static,
) {
	let registrations = fonts.registrations();
	WEB_FONTS.with_borrow_mut(|(generation, current)| {
		*current = Some(WebFonts::new(Box::new(move || {
			let mut fonts = registrations.font_system();
			fonts.on_missing(missing);
			Fonts::from_svg_system(fonts)
		})));
		*generation += 1;
	});
}

/// Hash the SVG once, not at every paint. Equality still checks its text.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Source {
	digest: u64,
	text:   Arc<str>,
}

impl Source {
	fn new(text: Arc<str>) -> Self {
		Self { digest: hash(&*text), text }
	}
}

impl Hash for Source {
	fn hash<H: Hasher>(&self, state: &mut H) {
		self.digest.hash(state);
	}
}

/// Parses a figure with inherited palette properties and the page's fonts.
/// The default image resolver only reads images embedded in `data:` URLs.
fn parse(svg: &str, palette: &Palette) -> Result<Svg, SvgError> {
	#[cfg(native)]
	let mut options = FONTS.options();
	#[cfg(wasm)]
	let mut options =
		WEB_FONTS.with_borrow(|fonts| fonts.1.as_deref().unwrap_or_else(|| &FONTS).options());
	options.properties = palette.properties();
	Svg::parse_with(source::normalize(svg).as_bytes(), options)
}

/// The palette an element's style holds in `--fig-<token>` ([`TOKENS`]):
/// what figures and surface SVG images draw their tokens in.
#[derive(Default)]
pub struct PaletteVars {
	/// `--fig-<token>` as last read.
	colors:  [VarColor; TOKENS.len()],
	/// The palette they make; `None` until first read.
	palette: Option<Palette>,
}

impl PaletteVars {
	/// The palette `style` holds, read again only when a token changed;
	/// tokens it does not set take its text color, else black.
	pub fn read(&mut self, style: &ComputedStyle) -> Palette {
		let mut changed = false;
		for (color, &name) in self.colors.iter_mut().zip(&source::FIG_PROPERTIES) {
			changed |= color.sync(style, name);
		}
		match self.palette {
			Some(palette) if !changed => palette,
			_ => {
				let fg = self.colors[0]
					.color()
					.map_or(Rgba8([0, 0, 0, 255]), |c| c.to_rgba8());
				let palette = Palette(std::array::from_fn(|at| {
					self.colors[at].color().map_or(fg, |c| c.to_rgba8())
				}));
				self.palette = Some(palette);
				palette
			},
		}
	}

	/// The palette last [`read`](Self::read); `None` before the first read.
	pub const fn last(&self) -> Option<Palette> {
		self.palette
	}
}

/// A closed SVG can still be remounted on every append to its enclosing
/// markdown block.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
	/// The fence is still arriving. Repair and reveal the partial source.
	Open,
	/// The source is complete, but the surrounding block is streaming.
	Closed,
	/// The block is stable enough to cache the drawing on its DOM node.
	Settled,
}

/// One figure's state, shared by its painter and kept across rebuilds.
pub struct State {
	/// The fence text it was last built from.
	text:   String,
	/// What to draw (the repaired partial or the whole source); `None`
	/// until the root tag is complete.
	source: Option<Source>,
	phase:  Phase,
	/// The `figure` element drawing it.
	fig:    Option<NodeId>,
	/// The palette its element holds.
	vars:   PaletteVars,
	/// The drawing shown and its key.
	shown:  Option<(Job, Arc<Drawing>)>,
	/// How far the shown drawing is drawn on, once a build was partial;
	/// `None` draws it whole.
	pen:    Option<Pen>,
	/// When its fence text last changed (document ms).
	built:  f64,
	/// When it last painted, and the latest paint before that time (a
	/// capture paints twice at one time, around waiting for drawings).
	paints: [f64; 2],
	/// The drawing in preparation: its key, and whether it is a partial's
	/// (not kept once shown).
	flying: Option<(Job, bool)>,
	/// When the last drawing was requested (document ms).
	sent:   f64,
	/// The key this figure last asked for since its last build: a failure
	/// cached for it is final only then.
	tried:  Option<Job>,
}

impl State {
	/// Shows `drawing`, of key `key`, landed by document time `now`: a
	/// streamed figure draws on the shapes it adds ([`Pen::arrive`]) from
	/// when a paint could first have shown them, its paint before `now` or
	/// its text's last change if later. A headless capture paints only when
	/// it shoots, then waits for the drawing: its shapes have been drawing
	/// on since their text came.
	fn show(&mut self, key: Job, drawing: Arc<Drawing>, now: f64) {
		if let Some(pen) = &mut self.pen {
			pen.arrive(drawing.shapes(), self.built.max(self.paints[1]).min(now));
		}
		self.shown = Some((key, drawing));
	}
}

/// A request for the worker is also the exact key of its drawing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Job {
	source:  Source,
	palette: Palette,
	#[cfg(wasm)]
	fonts:   u64,
}

impl Job {
	fn new(source: &Source, palette: Palette) -> Self {
		Self {
			source: source.clone(),
			palette,
			#[cfg(wasm)]
			fonts: WEB_FONTS.with_borrow(|fonts| fonts.0),
		}
	}
}

/// A finished job.
struct Done {
	/// The job's key.
	key:     Job,
	/// The drawing; `None` when the source did not parse.
	drawing: Option<Arc<Drawing>>,
}

/// Runs a job.
fn run(job: &Job) -> Option<Arc<Drawing>> {
	let source = &job.source.text;
	let _span = tracing::trace_span!("figure_prepare", bytes = source.len()).entered();
	parse(source, &job.palette)
		.inspect_err(|e| tracing::debug!(error = %e, bytes = source.len(), "a figure does not parse"))
		.ok()
		.map(|svg| Arc::clone(svg.drawing()))
}

/// Runs jobs in the user pool (the figure on screen waits for its drawing).
#[cfg(native)]
struct Worker {
	/// Cloned into each job to report back.
	finished: flume::Sender<Done>,
	/// Finished jobs.
	done:     flume::Receiver<Done>,
}

#[cfg(native)]
impl Worker {
	/// No job yet.
	fn new() -> Self {
		let (finished, done) = flume::unbounded();
		Self { finished, done }
	}

	/// Starts `job` in the pool; always `true` (the wasm32 queue's
	/// signature).
	#[expect(clippy::needless_pass_by_ref_mut, reason = "same signature as the wasm32 queue")]
	fn send(&mut self, job: Job) -> bool {
		let finished = self.finished.clone();
		stencil_thread::pool(Qos::User).spawn(move || {
			// A job that panics still reports, as a source that did not
			// parse, so nothing waits for it forever.
			let drawing = catch_unwind(AssertUnwindSafe(|| run(&job))).unwrap_or(None);
			let _ = finished.send(Done { key: job, drawing });
		});
		true
	}

	/// The next finished job, waiting for one with `block`.
	#[expect(clippy::needless_pass_by_ref_mut, reason = "same signature as the wasm32 queue")]
	fn recv(&mut self, block: bool) -> Option<Done> {
		if block {
			self.done.recv().ok()
		} else {
			self.done.try_recv().ok()
		}
	}
}

/// Jobs run on the UI thread when collected (wasm32 has no threads).
#[cfg(wasm)]
struct Worker {
	/// Jobs not run yet.
	queued: VecDeque<Job>,
}

#[cfg(wasm)]
impl Worker {
	/// An empty queue.
	const fn new() -> Self {
		Self { queued: VecDeque::new() }
	}

	/// Queues `job`.
	fn send(&mut self, job: Job) -> bool {
		self.queued.push_back(job);
		true
	}

	/// Runs the next queued job.
	fn recv(&mut self, _block: bool) -> Option<Done> {
		let job = self.queued.pop_front()?;
		Some(Done { drawing: run(&job), key: job })
	}
}

/// The figures of this (UI) thread.
struct Figures {
	/// Prepares drawings.
	worker:        Worker,
	/// Keys sent and not received yet.
	pending:       HashSet<Job>,
	/// Finished drawings by key, `None` for a source that did not parse.
	done:          HashMap<Job, Option<Arc<Drawing>>>,
	/// Keys of [`Self::done`], oldest first.
	order:         VecDeque<Job>,
	/// Figure states by (markdown root, fence position).
	states:        HashMap<(NodeId, usize), Rc<RefCell<State>>>,
	/// The source to draw (original or repaired) and size, keyed by the
	/// original fence text. `None` when neither form parses.
	checked:       HashMap<Arc<str>, Option<(Source, Size)>>,
	/// Keys of [`Self::checked`], oldest first.
	checked_order: VecDeque<Arc<str>>,
}

thread_local! {
	static FIGURES: RefCell<Figures> = RefCell::new(Figures::new());
}

/// Keep the last [`KEEP`] distinct entries. A late job can finish after
/// its retry; replacing the result must not queue a second eviction.
fn remember<K: Clone + Eq + Hash, V>(
	cache: &mut HashMap<K, V>,
	order: &mut VecDeque<K>,
	key: K,
	value: V,
) {
	if cache.insert(key.clone(), value).is_none() {
		order.push_back(key);
		if order.len() > KEEP
			&& let Some(old) = order.pop_front()
		{
			cache.remove(&old);
		}
	}
}

impl Figures {
	/// Nothing asked for yet.
	fn new() -> Self {
		Self {
			worker:        Worker::new(),
			pending:       HashSet::default(),
			done:          HashMap::default(),
			order:         VecDeque::new(),
			states:        HashMap::default(),
			checked:       HashMap::default(),
			checked_order: VecDeque::new(),
		}
	}

	/// Reuse the original text for a valid SVG. Only a repair needs a
	/// second allocation; failed checks share the same eviction budget.
	fn check(&mut self, text: &str) -> Option<(Source, Size)> {
		if let Some(hit) = self.checked.get(text) {
			return hit.clone();
		}
		let original = Arc::from(text);
		let checked = finished(&original);
		remember(&mut self.checked, &mut self.checked_order, original, checked.clone());
		checked
	}

	/// Takes finished drawings; with `block`, waits for every pending one.
	/// Returns whether any arrived.
	fn receive(&mut self, block: bool) -> bool {
		let mut any = false;
		loop {
			let waiting = block && !self.pending.is_empty();
			let Some(done) = self.worker.recv(waiting) else {
				if waiting {
					// The worker is gone: nothing pending will arrive.
					self.pending.clear();
				}
				return any;
			};
			self.pending.remove(&done.key);
			remember(&mut self.done, &mut self.order, done.key, done.drawing);
			any = true;
		}
	}

	/// [`settle_figures`]: waits for every drawing asked for and draws each
	/// figure's shapes whole; whether any landed or any pen was drawing.
	fn settle(&mut self) -> bool {
		let landed = self.receive(true);
		let mut drew = false;
		for state in self.states.values() {
			if let Some(pen) = state.borrow_mut().pen.as_mut() {
				drew |= pen.finish();
			}
		}
		landed || drew
	}

	/// Asks the worker for drawing `key`; `false` when it is gone.
	fn send(&mut self, key: &Job) -> bool {
		if !self.pending.insert(key.clone()) {
			return true;
		}
		let sent = self.worker.send(key.clone());
		if !sent {
			self.pending.remove(key);
		}
		sent
	}

	/// Drops finished drawing `key`: a partial's once shown (never asked
	/// again), or a failure to ask for again.
	fn forget(&mut self, key: &Job) {
		self.done.remove(key);
		self.order.retain(|k| k != key);
	}
}

/// Blocks until every figure drawing requested so far is prepared, and draws
/// every figure's shapes whole (its pen done).
///
/// A capture shows each figure as it settles, whatever frames painted it
/// before (a headless settle paints as a window does, so a pen can be
/// mid-shape, though a capture's time stands still). Returns whether any
/// drawing was pending or any pen still drawing: painting again then shows
/// them (hosts call this before capturing a frame so every figure is in it,
/// whole).
pub fn settle_figures() -> bool {
	FIGURES.with_borrow_mut(Figures::settle)
}

/// Hash of `value` (figure keys).
pub(crate) fn hash(value: impl Hash) -> u64 {
	let mut hasher = stencil_hash::hasher();
	value.hash(&mut hasher);
	hasher.finish()
}

/// What a fence draws as.
pub enum Fence {
	/// A figure of intrinsic size `size` (CSS px); `None` until a streamed
	/// root tag is complete.
	Figure {
		/// The figure's state, for [`attach`].
		state: Rc<RefCell<State>>,
		/// Its intrinsic size.
		size:  Option<Size>,
	},
	/// Its source, as code: a finished source that does not parse, even
	/// [`repair`]ed.
	Code,
}

/// Finished fence `text` as drawn: its own text when it parses, else its
/// [`repair`]ed form when that parses (an end tag left stray, content left
/// open), `None` when neither does (it shows as its code).
fn finished(text: &Arc<str>) -> Option<(Source, Size)> {
	if let Some(size) = size(text) {
		return Some((Source::new(Arc::clone(text)), size));
	}
	let repaired = repair(text)?;
	let size = size(&repaired)?;
	Some((Source::new(Arc::from(repaired)), size))
}

/// The drawing for fence `text` at position `at` of the markdown view rooted at
/// `root`.
///
/// A finished source is checked (parsed) here on a cache miss: its own
/// text when it parses, else its [`repair`]ed form when that parses
/// ([`finished`]), and its code when neither does.
pub fn fence(doc: &Document, root: NodeId, at: usize, text: &str, phase: Phase) -> Fence {
	crate::adopt_fonts(&doc.fonts);
	let partial = phase == Phase::Open;
	let (source, size) = if partial {
		let repaired = repair(text);
		let size = repaired.as_deref().and_then(root_size);
		(repaired.map(|s| Source::new(Arc::from(s))), size)
	} else {
		let Some((source, size)) = FIGURES.with_borrow_mut(|f| f.check(text)) else {
			return Fence::Code;
		};
		(Some(source), Some(size))
	};

	let state = FIGURES.with_borrow_mut(|f| {
		f.states.retain(|(r, _), _| doc.contains(*r));
		let state = f
			.states
			.entry((root, at))
			.or_insert_with(|| Rc::new(RefCell::new(fresh())));
		// Another figure took this place (the source was replaced, not
		// appended to): nothing of the old one stands in.
		if !text.starts_with(state.borrow().text.as_str()) {
			*state = Rc::new(RefCell::new(fresh()));
		}
		Rc::clone(state)
	});
	{
		let mut st = state.borrow_mut();
		if st.text != text {
			st.built = doc.now;
		}
		text.clone_into(&mut st.text);
		st.source = source;
		st.phase = phase;
		if partial && st.pen.is_none() {
			st.pen = Some(Pen::new());
		}
		// Each build asks once more for a drawing that failed.
		st.tried = None;
	}
	Fence::Figure { state, size }
}

/// Records `fig` as the `figure` element now drawing `state`.
pub fn bind(state: &RefCell<State>, fig: NodeId) {
	state.borrow_mut().fig = Some(fig);
}

/// A state with nothing drawn.
fn fresh() -> State {
	State {
		text:   String::new(),
		source: None,
		phase:  Phase::Settled,
		fig:    None,
		vars:   PaletteVars::default(),
		shown:  None,
		pen:    None,
		built:  f64::NEG_INFINITY,
		paints: [f64::NEG_INFINITY; 2],
		flying: None,
		sent:   f64::NEG_INFINITY,
		tried:  None,
	}
}

/// Makes `svg` draw the figure of `state`, `size` CSS px large.
pub fn attach(doc: &mut Document, svg: NodeId, state: Rc<RefCell<State>>, size: Size) {
	doc.set_intrinsic(svg, Some(size));
	doc.set_painted(svg, FigurePaint(state));
}

/// Installs a complete, instance-owned display list. Like markdown figures it
/// resolves theme palette variables at paint and prepares geometry off the UI
/// thread; the owner need not create a streaming markdown fence or manage a
/// figure cache key.
pub fn attach_source(doc: &mut Document, node: NodeId, source: &str) -> Result<(), &'static str> {
	let size = size(source).ok_or("invalid SVG display list")?;
	crate::adopt_fonts(&doc.fonts);
	let mut state = fresh();
	state.text = source.to_owned();
	state.source = Some(Source::new(Arc::from(source)));
	state.fig = Some(node);
	state.built = doc.now;
	attach(doc, node, Rc::new(RefCell::new(state)), size);
	Ok(())
}

/// A figure element's content: its [`State`], shared with the figure map
/// that keeps it across rebuilds. Drawn over the content box, so the
/// default ink holds.
struct FigurePaint(Rc<RefCell<State>>);

impl Painted for FigurePaint {
	/// Requests the drawing of the current source and palette ([`request`])
	/// and draws the last one prepared over the content box, as far as its
	/// pen has drawn it.
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let mut st = self.0.borrow_mut();
		if cx.now > st.paints[0] {
			st.paints = [cx.now, st.paints[0]];
		}
		let palette = st.vars.read(cx.style);
		let due = FIGURES.with_borrow_mut(|f| {
			f.receive(false);
			request(&mut st, f, palette, cx.now)
		});
		if let Some(due) = due {
			cx.request_frame_at(due);
		}
		let State { shown, pen, flying, phase, .. } = &mut *st;
		let reveal = pen.as_mut().and_then(|pen| pen.at(cx.now));
		if flying.is_some() || reveal.is_some() {
			cx.request_frame();
		}
		if let Some((_, drawing)) = shown {
			let look = Look { current: palette.fg().into(), ..Look::default() };
			let rect = cx.content.raw();
			if let Some(reveal) = reveal {
				drawing.draw_revealed(cx.scene, rect, &look, reveal);
			} else if *phase != Phase::Settled
				|| flying.is_some()
				|| !cx.zoom_svg(drawing, look.current, rect, rect)
			{
				// A raster belongs to one node. Keep the vectors through remounts
				// and the first paint of the final node, before its overview lands.
				drawing.draw(cx.scene, rect, &look);
			}
		}
	}
}

/// Brings figure `st`'s drawing up to date with `palette` at document time
/// `now`: takes the drawing in preparation once it landed, gives up on one
/// in preparation past [`LOST_MS`], shows the current source's when it is
/// ready and else asks for it (no more often than every [`STREAM_MS`] while
/// streaming). A failed drawing stays failed only once `st` asked for it
/// itself since its last build. Returns when to ask again, while
/// throttled.
fn request(st: &mut State, f: &mut Figures, palette: Palette, now: f64) -> Option<f64> {
	if let Some((key, partial)) = st.flying.take() {
		match f.done.get(&key).cloned() {
			Some(drawing) => {
				if partial {
					f.forget(&key);
				}
				if let Some(drawing) = drawing {
					st.show(key, drawing, now);
				}
			},
			None if !f.pending.contains(&key) => {},
			None if now - st.sent > LOST_MS => {
				f.pending.remove(&key);
			},
			None => {
				st.flying = Some((key, partial));
				return None;
			},
		}
	}
	let key = Job::new(st.source.as_ref()?, palette);
	if st.shown.as_ref().is_some_and(|(k, _)| *k == key) {
		return None;
	}
	match f.done.get(&key).cloned() {
		Some(Some(drawing)) => {
			st.show(key, drawing, now);
			return None;
		},
		// It does not parse: the last drawing stays.
		Some(None) if st.tried.as_ref() == Some(&key) => return None,
		Some(None) => f.forget(&key),
		None => {},
	}
	let partial = st.phase == Phase::Open;
	let due = if partial && st.shown.is_some() {
		st.sent + STREAM_MS
	} else {
		now
	};
	if now < due {
		return Some(due);
	}
	if f.send(&key) {
		st.flying = Some((key.clone(), partial));
		st.sent = now;
		st.tried = Some(key);
	}
	None
}

/// The source of the figure element `el` is in (the whole fence as
/// written, finished or not), or `None` when it is in none.
pub fn source_at(doc: &Document, el: NodeId) -> Option<String> {
	FIGURES.with_borrow(|f| {
		doc.inclusive_ancestors(el).find_map(|n| {
			f.states
				.values()
				.find(|s| s.borrow().fig == Some(n))
				.map(|s| s.borrow().text.clone())
		})
	})
}

/// The palette the figure element `el` is in draws with (its
/// `--fig-<token>` properties); `None` when it is in no figure.
pub fn palette_at(doc: &Document, el: NodeId) -> Option<Palette> {
	FIGURES.with_borrow(|f| {
		doc.inclusive_ancestors(el).find_map(|n| {
			f.states
				.values()
				.find(|s| s.borrow().fig == Some(n))
				.and_then(|s| s.borrow().vars.last())
		})
	})
}

/// Figure `source` (repaired when unfinished) parsed for `palette` on this
/// thread; `None` when it does not parse.
fn standalone(source: &str, palette: &Palette) -> Option<Svg> {
	let repaired = repair(source);
	parse(repaired.as_deref().unwrap_or(source), palette).ok()
}

/// Figure `source` drawn for `palette` as a standalone SVG over opaque
/// `background` (the lightbox's copy).
///
/// Text is outlines in the page fonts, so it draws as the figure does
/// anywhere. `None` when it does not parse.
pub fn to_svg(source: &str, palette: &Palette, background: Rgba8) -> Option<String> {
	Some(standalone(source, palette)?.to_svg_string(&WriteOptions {
		background: Some(background),
		current_color: Some(palette.fg().rgb()),
		..WriteOptions::default()
	}))
}

/// Figure `source` for `palette` as a picture that stands on its own (Copy
/// Image), or `None` when it does not parse.
///
/// `scale` device px per CSS px (capped at 16 Mpx) over `background`;
/// parsed on this thread, drawn by [`stencil_ui::Document::picture_for`].
pub fn picture(source: &str, palette: &Palette, scale: f32, background: Rgba8) -> Option<Picture> {
	let picture = Picture::for_copy(standalone(source, palette)?, scale)?;
	Some(Picture { background: Some(background), current_color: palette.fg().rgb(), ..picture })
}

#[cfg(test)]
mod tests {
	use std::{borrow::Cow, cell::RefCell};

	use stencil_color::{PremulRgba8, Rgba};
	use stencil_math::Affine2;
	use stencil_svg::{Color, Font, FontFamily, Node, Paint, PathBuilder, TextFlow, TypesetSpan};
	use stencil_ui::{
		gfx::{Gpu, Renderer},
		picture::PremulBitmap,
		text::FontSystem,
	};

	use super::*;

	thread_local! {
		/// The GPU pictures draw on, as the screen draws them; `None` without
		/// one.
		static PAINTER: RefCell<Option<(Gpu, Renderer, FontSystem)>> = RefCell::new(
			Gpu::new().ok().map(|gpu| {
				let renderer = Renderer::new(&gpu);
				(gpu, renderer, FontSystem::new())
			}),
		);
	}

	/// Whether this machine has no GPU to draw on (the test skips).
	fn no_gpu() -> bool {
		let none = PAINTER.with_borrow(Option::is_none);
		if none {
			tracing::warn!("no GPU; skipping");
		}
		none
	}

	/// `picture`'s premultiplied pixels, drawn on the GPU ([`no_gpu`] first).
	fn draw(picture: &Picture) -> PremulBitmap {
		PAINTER.with_borrow_mut(|painter| {
			let (gpu, renderer, glyphs) = painter.as_mut().expect("GPU");
			stencil_ui::picture::render(gpu, renderer, glyphs, picture).expect("the picture draws")
		})
	}

	/// Makes the Geist theme's faces the page fonts, with the Nerd Fonts
	/// symbols as their private-use fallback (as Tern's documents have them),
	/// before any test parses (the first parse loads [`FONTS`]).
	fn page_fonts() {
		let mut fonts = stencil_ui::text::FontSystem::new();
		stencil_theme_geist::GEIST
			.register_fonts(&mut fonts)
			.expect("the Geist faces parse");
		fonts.add_private_use_fallback(stencil_fonts_symbols::SYMBOLS);
		crate::adopt_fonts(&fonts);
	}

	/// `Figure 01` in black, in `font-family` `families`, drawn as a figure.
	fn pixels(families: &str) -> Vec<PremulRgba8> {
		line(families, "Figure 01")
	}

	/// A line of black `text` in `font-family` `families`, drawn as a figure.
	fn line(families: &str, text: &str) -> Vec<PremulRgba8> {
		page_fonts();
		let svg = format!(
			r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 160 40" font-family="{families}"><text x="4" y="28" font-size="20" font-weight="700" fill="#000">{text}</text></svg>"##
		);
		let picture = picture(&svg, &Palette::default(), 1.0, Rgba8([255, 255, 255, 255]))
			.expect("the figure parses");
		draw(&picture).pixels
	}

	#[test]
	fn css_generics_draw_in_the_page_faces_the_ui_maps_them_to() {
		if no_gpu() {
			return;
		}
		let sans = pixels("sans-serif");
		let mono = pixels("monospace");
		assert!(sans.iter().any(|&px| px != sans[0]), "the sans face inks");
		assert!(sans != mono, "the sans and mono faces draw apart");
		for families in
			["system-ui", "-apple-system", "BlinkMacSystemFont", "ui-sans-serif, system-ui"]
		{
			assert!(pixels(families) == sans, "{families} draws in the sans face");
		}
		assert!(pixels("ui-monospace") == mono, "ui-monospace draws in the mono face");
	}

	/// Chinese text draws in a fallback face instead of the page face's
	/// `.notdef` boxes. The test needs an installed CJK font.
	#[test]
	fn cjk_text_draws_in_the_fallback_face() {
		let style = stencil_ui::text::TextStyle::default();
		if stencil_ui::text::FontSystem::new()
			.face_for_char(&style, '中')
			.is_none()
		{
			return;
		}
		page_fonts();
		let typesetter = FONTS.options().typesetter.expect("the page typesetter");
		let text = "A中文";
		let font = Font { families: vec![FontFamily::SansSerif], ..Default::default() };
		let span = TypesetSpan {
			range:          0..text.len(),
			font:           &font,
			size:           20.0,
			letter_spacing: 0.0,
			word_spacing:   0.0,
			small_caps:     false,
		};
		let mut glyphs = Vec::new();
		typesetter.typeset(text, &[span], TextFlow::default(), &mut glyphs);
		let [label, chinese @ ..] = glyphs.as_slice() else {
			panic!("no glyphs")
		};
		assert_eq!(chinese.len(), 2, "both ideographs shape");
		for glyph in chinese {
			assert_ne!(glyph.face, label.face, "uses the layout fallback");
			assert_ne!(glyph.glyph, 0, "not .notdef");
			let mut path = PathBuilder::default();
			typesetter.outline(glyph.face, glyph.glyph, 20.0, Affine2::IDENTITY, &mut path);
			assert!(!path.segs.is_empty(), "the fallback glyph has outlines");
		}
		// Different ideographs: only drawn glyphs differ (tofu boxes all look
		// alike).
		if no_gpu() {
			return;
		}
		for families in ["sans-serif", "monospace", "'Noto Sans SC', sans-serif"] {
			assert!(line(families, "中文") != line(families, "测试"), "{families} draws tofu");
		}
	}

	/// Nerd Fonts icons (private-use characters no page face maps) draw in
	/// the document's private-use fallback, not as `.notdef` boxes.
	#[test]
	fn nerd_font_icons_draw_in_the_private_use_fallback() {
		if no_gpu() {
			return;
		}
		for families in ["sans-serif", "monospace"] {
			let branch = line(families, "\u{e0a0}");
			assert!(branch.iter().any(|&px| px != branch[0]), "{families} inks the icon");
			assert!(branch != line(families, "\u{f09b}"), "{families} draws boxes");
		}
	}

	/// A finished figure state drawing `svg`, and the key of its drawing in
	/// the default palette.
	fn finished(svg: &str) -> (State, Job) {
		page_fonts();
		let source = Source::new(Arc::from(svg));
		let mut st = fresh();
		let key = Job::new(&source, Palette::default());
		st.source = Some(source);
		(st, key)
	}

	#[test]
	fn palette_properties_and_current_color_draw_without_rewriting_the_source() {
		page_fonts();
		let fg = Rgba8([1, 2, 3, 255]);
		let accent = Rgba8([16, 32, 48, 255]);
		let surface = Rgba8([255, 255, 255, 128]);
		let c3 = Rgba8([72, 98, 125, 255]);
		let mut doc = Document::new();
		let body = doc.body();
		doc.style(body)
			.var("--fig-fg", Rgba::from(fg))
			.var("--fig-accent", Rgba::from(accent))
			.var("--fig-surface", Rgba::from(surface))
			.var("--fig-c3", Rgba::from(c3));
		doc.resolve_styles(body);
		let palette = PaletteVars::default().read(&doc.node(body).style().computed);
		let source = r#"<svg viewBox="0 0 20 12">
			<style>.accent{fill:var(--accent)}</style>
			<rect id="main" x="2" y="2" width="8" height="8" fill="var(--c3)" stroke="currentColor" stroke-width="2"/>
			<rect id="surface" x="12" y="2" width="6" height="2" fill="var( --surface )" stroke="var(--nope, var(--accent))"/>
			<rect id="rule" class="accent" x="12" y="5" width="6" height="2"/>
			<rect id="fallback" x="12" y="8" width="6" height="2" fill="var(--nope, currentColor)"/>
			<text x="0" y="20" font-size="8">avar(--fg)</text>
		</svg>"#;
		assert!(matches!(super::source::normalize(source), Cow::Borrowed(_)));
		let svg = parse(source, &palette).expect("figure parses");
		let path = |id| {
			svg.tree()
				.root()
				.children
				.iter()
				.find_map(|node| match node {
					Node::Path(path) if path.id == id => Some(path),
					_ => None,
				})
				.expect("rectangle was parsed")
		};
		let main = path("main");
		assert!(
			matches!(main.fill.as_ref().unwrap().paint, Paint::Color(Color::Rgb(c)) if c == c3.rgb())
		);
		assert!(matches!(main.stroke.as_ref().unwrap().paint, Paint::Color(Color::Current)));
		let coated = path("surface");
		let fill = coated.fill.as_ref().expect("surface fill");
		assert!(matches!(fill.paint, Paint::Color(Color::Rgb(c)) if c == surface.rgb()));
		assert!((fill.opacity - f32::from(surface.a()) / 255.0).abs() < 0.001);
		assert!(
			matches!(coated.stroke.as_ref().unwrap().paint, Paint::Color(Color::Rgb(c)) if c == accent.rgb())
		);
		assert!(
			matches!(path("rule").fill.as_ref().unwrap().paint, Paint::Color(Color::Rgb(c)) if c == accent.rgb())
		);
		assert!(matches!(
			path("fallback").fill.as_ref().unwrap().paint,
			Paint::Color(Color::Current)
		));

		if no_gpu() {
			return;
		}
		let paper = Rgba8([255; 4]);
		let raster = draw(&picture(source, &palette, 1.0, paper).expect("figure parses"));
		assert_eq!(raster.pixels[5 * 20 + 5], c3.premultiply(), "fill uses --c3");
		assert_eq!(raster.pixels[5 * 20 + 2], fg.premultiply(), "stroke uses currentColor");

		let export = to_svg(source, &palette, paper).expect("figure exports");
		let exported = Svg::parse(export.as_bytes(), None).expect("export parses");
		let pixels = draw(&Picture::at_scale(exported, 1.0).expect("a drawable size")).pixels;
		assert_eq!(pixels, raster.pixels, "standalone SVG retains the figure's colors");
	}

	const SQUARE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#;

	#[test]
	fn finished_fences_release_old_sources_including_repairs_and_failures() {
		let mut f = Figures::new();
		let partial = r#"<svg viewBox="0 0 20 12"><rect/>"#;
		let (repaired, size) = f.check(partial).expect("repairable");
		assert_eq!(size, Size::new(20.0, 12.0));
		assert_eq!(&*repaired.text, format!("{partial}</svg>"));
		let old = Arc::downgrade(&repaired.text);
		drop(repaired);
		assert!(f.check("not an svg").is_none());
		for width in 1..KEEP {
			let svg = format!(r#"<svg width="{width}" height="8"/>"#);
			let (_, size) = f.check(&svg).expect("valid");
			assert_eq!(size, Size::new(width as f32, 8.0));
		}
		assert!(old.upgrade().is_none(), "the repaired SVG was released");
		assert!(!f.checked.contains_key(partial), "the original text was released");
		assert!(f.checked.contains_key("not an svg"), "the failure is still cached");
		let (again, size) = f.check(partial).expect("rechecked after eviction");
		assert_eq!(size, Size::new(20.0, 12.0));
		assert!(!f.checked.contains_key("not an svg"), "failures also expire");
		let (hit, _) = f.check(partial).expect("same original fence");
		assert!(Arc::ptr_eq(&hit.text, &again.text), "the repair was reused");
	}

	#[test]
	fn distinct_sources_with_the_same_digest_draw_their_own_shapes() {
		let mut f = Figures::new();
		let (mut square, key) = finished(SQUARE);
		let (mut pair, _) = finished(
			r#"<svg viewBox="0 0 20 10"><rect width="5" height="5"/><rect x="10" width="5" height="5"/></svg>"#,
		);
		pair.source.as_mut().unwrap().digest = key.source.digest;
		let palette = Palette::default();
		request(&mut square, &mut f, palette, 0.0);
		request(&mut pair, &mut f, palette, 0.0);
		f.receive(true);
		request(&mut square, &mut f, palette, 1.0);
		request(&mut pair, &mut f, palette, 1.0);
		assert_eq!(square.shown.as_ref().unwrap().1.shapes(), 1);
		assert_eq!(pair.shown.as_ref().unwrap().1.shapes(), 2);
	}

	#[test]
	fn a_failure_cached_for_another_figure_is_asked_for_again_once_per_build() {
		let mut f = Figures::new();
		let (mut st, key) = finished(SQUARE);
		let palette = Palette::default();
		f.done.insert(key.clone(), None);
		assert_eq!(request(&mut st, &mut f, palette, 0.0), None);
		assert_eq!(st.flying, Some((key.clone(), false)), "asks again");
		f.receive(true);
		request(&mut st, &mut f, palette, 1.0);
		assert!(st.shown.as_ref().is_some_and(|(k, _)| *k == key), "and shows the drawing");

		// Its own failure stays until its next build.
		let (mut st, key) = finished(SQUARE);
		st.tried = Some(key.clone());
		f.done.insert(key.clone(), None);
		request(&mut st, &mut f, palette, 2.0);
		assert!(st.flying.is_none() && f.pending.is_empty(), "no retry loop");
		st.tried = None;
		request(&mut st, &mut f, palette, 3.0);
		assert_eq!(st.flying, Some((key, false)), "the next build asks once more");
	}

	#[test]
	fn a_drawing_whose_answer_never_came_is_asked_for_again() {
		let mut f = Figures::new();
		let (mut st, key) = finished(SQUARE);
		let palette = Palette::default();
		// Marked in preparation with no job behind it.
		f.pending.insert(key.clone());
		st.flying = Some((key.clone(), false));
		st.sent = 0.0;
		request(&mut st, &mut f, palette, LOST_MS);
		assert_eq!(st.flying, Some((key.clone(), false)), "waits up to the limit");
		request(&mut st, &mut f, palette, LOST_MS + 1.0);
		assert_eq!(st.sent, LOST_MS + 1.0, "then asks again");
		f.receive(true);
		request(&mut st, &mut f, palette, LOST_MS + 2.0);
		assert!(st.shown.as_ref().is_some_and(|(k, _)| *k == key), "and shows the drawing");
	}

	#[test]
	fn a_palette_read_before_its_tokens_are_set_is_not_transparent() {
		let palette = PaletteVars::default().read(&ComputedStyle::default());
		assert!(palette.0.iter().all(|c| c.0[3] == u8::MAX), "{palette:?}");
	}

	#[test]
	fn families_without_a_page_face_fall_back_to_the_sans_face() {
		if no_gpu() {
			return;
		}
		let sans = pixels("sans-serif");
		for families in ["Nowhere Sans", "serif", "fantasy", "ui-serif, 'Nowhere Sans'"] {
			assert!(pixels(families) == sans, "{families} draws in the sans face");
		}
		assert!(
			pixels("Nowhere Sans, monospace") == pixels("monospace"),
			"a later family still wins"
		);
	}

	/// A streamed figure painted by frames before a capture (a headless
	/// settle) can be mid-shape when the capture's time stands still: the
	/// capture's settle draws it whole, and asks for one more paint only
	/// while something changed.
	#[test]
	fn a_capture_settle_draws_a_streamed_figure_whole() {
		const BARS: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 30 10"><rect width="5" height="10"/><rect x="10" width="5" height="6"/><rect x="20" width="5" height="3"/></svg>"#;
		let mut f = Figures::new();
		let (mut st, key) = finished(BARS);
		let palette = Palette::default();
		st.phase = Phase::Open;
		st.pen = Some(Pen::new());
		st.built = 0.0;
		st.paints = [100.0, 90.0];
		request(&mut st, &mut f, palette, 100.0);
		assert!(f.receive(true));
		request(&mut st, &mut f, palette, 100.0);
		assert!(st.shown.as_ref().is_some_and(|(k, _)| *k == key));
		let pen = st.pen.as_mut().expect("streamed");
		assert!(pen.at(100.0).is_some(), "the shapes that landed draw on from the last paint");
		let st = Rc::new(RefCell::new(st));
		f.states.insert((NodeId::default(), 0), Rc::clone(&st));
		assert!(f.settle(), "a pen was drawing: paint again");
		assert_eq!(st.borrow_mut().pen.as_mut().and_then(|p| p.at(100.0)), None, "whole");
		assert!(!f.settle(), "nothing more to show");
	}
}
