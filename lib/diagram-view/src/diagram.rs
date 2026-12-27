//! Mermaid diagrams as elements (`.mmd`): merman layout + retained SVG,
//! cached per source and theme, independent of rendered size.
//!
//! The page's `Mmd.mount(host, src, { fit })` (index.html L1272-1292) puts the
//! rendered `<svg>` inside a host that gets class `mmd`; context CSS sizes it
//! (`.mfig-body svg`, `.tl-prev .mmd svg`, `.thumb .mmd svg`, `.rv-mmd svg`).
//! The painter draws retained geometry, preserving vector detail through
//! resizing and zoom.
//!
//! Colors: a diagram draws in the `--fig-paper`, `--fig-fg`, `--fig-muted`,
//! `--fig-surface`, `--fig-border` and `--fig-accent` tokens its element's
//! style holds ([`SHEET`](crate::SHEET) sets them from the kit's on `:root`,
//! hosts restyle them), each unset one the kit's for the document's
//! appearance. The colors are part of a drawing's identity: a theme switch
//! draws the diagram again, the last drawing standing in until it lands. Its
//! layout is the same in every theme, so sizes come from any.
//!
//! Markdown fences lay out and prepare their SVG on a worker thread.
//! Until geometry lands the painter asks for frames; [`settle_diagrams`]
//! waits for it before offscreen captures. On wasm32 parsing runs when the UI
//! collects the queued job, one frame after the request. Clipboard raster
//! export remains explicit and separate.

#[cfg(wasm)]
use std::collections::VecDeque;
use std::{
	cell::{Cell, LazyCell, RefCell},
	hash::{Hash, Hasher},
	rc::Rc,
	sync::Arc,
};

use parking_lot::Mutex;
use stencil_color::Rgba8;
use stencil_diagram::{Diagram, Fonts, Parsed, Theme};
use stencil_hash::HashMap;
use stencil_kit::Theme as Appearance;
use stencil_media::{Drawing, Look};
use stencil_thread::Wake;
#[cfg(native)]
use stencil_thread::{Builder, Qos};
use stencil_ui::{
	ComputedStyle, Document, Handle, NodeId, PaintCx, Painted, RetainedComponent, Tag, VarColor,
	gfx, picture::Picture, ui,
};

/// How the diagram sits in the `<svg>` box (the SVG's `preserveAspectRatio`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DiagramFit {
	/// Intrinsic size capped to the container width (`.mfig-body
	/// svg{max-width:100%;height:auto}`); the element is sized from the
	/// diagram.
	#[default]
	Natural,
	/// `xMidYMid meet` inside a CSS-sized box (`Mmd.mount(…, { fit: true })`).
	Contain,
	/// The tile preview rule (L2566): viewBox aspect > 1.6 ? `xMidYMid meet` :
	/// `xMidYMin slice`.
	Auto,
}

/// A mermaid diagram: `<div class="mmd"><svg></svg></div>`; with a
/// [`DiagramView::label`] the host is `role="img"` with that `aria-label`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiagramView {
	/// Mermaid source.
	source: String,
	/// Placement inside the box.
	fit:    DiagramFit,
	/// Accessible name; the host becomes an image with it.
	label:  Option<String>,
}

impl DiagramView {
	/// Sets the mermaid source.
	#[must_use]
	pub fn source(mut self, source: impl Into<String>) -> Self {
		self.source = source.into();
		self
	}

	/// Sets the placement.
	#[must_use]
	pub const fn fit(mut self, fit: DiagramFit) -> Self {
		self.fit = fit;
		self
	}

	/// Names the diagram (its caption or title): the host becomes
	/// `role="img"` with this `aria-label`, the painted diagram having no text
	/// of its own. Unnamed diagrams stay plain containers.
	#[must_use]
	pub fn label(mut self, label: impl Into<String>) -> Self {
		self.label = Some(label.into());
		self
	}

	/// Renders into an existing `host` like the page's `Mmd.mount(host, src)`:
	/// adds class `mmd` and fills it with the diagram's `<svg>` (or a
	/// `pre.mmd-fallback` with the source when mermaid rejects it, host
	/// `.failed`).
	pub fn attach(self, doc: &mut Document, host: NodeId) -> DiagramHandle {
		label_host(doc, host, self.label);
		let mut handle = DiagramHandle { root: host, svg: host, fit: self.fit };
		handle.set_source(doc, &self.source);
		doc.attach_component::<Self>(host, handle);
		handle
	}

	/// Mounts the diagram under `parent` and returns its handle.
	pub fn mount(self, doc: &mut Document, parent: NodeId) -> DiagramHandle {
		let root = doc.mount_component::<Self>(parent, self);
		*doc
			.component_state::<Self>(root)
			.expect("a just-mounted diagram has state")
	}
}

/// A mounted [`DiagramView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiagramHandle {
	/// The `.mmd` host.
	pub root: NodeId,
	/// The `<svg>` element (the `pre.mmd-fallback` when the source failed to
	/// render).
	pub svg:  NodeId,
	/// Placement inside the box.
	pub fit:  DiagramFit,
}

impl Handle for DiagramHandle {
	fn root(&self) -> NodeId {
		self.root
	}
}

impl DiagramHandle {
	/// Replaces the diagram (re-renders the host's content).
	pub fn set_source(&mut self, ui: &mut Document, source: &str) {
		crate::adopt_fonts(&ui.fonts);
		let theme = theme_at(ui, self.root);
		let source: Arc<str> = Arc::from(source);
		let layout = diagram(&source, &theme);
		self.svg = show(ui, self.root, source, self.fit, layout.as_deref(), false);
	}

	/// Viewport rect of the node (`g.node`) whose id satisfies `matches` in the
	/// diagram rendered from `source` (the source this handle shows), placed
	/// the way the painter places the diagram in the `<svg>` box: the page's
	/// `svg.querySelector('g.node…').getBoundingClientRect()`. Review mode's
	/// `placeAnn` pins its note to the `limiter` node with it. `None` without
	/// a render or a matching node.
	pub fn node_rect(
		&self,
		doc: &mut Document,
		source: &str,
		matches: impl Fn(&str) -> bool,
	) -> Option<gfx::Rect> {
		let diagram = diagram(source, &theme_at(doc, self.root))?;
		let node = diagram.node_box(matches)?;
		let (dest, _) = place(self.fit, doc.rect(self.svg).raw(), diagram.width, diagram.height)?;
		let s = dest.w / diagram.width;
		Some(gfx::Rect::from_origin_size(dest.origin() + node.origin() * s, node.size() * s))
	}
}

impl RetainedComponent for DiagramView {
	type Action = std::convert::Infallible;
	type Props<'a> = Self;
	type State = DiagramHandle;

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, DiagramHandle) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		label_host(doc, root, props.label);
		let mut handle = DiagramHandle { root, svg: root, fit: props.fit };
		handle.set_source(doc, &props.source);
		(root, handle)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut DiagramHandle, props: Self) {
		label_host(doc, root, props.label);
		state.fit = props.fit;
		state.set_source(doc, &props.source);
	}
}

/// Attaches a Markdown fence, showing a placeholder while a cold layout runs.
///
/// A flowchart that has to shrink to fit the fence's width is laid out the
/// other way when that shows it [`TURN_GAIN`] times larger ([`turned`]): a
/// long left-to-right chain on a narrow card or a phone reads top-down. Its
/// host is `.turns` (a sheet may give other diagrams more room instead); its
/// Open, Copy and Source keep the authored source.
pub fn attach_fence(doc: &mut Document, host: NodeId, source: Arc<str>, label: String) {
	crate::adopt_fonts(&doc.fonts);
	label_host(doc, host, Some(label));
	let other = turned(&source);
	doc.toggle_class(host, "turns", other.is_some());
	let turn = match other {
		Some(other) => Some(observe_turn(doc, host, Arc::clone(&source), Arc::from(other))),
		None => {
			doc.observe_size(host, |_, _, _| {});
			None
		},
	};
	let hash = source_hash(&source);
	// The wasm queue runs its jobs while collecting results. Let the
	// callback collect them there, never the Markdown build itself.
	let layout = if cfg!(native) {
		ready_size(hash)
	} else {
		cached_size(hash)
	};
	if let Some(layout) = layout {
		show(doc, host, source, DiagramFit::Natural, layout.as_deref(), true);
		return;
	}
	request_layout((hash, theme_at(doc, host)), &source, doc.work_wake());
	let shown = Shown::new(hash);
	let wait = patch_host(doc, host, HostChild::Wait);
	doc.after_work_for(host, move |doc| {
		let _shown = &shown;
		if !doc.contains(wait) || doc.parent(wait) != Some(host) {
			return true;
		}
		let Some(layout) = ready_size(hash) else {
			return false;
		};
		show(doc, host, Arc::clone(&source), DiagramFit::Natural, layout.as_deref(), true);
		if let Some(turn) = &turn {
			fit_turn(doc, host, turn);
		}
		true
	});
}

/// How much larger the other direction must show a flowchart in its fence's
/// width before the fence lays it out that way ([`attach_fence`]).
const TURN_GAIN: f32 = 1.5;

/// Mermaid flowchart `source` laid out the other way: a top-down one (`TB`,
/// `TD`, `BT` or no direction) left to right, a left-to-right one (`LR`,
/// `RL`) top-down. Front matter, blank lines and `%%` lines before the header
/// stay. `None` for any other diagram or a direction this does not know.
fn turned(source: &str) -> Option<String> {
	let mut at = 0;
	let mut front_matter = false;
	for (index, line) in source.split_inclusive('\n').enumerate() {
		let start = at;
		at += line.len();
		let text = line.trim();
		if front_matter {
			front_matter = text != "---";
			continue;
		}
		if index == 0 && text == "---" {
			front_matter = true;
			continue;
		}
		if text.is_empty() || text.starts_with("%%") {
			continue;
		}
		let head = line.trim_start();
		let keyword = ["flowchart", "graph"].into_iter().find(|keyword| {
			head.strip_prefix(keyword).is_some_and(|rest| {
				rest
					.chars()
					.next()
					.is_none_or(|c| c.is_whitespace() || c == ';')
			})
		})?;
		let after = start + (line.len() - head.len()) + keyword.len();
		let rest = &source[after..at];
		let word = rest.trim_start();
		let from = at - word.len();
		let word = &word[..word
			.find(|c: char| c.is_whitespace() || c == ';')
			.unwrap_or(word.len())];
		let (replace, with) = match word {
			"" => (after..after, " LR"),
			"TB" | "TD" | "BT" => (from..from + 2, "LR"),
			"LR" | "RL" => (from..from + 2, "TD"),
			_ => return None,
		};
		let mut out = String::with_capacity(source.len() + with.len());
		out.push_str(&source[..replace.start]);
		out.push_str(with);
		out.push_str(&source[replace.end..]);
		return Some(out);
	}
	None
}

/// A fence's flowchart both ways ([`attach_fence`]).
struct Turn {
	/// The authored source.
	authored: Arc<str>,
	/// The source laid out the other way ([`turned`]).
	turned:   Arc<str>,
	/// Whether the fence shows the turned layout.
	shown:    Cell<bool>,
	/// Keeps both layouts cached while the fence lives.
	_pins:    [Shown; 2],
}

/// Shows `authored` or `turned` in fence `host`, whichever its width
/// favours ([`fit_turn`]), again whenever the host's size changes.
fn observe_turn(
	doc: &mut Document,
	host: NodeId,
	authored: Arc<str>,
	turned: Arc<str>,
) -> Rc<Turn> {
	let turn = Rc::new(Turn {
		_pins: [Shown::new(source_hash(&authored)), Shown::new(source_hash(&turned))],
		authored,
		turned,
		shown: Cell::new(false),
	});
	let observed = Rc::clone(&turn);
	doc.observe_size(host, move |doc, host, _| fit_turn(doc, host, &observed));
	turn
}

/// Shows `turn`'s turned layout in `host` when it fits the host's content
/// width at [`TURN_GAIN`] times the authored layout's scale, else the
/// authored one. A turned layout not laid out yet is requested, and the host
/// told again once it lands.
fn fit_turn(doc: &mut Document, host: NodeId, turn: &Rc<Turn>) {
	let width = doc.content_size(host).w;
	let waiting = doc
		.children(host)
		.first()
		.is_some_and(|&child| doc.has_class(child, "mmd-wait"));
	if width <= 0.0 || waiting {
		return;
	}
	let turned_hash = source_hash(&turn.turned);
	let Some(Some(authored)) = ready_size(source_hash(&turn.authored)) else {
		return;
	};
	let turned = match ready_size(turned_hash) {
		Some(Some(turned)) => turned,
		Some(None) => return,
		None => {
			request_layout((turned_hash, theme_at(doc, host)), &turn.turned, doc.work_wake());
			let turn = Rc::clone(turn);
			doc.after_work_for(host, move |doc| {
				if doc.contains(host) && ready_size(turned_hash).is_none() {
					return false;
				}
				if doc.contains(host) {
					fit_turn(doc, host, &turn);
				}
				true
			});
			return;
		},
	};
	let scale = |diagram: &Diagram| (width / diagram.width).min(1.0);
	let turn_it = scale(&turned) >= TURN_GAIN * scale(&authored);
	if turn_it == turn.shown.get() {
		return;
	}
	turn.shown.set(turn_it);
	let (source, layout) = if turn_it {
		(&turn.turned, turned)
	} else {
		(&turn.authored, authored)
	};
	show(doc, host, Arc::clone(source), DiagramFit::Natural, Some(&layout), true);
}

/// Marks the host and gives labelled diagrams image semantics.
fn label_host(doc: &mut Document, host: NodeId, label: Option<String>) {
	doc.add_class(host, "mmd");
	match label {
		Some(label) => {
			doc.set_attr(host, "role", "img");
			doc.set_attr(host, "aria-label", label);
		},
		None => {
			doc.remove_attr(host, "role");
			doc.remove_attr(host, "aria-label");
		},
	}
}

/// Each arm owns a distinct retained slot in the same host template.
enum HostChild<'a> {
	Wait,
	Svg,
	Fallback(&'a str),
}

fn patch_host(doc: &mut Document, host: NodeId, child: HostChild<'_>) -> NodeId {
	let mut shown = NodeId::default();
	ui!(patch doc, host =>
		<div class:failed={matches!(child, HostChild::Fallback(_))}>
			match child {
				HostChild::Wait => <div ref={&mut shown} class="mmd-wait"/>,
				HostChild::Svg => <svg ref={&mut shown}/>,
				HostChild::Fallback(source) => <pre ref={&mut shown} class="mmd-fallback">{source}</pre>,
			}
		</div>
	);
	shown
}

/// Shows a known layout (of any theme: only its size is read) or the source
/// of a rejected diagram.
fn show(
	doc: &mut Document,
	host: NodeId,
	source: Arc<str>,
	fit: DiagramFit,
	layout: Option<&Diagram>,
	asynchronous: bool,
) -> NodeId {
	let Some(layout) = layout else {
		return patch_host(doc, host, HostChild::Fallback(&source));
	};
	let svg = patch_host(doc, host, HostChild::Svg);
	doc.set_intrinsic(
		svg,
		(fit == DiagramFit::Natural).then(|| gfx::Size::new(layout.width, layout.height)),
	);
	doc.set_painted(svg, DiagramPaint::new(source, fit, asynchronous));
	svg
}

/// Cached entries above which a sweep looks for idle ones.
const SWEEP_AT: usize = 32;

/// Cache insertions after which an unused entry of a source no painter shows
/// may go.
const IDLE: u64 = 32;

/// A cached value and the [`CLOCK`] reading of its last use.
struct Used<T> {
	/// The cached value.
	value: T,
	/// [`CLOCK`] when the entry was inserted or last used.
	tick:  u64,
}

impl<T> Used<T> {
	/// A new entry, counted as an insertion.
	fn new(value: T) -> Self {
		let tick = CLOCK.get() + 1;
		CLOCK.set(tick);
		Self { value, tick }
	}

	/// The value, marked as used now.
	fn touch(&mut self) -> &T {
		self.tick = CLOCK.get();
		&self.value
	}
}

/// Drops the entries that no painter shows and that no insertion or use has
/// kept for [`IDLE`] insertions, once the cache holds over [`SWEEP_AT`].
fn sweep<T>(cache: &mut HashMap<(u64, Theme), Used<T>>) {
	if cache.len() <= SWEEP_AT {
		return;
	}
	let now = CLOCK.get();
	SHOWN.with_borrow(|shown| {
		cache.retain(|&(hash, _), used| shown.contains_key(&hash) || now - used.tick <= IDLE);
	});
}

/// Rendered diagrams per (source hash, theme); `None` caches a render failure.
type DiagramCache = HashMap<CacheKey, Used<Option<Arc<Diagram>>>>;

/// One rendered source in one page theme.
type CacheKey = (u64, Theme);

thread_local! {
	/// Rendered diagrams per (source hash, theme).
	static DIAGRAMS: RefCell<DiagramCache> = RefCell::new(HashMap::default());
	/// Cache insertions so far, the age of [`Used`] entries.
	static CLOCK: Cell<u64> = const { Cell::new(0) };
	/// Painters alive per source hash: their diagrams stay cached.
	static SHOWN: RefCell<HashMap<u64, usize>> = RefCell::new(HashMap::default());
	/// The retained drawing worker and cache of this (UI) thread.
	static DRAWINGS: RefCell<Drawings> = RefCell::new(Drawings::new());
	/// Foreground work was queued since the last layout settler.
	static LAYOUT_QUEUED: Cell<bool> = const { Cell::new(false) };
	/// The page fonts ([`crate::adopt_fonts`]) for diagrams laid out
	/// ([`diagram`]) or exported ([`diagram_picture`], [`diagram_svg`]) on this
	/// thread.
	static FONTS: Fonts = crate::page_fonts();
	/// Diagram recordings made on this thread.
	#[cfg(test)]
	static RECORDS: Cell<u32> = const { Cell::new(0) };
}

/// Mermaid `source` laid out in the kit's colors for `appearance` as a
/// picture that stands on its own (Copy Image), or `None` when the source
/// does not render.
///
/// `scale` device px per CSS px (capped at 16 Mpx) over the theme's paper;
/// laid out and parsed on this thread, drawn by
/// [`stencil_ui::Document::picture_for`].
pub fn diagram_picture(source: &str, appearance: Appearance, scale: f32) -> Option<Picture> {
	let theme = kit_theme(appearance);
	let diagram = diagram(source, &theme)?;
	let parsed = FONTS.with(|fonts| Parsed::new(&diagram, fonts).ok())?;
	let picture = Picture::for_copy(parsed.svg().clone(), scale)?;
	Some(Picture { background: Some(theme.paper.into()), ..picture })
}

/// Mermaid `source` drawn in the kit's colors for `appearance` as a
/// standalone SVG over the theme's paper, text as outlines (a viewer shows it
/// without the page fonts). `None` when the source does not render.
pub fn diagram_svg(source: &str, appearance: Appearance) -> Option<String> {
	let theme = kit_theme(appearance);
	let diagram = diagram(source, &theme)?;
	let parsed = FONTS.with(|fonts| Parsed::new(&diagram, fonts).ok())?;
	Some(parsed.to_svg(theme.paper.into()))
}

/// The kit's diagram colors for `appearance`.
const fn kit_theme(appearance: Appearance) -> Theme {
	match appearance {
		Appearance::Light => Theme::LIGHT,
		Appearance::Dark => Theme::DARK,
	}
}

/// The tokens a diagram's colors come from, in [`Theme`] field order: paper,
/// fg, muted, surface, border, accent.
const INKS: [&str; 6] =
	["--fig-paper", "--fig-fg", "--fig-muted", "--fig-surface", "--fig-border", "--fig-accent"];

/// A diagram element's [`INKS`] as last read: parsed again only when one
/// changes.
#[derive(Default)]
struct Inks {
	colors:  [VarColor; INKS.len()],
	backing: VarColor,
}

impl Inks {
	/// The colors `style` holds, each unset (or not a color) one `base`'s.
	/// Translucent paper is composited over the theme's popover face.
	fn theme(&mut self, style: &ComputedStyle, base: &Theme) -> Theme {
		for (color, name) in self.colors.iter_mut().zip(INKS) {
			color.sync(style, name);
		}
		let ink = |at: usize, or: Rgba8| self.colors[at].color().map_or(or, |c| c.to_rgba8());
		let paper = ink(0, base.paper.into());
		let paper = if paper.a() == 255 {
			paper.rgb()
		} else {
			self.backing.sync(style, "--bg-6");
			let backing = self.backing.get(base.paper.into()).to_rgba8();
			base.with_paper(backing).with_paper(paper).paper
		};
		Theme {
			paper,
			fg: ink(1, base.fg),
			muted: ink(2, base.muted),
			surface: ink(3, base.surface),
			border: ink(4, base.border),
			accent: ink(5, base.accent),
		}
	}
}

/// The colors a diagram at `node` draws in, read before it is styled: from
/// its nearest ancestor (or itself) styled with the tokens, else the kit's
/// for the document's appearance.
fn theme_at(doc: &Document, node: NodeId) -> Theme {
	let base = kit_theme(Appearance::current(doc));
	let mut at = Some(node);
	while let Some(id) = at {
		let style = &doc.node(id).style().computed;
		if style.var(INKS[0]).is_some() {
			return Inks::default().theme(style, &base);
		}
		at = doc.parent(id);
	}
	base
}

/// A request for the worker.
struct Job {
	/// Cache key shared with the UI.
	key:   CacheKey,
	/// What to build.
	work:  Work,
	/// Documents to wake after delivering it; `None` after delivery.
	wakes: Arc<Wakes>,
}

/// Wakers waiting for one job.
type Wakes = Mutex<Option<Vec<Wake>>>;

/// What a worker prepares.
enum Work {
	/// Prepare retained drawing geometry.
	Prepare(Arc<Diagram>),
	/// Layout and prepare retained geometry from source.
	Render(Arc<str>),
}

/// A finished layout and retained drawing.
struct Done {
	/// Cache key: (source hash, theme).
	key:     CacheKey,
	/// The render, `None` when merman rejected the source.
	diagram: Option<Arc<Diagram>>,
	/// Retained geometry, `None` when SVG parsing failed.
	drawing: Option<Arc<Drawing>>,
}

/// Diagrams prepared off the UI thread and retained at every drawing size.
struct Drawings {
	/// Runs the jobs.
	worker:  Worker,
	/// Keys sent and not received yet.
	pending: HashMap<CacheKey, Pending>,
	/// Retained drawings; `None` caches a preparation failure.
	ready:   HashMap<CacheKey, Used<Option<Arc<Drawing>>>>,
}

/// A job in flight, possibly awaited by a visible fence.
struct Pending {
	/// Documents subscribed to the result.
	wakes:  Arc<Wakes>,
	/// A fence needs this layout at the current virtual time.
	layout: bool,
}

impl Drawings {
	/// Starts the worker.
	fn new() -> Self {
		Self { worker: Worker::spawn(), pending: HashMap::default(), ready: HashMap::default() }
	}

	/// Queues each source and theme once, independent of its rendered size.
	fn request(&mut self, key: CacheKey, wake: Option<Wake>, work: impl FnOnce() -> Work) {
		if wake.is_none() && self.ready.contains_key(&key) {
			return;
		}
		if let Some(pending) = self.pending.get_mut(&key) {
			if let Some(wake) = wake {
				pending.layout = true;
				let mut wakes = pending.wakes.lock();
				if let Some(wakes) = wakes.as_mut() {
					wakes.push(wake);
				} else {
					wake.wake();
				}
			}
			return;
		}
		let layout = wake.is_some();
		let wakes = Arc::new(Mutex::new(Some(wake.into_iter().collect())));
		let job = Job { key, work: work(), wakes: Arc::clone(&wakes) };
		if self.worker.send(job) {
			self.pending.insert(key, Pending { wakes, layout });
		} else {
			self.finished(Done { key, diagram: None, drawing: None });
			notify(&wakes);
		}
	}

	/// Frees the drawings and layouts of sources no longer shown.
	fn sweep(&mut self) {
		sweep(&mut self.ready);
		DIAGRAMS.with_borrow_mut(sweep);
	}

	/// Takes finished geometry and layouts. With `block`, waits for all
	/// pending jobs. Returns whether any drawing arrived.
	fn receive(&mut self, wait: impl Fn(&Self) -> bool) -> bool {
		let mut any = false;
		loop {
			let waiting = wait(self) && !self.pending.is_empty();
			let Some(done) = self.worker.recv(waiting) else {
				if waiting {
					// The worker is gone: nothing pending will arrive.
					for (key, _) in std::mem::take(&mut self.pending) {
						self.finished(Done { key, diagram: None, drawing: None });
					}
				}
				self.sweep();
				return any;
			};
			self.pending.remove(&done.key);
			self.finished(done);
			any = true;
		}
	}

	/// Caches a finished result, including rejection by the renderer.
	fn finished(&mut self, done: Done) {
		self.ready.insert(done.key, Used::new(done.drawing));
		DIAGRAMS.with_borrow_mut(|cache| {
			cache
				.entry(done.key)
				.or_insert_with(|| Used::new(done.diagram));
		});
	}
}

/// Job execution with the page fonts.
struct Jobs {
	/// Fonts text outlines are drawn with, loaded by the first job (the
	/// worker may start before a document gave the page fonts).
	fonts: LazyCell<Fonts>,
}

impl Jobs {
	/// Fonts that load with the first job.
	fn new() -> Self {
		Self { fonts: LazyCell::new(crate::page_fonts) }
	}

	/// Runs `job`; the UI deduplicates requests by source and theme.
	fn run(&self, job: Job) -> Done {
		let key = job.key;
		let diagram = match job.work {
			Work::Prepare(diagram) => Some(diagram),
			Work::Render(source) => render(&source, &key.1, &self.fonts).map(Arc::new),
		};
		let drawing = diagram.as_ref().and_then(|diagram| {
			let _span = tracing::trace_span!("diagram_parse").entered();
			Parsed::new(diagram, &self.fonts)
				.inspect_err(|e| tracing::debug!(error = %e, "cannot parse a diagram"))
				.ok()
				.map(|parsed| Arc::clone(parsed.svg().drawing()))
		});
		Done { key, diagram, drawing }
	}
}

/// The worker thread's channels.
#[cfg(native)]
struct Worker {
	/// Requests to the worker.
	jobs: flume::Sender<Job>,
	/// Finished jobs from the worker.
	done: flume::Receiver<Done>,
}

#[cfg(native)]
impl Worker {
	/// Starts the worker thread, in the user class: diagrams on screen wait
	/// for it. When the OS refuses the thread its channels close with it,
	/// and every job finishes undrawn.
	fn spawn() -> Self {
		let (jobs, requests) = flume::unbounded::<Job>();
		let (finished, done) = flume::unbounded();
		if let Err(error) =
			Builder::new("stencil-diagram-svg", Qos::User).spawn(move || work(&requests, &finished))
		{
			tracing::warn!(%error, "cannot start the diagram SVG thread");
		}
		Self { jobs, done }
	}

	/// Queues `job`; `false` when the worker is gone.
	#[expect(clippy::needless_pass_by_ref_mut, reason = "same signature as the wasm32 queue")]
	fn send(&mut self, job: Job) -> bool {
		self.jobs.send(job).is_ok()
	}

	/// The next finished job, waiting for one with `block`; `None` when none
	/// is finished (or the worker is gone).
	#[expect(clippy::needless_pass_by_ref_mut, reason = "same signature as the wasm32 queue")]
	fn recv(&mut self, block: bool) -> Option<Done> {
		if block {
			self.done.recv().ok()
		} else {
			self.done.try_recv().ok()
		}
	}
}

/// SVG preparation queued for the UI thread (wasm32 has no threads).
#[cfg(wasm)]
struct Worker {
	/// Job execution.
	jobs:   Jobs,
	/// Preparation jobs not run yet.
	queued: VecDeque<Job>,
}

#[cfg(wasm)]
impl Worker {
	/// An empty queue.
	fn spawn() -> Self {
		Self { jobs: Jobs::new(), queued: VecDeque::new() }
	}

	/// Queues SVG preparation.
	fn send(&mut self, job: Job) -> bool {
		notify(&job.wakes);
		self.queued.push_back(job);
		true
	}

	/// Runs the next queued preparation (synchronously, so `block` changes
	/// nothing).
	fn recv(&mut self, _block: bool) -> Option<Done> {
		let job = self.queued.pop_front()?;
		Some(self.jobs.run(job))
	}
}

/// The worker loop: runs jobs in order until the UI thread hangs up.
#[cfg(native)]
fn work(requests: &flume::Receiver<Job>, finished: &flume::Sender<Done>) {
	let jobs = Jobs::new();
	while let Ok(job) = requests.recv() {
		let wakes = Arc::clone(&job.wakes);
		if finished.send(jobs.run(job)).is_err() {
			return;
		}
		notify(&wakes);
	}
}

/// Wakes the consumers of this job, after its result was sent.
fn notify(wakes: &Wakes) {
	let wakes = wakes.lock().take().unwrap_or_default();
	for wake in wakes {
		wake.wake();
	}
}

/// Requests foreground layout and geometry without waiting on the UI thread.
fn request_layout(key: CacheKey, source: &Arc<str>, wake: Wake) {
	LAYOUT_QUEUED.set(true);
	DRAWINGS.with_borrow_mut(|drawings| {
		drawings.request(key, Some(wake), || Work::Render(Arc::clone(source)));
	});
}

/// Waits for cold layouts before a headless frame at the same virtual time.
/// Does not wait for already sized drawings.
pub fn settle_layouts() -> bool {
	if !LAYOUT_QUEUED.replace(false) {
		return false;
	}
	DRAWINGS.with_borrow_mut(|drawings| {
		drawings.receive(|d| d.pending.values().any(|job| job.layout));
	});
	true
}

/// Blocks until every diagram drawing requested so far is prepared.
/// Returns whether any arrived: painting again then shows them (hosts call
/// this before capturing a frame so every diagram is in it).
pub fn settle_diagrams() -> bool {
	DRAWINGS.with_borrow_mut(|drawings| drawings.receive(|_| true))
}

/// Hash of a diagram source.
fn source_hash(source: &str) -> u64 {
	let mut hasher = stencil_hash::hasher();
	source.hash(&mut hasher);
	hasher.finish()
}

/// Looks up a completed layout, distinguishing a cache miss from rejection.
#[expect(
	clippy::option_option,
	reason = "outer None is a cache miss, inner None a rejected layout"
)]
fn cached_layout(key: CacheKey) -> Option<Option<Arc<Diagram>>> {
	DIAGRAMS.with_borrow_mut(|cache| cache.get_mut(&key).map(|used| used.touch().clone()))
}

/// Takes an already completed layout without waiting, including worker output
/// not yet in the cache.
#[expect(clippy::option_option, reason = "outer None is a miss, inner None a rejected layout")]
fn ready_layout(key: CacheKey) -> Option<Option<Arc<Diagram>>> {
	cached_layout(key).or_else(|| {
		DRAWINGS.with_borrow_mut(|drawings| drawings.receive(|_| false));
		cached_layout(key)
	})
}

/// A completed layout of source `hash` in any theme (they differ only in
/// colors: its size), distinguishing a miss from rejection.
#[expect(clippy::option_option, reason = "outer None is a miss, inner None a rejected layout")]
fn cached_size(hash: u64) -> Option<Option<Arc<Diagram>>> {
	DIAGRAMS.with_borrow_mut(|cache| {
		cache
			.iter_mut()
			.find(|((at, _), _)| *at == hash)
			.map(|(_, used)| used.touch().clone())
	})
}

/// [`cached_size`], taking worker output not yet in the cache first.
#[expect(clippy::option_option, reason = "outer None is a miss, inner None a rejected layout")]
fn ready_size(hash: u64) -> Option<Option<Arc<Diagram>>> {
	cached_size(hash).or_else(|| {
		DRAWINGS.with_borrow_mut(|drawings| drawings.receive(|_| false));
		cached_size(hash)
	})
}

/// `source` laid out and drawn for `theme`, cached (renders the worker
/// finished ahead included).
fn diagram(source: &str, theme: &Theme) -> Option<Arc<Diagram>> {
	let key = (source_hash(source), *theme);
	if let Some(diagram) = cached_layout(key) {
		return diagram;
	}
	DRAWINGS.with_borrow_mut(|drawings| {
		// The worker may have this layout in hand: finish it instead of
		// rendering the same source and theme a second time.
		drawings.receive(|d| d.pending.contains_key(&key));
	});
	if let Some(diagram) = cached_layout(key) {
		return diagram;
	}
	let rendered = FONTS
		.with(|fonts| render(source, theme, fonts))
		.map(Arc::new);
	DIAGRAMS.with_borrow_mut(|cache| cache.insert(key, Used::new(rendered.clone())));
	DRAWINGS.with_borrow_mut(Drawings::sweep);
	rendered
}

/// Renders `source` with merman for `theme`, measuring with `fonts`.
fn render(source: &str, theme: &Theme, fonts: &Fonts) -> Option<Diagram> {
	let _span = tracing::trace_span!("diagram_render", bytes = source.len()).entered();
	let rendered = stencil_diagram::render(source, theme, fonts).ok();
	if rendered.is_none() {
		// The error may quote the user's source: only its size is logged.
		tracing::debug!(bytes = source.len(), "a diagram does not render");
	}
	rendered
}

/// Where a `w`×`h` diagram lands in box `rect` per `fit`, and whether it is
/// clipped to the box (`slice`); `None` for empty sizes.
fn place(fit: DiagramFit, rect: gfx::Rect, w: f32, h: f32) -> Option<(gfx::Rect, bool)> {
	if rect.w <= 0.0 || rect.h <= 0.0 || w <= 0.0 || h <= 0.0 {
		return None;
	}
	let slice = fit == DiagramFit::Auto && w / h <= 1.6;
	let s = if slice {
		(rect.w / w).max(rect.h / h)
	} else {
		(rect.w / w).min(rect.h / h)
	};
	let (dw, dh) = (w * s, h * s);
	let x = rect.x + (rect.w - dw) * 0.5;
	let y = if slice {
		rect.y
	} else {
		rect.y + (rect.h - dh) * 0.5
	};
	Some((gfx::Rect::new(x, y, dw, dh), slice))
}

/// Retained geometry for a source and theme, requesting it only once. Until
/// parsing finishes, ask for another frame.
fn drawing(cx: &PaintCx<'_>, diagram: &Arc<Diagram>, key: CacheKey) -> Option<Arc<Drawing>> {
	let (drawing, waiting) = DRAWINGS.with_borrow_mut(|drawings| {
		drawings.receive(|_| false);
		drawings.request(key, None, || Work::Prepare(Arc::clone(diagram)));
		let ready = drawings.ready.get_mut(&key);
		(ready.and_then(|used| used.touch().clone()), drawings.pending.contains_key(&key))
	});
	if waiting {
		cx.request_frame();
	}
	drawing
}

/// Keeps a pending or painted fence's cached layouts alive.
struct Shown(u64);

impl Shown {
	/// Pins every theme of `hash` until this view goes away.
	fn new(hash: u64) -> Self {
		SHOWN.with_borrow_mut(|shown| *shown.entry(hash).or_default() += 1);
		Self(hash)
	}
}

/// The `<svg>` content: the diagram of `source` placed per `fit` in the
/// content box (inside the border box, so the default ink holds).
struct DiagramPaint {
	/// The mermaid source.
	source:       Arc<str>,
	/// The source hash and its cache pin.
	shown:        Shown,
	/// Placement inside the box.
	fit:          DiagramFit,
	/// Keep layout asynchronous even when an already mounted fence changes
	/// theme.
	asynchronous: bool,
	/// The colors its style holds.
	inks:         Inks,
	/// The last drawing painted: it stands in while the drawing for new
	/// colors is prepared.
	last:         Option<Shot>,
}

/// A drawing a [`DiagramPaint`] painted.
struct Shot {
	/// Its source and theme.
	key:     CacheKey,
	/// The retained geometry.
	drawing: Arc<Drawing>,
	/// The diagram's size in CSS px.
	size:    (f32, f32),
}

impl DiagramPaint {
	/// A painter of `source`, which keeps its diagram cached while alive.
	fn new(source: Arc<str>, fit: DiagramFit, asynchronous: bool) -> Self {
		let shown = Shown::new(source_hash(&source));
		Self { source, shown, fit, asynchronous, inks: Inks::default(), last: None }
	}
}

impl Drop for Shown {
	fn drop(&mut self) {
		// The thread's locals may be gone when the UI drops at thread exit.
		let _ = SHOWN.try_with(|shown| {
			let mut shown = shown.borrow_mut();
			if let Some(count) = shown.get_mut(&self.0) {
				*count -= 1;
				if *count == 0 {
					shown.remove(&self.0);
				}
			}
		});
	}
}

impl Painted for DiagramPaint {
	/// Places retained SVG per `fit` in the content box, in the colors its
	/// style holds; until that drawing is ready, the last one painted.
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let base = kit_theme(Appearance::current(cx.doc));
		let theme = self.inks.theme(cx.style, &base);
		let key = (self.shown.0, theme);
		let layout = if self.asynchronous {
			if let Some(layout) = ready_layout(key) {
				layout
			} else {
				request_layout(key, &self.source, Wake::Noop);
				cx.request_frame();
				self.paint_last(cx);
				return;
			}
		} else {
			diagram(&self.source, &theme)
		};
		let Some(diagram) = layout else {
			return;
		};
		let Some(drawing) = drawing(cx, &diagram, key) else {
			self.paint_last(cx);
			return;
		};
		let shot = Shot { key, drawing, size: (diagram.width, diagram.height) };
		record(cx, &shot, self.fit);
		self.last = Some(shot);
	}
}

impl DiagramPaint {
	/// Paints the last drawing painted, if any.
	fn paint_last(&self, cx: &mut PaintCx<'_>) {
		if let Some(shot) = &self.last {
			record(cx, shot, self.fit);
		}
	}
}

/// Records `shot` placed per `fit` in the content box, once per source and
/// theme while the box keeps its size.
fn record(cx: &mut PaintCx<'_>, shot: &Shot, fit: DiagramFit) {
	let rect = cx.content.raw();
	let (w, h) = shot.size;
	if place(fit, rect, w, h).is_none() {
		return;
	}
	let mut hasher = stencil_hash::hasher();
	shot.key.hash(&mut hasher);
	let drawing = Arc::clone(&shot.drawing);
	cx.retained(hasher.finish(), 0, stencil_ui::PxRect::new(rect), move |cx| {
		#[cfg(test)]
		RECORDS.set(RECORDS.get() + 1);
		let rect = cx.content.raw();
		let Some((dest, slice)) = place(fit, rect, w, h) else {
			return;
		};
		if slice {
			cx.scene.push_clip(rect, gfx::Radii::ZERO);
		}
		drawing.draw(cx.scene, dest, &Look::default());
		if slice {
			cx.scene.pop_clip();
		}
	});
}

#[cfg(test)]
mod tests {
	use stencil_color::Rgb8;
	use stencil_ui::Document;

	use super::*;

	#[test]
	fn translucent_floating_paper_keeps_diagram_labels_readable() {
		let mut doc = Document::new();
		let host = doc.create(Tag::Div);
		doc.append(doc.body(), host);
		let svg = doc.create(Tag::Svg);
		doc.append(host, svg);
		let wash = "rgb(from var(--fig-fg) r g b / 3%)";
		for (appearance, backing, ink, paper, expected) in [
			(Appearance::Light, "#eceff4", "#3b4252", wash, 0xe6eaef),
			(Appearance::Dark, "#2e3440", "#eceff4", wash, 0x343a46),
			(Appearance::Light, "#2e3440", "#3b4252", "#e1e7ed", 0xe1e7ed),
			(Appearance::Light, "initial", "#3b4252", wash, 0xf9f9fa),
		] {
			appearance.apply(&mut doc);
			doc.set_style(host, format!("--bg-6:{backing};--fig-fg:{ink};--fig-paper:{paper}"));
			doc.update(0.0);
			let theme = theme_at(&doc, svg);
			assert_eq!(theme.paper, Rgb8::from_u32(expected), "{appearance:?} {paper}");
			assert!(theme.fg.rgb().contrast(theme.paper) >= 4.5, "{appearance:?} {paper}");
		}
	}

	/// `DiagramView::mount` and `patch_component` work directly on `&mut
	/// Document`.
	#[test]
	fn retained_diagram_mounts_and_patches_on_document() {
		let mut doc = Document::new();
		let body = doc.body();
		let handle = DiagramView::default()
			.source("flowchart LR\n  A --> B")
			.label("Flow")
			.mount(&mut doc, body);
		assert!(doc.has_class(handle.root, "mmd"));
		assert!(!doc.has_class(handle.root, "failed"));
		assert_eq!(
			doc.attr(handle.root, "aria-label")
				.and_then(|v| v.text())
				.as_deref(),
			Some("Flow")
		);
		let svg = doc.children(handle.root)[0];
		doc.patch_component::<DiagramView>(
			handle.root,
			DiagramView::default().source("not a diagram"),
		);
		assert!(doc.has_class(handle.root, "failed"));
		assert!(!doc.contains(svg));
		assert!(doc.has_class(doc.children(handle.root)[0], "mmd-fallback"));
	}

	/// Cold fences wake the UI, and success and rejection both survive a
	/// remount.
	#[test]
	fn fence_settles_and_remounts_from_cache() {
		let mut doc = Document::new();
		let (tx, rx) = flume::bounded(1);
		doc.set_work_wake(Wake::Channel(tx));
		let cases = [
			(Arc::<str>::from("flowchart LR\n  Start --> Finish"), false),
			(Arc::<str>::from("not a mermaid diagram"), true),
		];
		let hosts = cases.each_ref().map(|(source, _)| {
			let host = doc.create(Tag::Div);
			let body = doc.body();
			doc.append(body, host);
			attach_fence(&mut doc, host, Arc::clone(source), String::from("Mermaid"));
			assert!(doc.has_class(doc.children(host)[0], "mmd-wait"));
			host
		});
		rx.recv_timeout(std::time::Duration::from_secs(10))
			.expect("the renderer wakes the UI");
		assert!(settle_layouts());
		doc.run_callbacks();
		for ((source, fails), host) in cases.into_iter().zip(hosts) {
			assert_eq!(doc.has_class(host, "failed"), fails);
			let child = doc.children(host)[0];
			assert!(!doc.has_class(child, "mmd-wait"));
			assert_eq!(doc.has_class(child, "mmd-fallback"), fails);
			let remount = doc.create(Tag::Div);
			let body = doc.body();
			doc.append(body, remount);
			attach_fence(&mut doc, remount, source, String::from("Mermaid"));
			assert!(!doc.has_class(doc.children(remount)[0], "mmd-wait"));
		}
		assert!(!settle_layouts(), "both remounts were cache hits");
	}

	#[test]
	fn turned_swaps_a_flowchart_header_direction() {
		for (source, expected) in [
			("flowchart LR\n  a --> b", Some("flowchart TD\n  a --> b")),
			("graph RL;a-->b", Some("graph TD;a-->b")),
			("flowchart BT", Some("flowchart LR")),
			("graph\n  a --> b", Some("graph LR\n  a --> b")),
			("graph;a-->b", Some("graph LR;a-->b")),
			(
				"---\ntitle: flow\n---\n%%{init: {}}%%\n\n  flowchart TB\n  a --> b",
				Some("---\ntitle: flow\n---\n%%{init: {}}%%\n\n  flowchart LR\n  a --> b"),
			),
			("sequenceDiagram\n  a->>b: hi", None),
			("flowchart-elk LR\n  a --> b", None),
			("flowchart lr\n  a --> b", None),
		] {
			assert_eq!(turned(source).as_deref(), expected, "{source:?}");
		}
	}

	/// A left-to-right chain too wide for its fence is laid out top-down
	/// there, and left to right again once the fence is wide enough.
	#[test]
	fn a_flowchart_turns_to_fit_its_fence() {
		let mut doc = Document::new();
		doc.set_work_wake(Wake::Noop);
		let host = doc.create(Tag::Div);
		let body = doc.body();
		doc.append(body, host);
		let chain =
			"flowchart LR\n  fetch --> parse --> validate --> transform --> store --> publish";
		attach_fence(&mut doc, host, Arc::from(chain), String::from("Mermaid"));
		let top_down = |doc: &mut Document, width: f32| {
			doc.set_style(host, format!("width:{width}px;padding:0 20px"));
			for _ in 0..3 {
				settle_layouts();
				doc.run_callbacks();
				doc.begin_layout_batch();
				doc.finish_layout(|_| {});
			}
			let svg = doc.children(host)[0];
			let size = doc.node(svg).intrinsic.expect("the diagram is drawn");
			size.h > size.w
		};
		assert!(top_down(&mut doc, 240.0), "a narrow fence turns the chain");
		assert!(!top_down(&mut doc, 2000.0), "a wide one shows it as authored");
		assert!(top_down(&mut doc, 240.0), "and narrow again turns it back");
	}

	/// A diagram's recording is reused while it scrolls and repaints, and
	/// recorded again for a new theme.
	#[test]
	fn diagrams_record_once_per_theme() {
		let Ok(gpu) = gfx::Gpu::new() else {
			tracing::warn!("no GPU; skipping");
			return;
		};
		let mut fonts = stencil_ui::text::FontSystem::new();
		stencil_theme_geist::GEIST
			.register_fonts(&mut fonts)
			.expect("the Geist faces parse");
		crate::adopt_fonts(&fonts);
		let mut renderer = gfx::Renderer::new(&gpu);
		let mut doc = Document::new();
		let errors =
			doc.add_sheet("t.css", "body{margin:0}svg{display:block;width:200px;height:120px}");
		assert!(errors.is_empty(), "{errors:?}");
		doc.set_viewport(200.0, 120.0, 1.0);
		let svg = doc.create(Tag::Svg);
		let body = doc.body();
		doc.append(body, svg);
		doc.set_painted(
			svg,
			DiagramPaint::new(Arc::from("graph TD\n  A --> B"), DiagramFit::Contain, false),
		);
		let mut now = 0.0;
		let mut frame = |doc: &mut Document| {
			doc.mark_paint(svg);
			doc.update(now);
			doc.scene(&gpu, &mut renderer);
			now += 16.0;
			settle_diagrams();
			RECORDS.get()
		};
		frame(&mut doc);
		assert_eq!(frame(&mut doc), 1, "the drawing records once ready");
		assert_eq!(frame(&mut doc), 1, "repainting reuses the recording");
		let root = doc.root();
		doc.set_attr(root, "data-theme", "dark");
		frame(&mut doc);
		assert_eq!(frame(&mut doc), 2, "a new theme records once");
		assert_eq!(frame(&mut doc), 2, "and is reused");
	}
}
