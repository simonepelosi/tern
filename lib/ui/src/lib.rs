//! Retained UI toolkit: a DOM-shaped document styled by real CSS.
//!
//! A [`Document`] is a tree of element and text nodes (`html > body > …`) built
//! once with the [`ui!`] macro and then mutated in place, like a browser DOM:
//! classes, attributes and inline styles change, nodes move, animations run.
//! Every frame [`Document::update`] runs the pipeline
//!
//! ```text
//! anim::tick ─▶ style::restyle ─▶ layout::layout ─▶ paint::build ─▶ gfx::Scene
//! ```
//!
//! and only redoes the work that dirty flags require. Event handlers, timers,
//! size observers and actions are registered directly on [`Document`].
//!
//! Profiling uses trace-level spans for style (with a restyled count),
//! layout (with a laid-out count), display-list building, paint order,
//! emission, hit testing, animation ticks, events and accessibility.
//! Drivers provide the enclosing frame spans and install the subscriber.
//!
//! # Example
//!
//! ```ignore
//! let mut doc = Document::new();
//! doc.add_style(css! { .nav-row { padding: 8px } });
//! let mut canvas = NodeId::default();
//! let body = doc.body();
//! ui!(retain &mut doc, body =>
//!     <nav class="nav-group">
//!         <button ref={&mut canvas} class="nav-row on">"Canvas"</button>
//!     </nav>
//! );
//! doc.toggle_class(canvas, "on", false);
//! ```
//!
//! [`ui!`] markup takes `"text"` and `{expr}` children, `class:name={bool}`,
//! typed style bindings (`style:width={w}`, a number being px for lengths,
//! and `style:--i={i}` for a custom property the stylesheet reads),
//! `if`/`match`, inline `<svg>` and keyed loops:
//! `for row in rows, key = row.id { <li>{row.name}</li> }`. A `NodeId`
//! filled by `ref={&mut id}` changes the element later, like a DOM handle:
//! [`Document::set_text`], [`Document::toggle_class`],
//! [`Document::set_attr`] and [`Document::style`], whose typed writes
//! (`doc.style(id).set(Property::Width, 251.0).var("--p", p)`) store numbers
//! instead of formatting and re-parsing CSS text.
//!
//! [`Document::now`] is the document time in ms, the clock CSS animations
//! and transitions run on. Per-frame motion CSS cannot express runs in
//! [`Document::on_refresh`], which reads `doc.now` every frame;
//! [`Document::after_for`] runs once after a delay:
//!
//! ```ignore
//! doc.on_refresh(move |doc| {
//!     let p = (doc.now / 2000.0).min(1.0);
//!     doc.set_text(counter, &format!("{}%", (p * 100.0).round()));
//!     p >= 1.0 // done: stop the calls
//! });
//! ```
//!
//! # Architecture
//!
//! Each pipeline stage is a module that owns two state types: a per-node one
//! stored on [`Node`] and a per-document one stored on [`Document`]:
//!
//! | module | per node | per document | job |
//! |---|---|---|---|
//! | [`style`] | [`style::NodeStyle`] | [`style::Styles`] | cascade, `var()`, inheritance, computed values |
//! | [`anim`] | [`anim::NodeAnim`] | [`anim::AnimState`] | transitions, `@keyframes`, `animate()` |
//! | [`layout`] | [`layout::NodeLayout`] | [`layout::LayoutState`] | block/flex/grid/inline/table geometry |
//! | [`paint`] | [`paint::NodePaint`] | [`paint::PaintState`] | display list, layers, transforms, hit testing |
//! | [`input`] | [`input::NodeInput`] | [`input::InputState`] | dispatch, hover/focus, scrolling, gestures and touch, text fields, edit contexts, spell checking, drag and drop |
//! | [`a11y`] | — | [`a11y::A11yState`] | the AccessKit tree, assistive-technology actions |
//!
//! [`a11y`] turns the laid-out document into an AccessKit tree the way a
//! browser maps HTML and WAI-ARIA to platform accessibility APIs, updated
//! incrementally from the nodes that changed; drivers push the updates to the
//! window while an assistive technology is active and route its actions back
//! through [`Document::accessibility_action`].
//!
//! Native views (a web page the host draws) are the extensions' that own
//! them: the document keeps a slot per element showing one
//! ([`Document::native_slots`]), where it shows in paint order
//! ([`Document::native_layers`]), and what a view reports arrives at its
//! element as [`EventKind::Native`] ([`Document::native_event`]).
//!
//! Stateful components keep what their DOM does not show in typed per-node
//! state ([`Document::set_state`], [`Document::state`],
//! [`Document::state_mut`]): read by their handlers per event, freed with the
//! node, never touched by style, layout or paint.
//!
//! Content an app draws itself (a terminal grid, a canvas, an icon) is a
//! node's [`Painted`] value ([`Document::set_painted`]): one object that
//! paints, may size the node as a leaf, bounds its ink for culling and
//! reports its text to assistive technologies, reached typed through
//! [`Document::update_painted`] and [`Document::painted`].

extern crate self as stencil_ui;

pub mod a11y;
mod anchor;
pub mod anim;
mod atom;
pub mod callbacks;
mod component;
pub mod extension;
mod extents;
mod font_metrics;
mod frame;
pub mod glyphs;
pub mod headless;
mod highlight;
mod host;
/// The compiled translations for the UI engine.
pub mod i18n;
pub mod input;
mod items;
pub mod layout;
mod layout_motion;
mod lazy;
mod memo;
mod native_view;
pub mod paint;
mod painted;
mod painter_animation;
pub mod picture;
pub mod placement;
mod plugin;
pub mod retention;
#[cfg(feature = "capture")]
pub mod screenshot;
mod scroll_glide;
pub mod sense;
pub mod snapshot;
mod state;
pub mod style;
pub mod svg_mount;
pub mod top_layer;
mod tree;
mod visibility;
mod wheel_scroll;

pub use atom::Atom;
pub use callbacks::TimerId;
pub use component::{Handle, PatchAttr, PatchChild, RetainedComponent};
pub use extension::{
	CreateExtension, ElementExtension, ExtensionDesc, ExtensionId, FinishExtension, Interest,
	PrepareExtension, ReplaceText, SpanMemo, register_extension,
};
pub use extents::{Extents, Slice};
pub use font_metrics::ResolvedFont;
#[cfg(feature = "inspect")]
pub use frame::WorkTrace;
pub use frame::{FlushTimes, Preferences, StartedFrame, Zoom, finish_layout_with};
pub use highlight::TextHighlight;
pub use host::{
	HostCaps, HostConfig, HostPrefs, HostRequest, InputTuning, ScrollbarPolicy, SelectionHandles,
	SwipeTuning,
};
pub use input::{
	AccessibleText, BeforeInput, Blob, CARET_BLINK_TIMEOUT_MS, CaretAnimation, Code, CopyMarks,
	Cursor, DragData, DragEvent, DragKinds, DragOps, DropOp, EditCommand, EditContext, Event,
	EventKind, FieldBehavior, FieldLine, FieldMetrics, Held, HostText, InputEvent, Key, KeyEvent,
	KeyPress, Keymap, Modifiers, PaintedText, Pencil, PencilAction, PencilGesture, Physical,
	Pointer, PointerButton, PointerEvent, PointerSample, PointerType, PressFocus, ScrollBehavior,
	ScrollBlock, ScrollPhase, SelectionSerializer, Shortcut, ShortcutError, SourceCopy,
	SwipeDirection, SwipeKind, TextPos, TouchText, WheelEvent,
	spelling::{Misspelling, SpellChecker, SpellRequest},
};
pub use items::{
	ItemBand, ItemExtent, ItemPositions, ItemSelection, Items, ItemsRevision, MAX_EXTENT,
	MAX_LIVE_ROWS, Mount, Unmount,
};
pub use layout::AvailableSpace;
pub use layout_motion::{ExitTransition, Flip, FlipTravel, GlideFrom};
pub use native_view::{NativeHole, NativeLayer, NativeSlot, NativeView};
pub use paint::{
	ImageLimits, InlinePaintCx, PaintCounts, PaintCx, UrlLoader, UrlResource, WindowCorners,
	decode_image_url,
	functions::{
		FilterActive, FilterCx, FilterFnDesc, FilterReach, FilterToGfx, ImageToGfx, LayerShape,
		LayerShapeId, MAX_LAYER_SHAPES, PaintSource, Texture, register_filter_fn, register_image_fn,
		register_layer_shape, register_paint_source,
	},
	geometry::{DevicePx, LocalPx, PxRect, WindowPx},
};
pub use painted::Painted;
pub use painter_animation::PainterTimeline;
pub use plugin::Plugin;
pub use retention::Retention;
pub use scroll_glide::ScrollGlide;
pub use state::{Signal, SiteKey};
pub use stencil_color as color;
pub use stencil_css as css;
pub use stencil_css::{FilterFnId, ImageFnId, PaintSourceId};
pub use stencil_gfx as gfx;
/// The clipboard a paste reads (`stencil-input`'s), which hosts hand
/// documents and widgets (`stencil_window::Doc::paste`).
pub use stencil_input::{Clipboard, ClipboardData, MARKDOWN_FLAVOR};
/// Custom cursors a view registers once and shows as [`Cursor::Custom`]
/// (`stencil-input`'s registry, which hosts draw from).
pub use stencil_input::{CursorId, CursorImage, register_cursor};
pub use stencil_macros::Props;
/// The SVG evaluator's element vocabulary, used by [`Tag::SvgElement`].
pub use stencil_svg::eval::Element as SvgElement;
pub use stencil_text as text;
pub use style::{
	Bound, ComputedStyle, InlineStyle, PatchStyle, Reload, SCOPE_ATTR, Sheet, SheetInfo,
	SheetOrigin, Style, VarColor, VarValue,
};
#[cfg(feature = "inspect")]
pub use style::{Cascade, DeclStatus, InheritedTrace, TracedBlock, TracedDeclaration, TracedRule};
pub use tree::{
	AttrValue, Dirty, Document, ElementState, ImageKey, Node, NodeId, NodeKind, Nodes, Tag,
};
pub use visibility::ItemMeasure;
pub use wheel_scroll::WheelScroll;

/// Helpers reached through `$crate` by `ui!`, `sheet!` and `css!`.
#[doc(hidden)]
pub mod __private {
	pub use stencil_macros::{css_impl, sheet_impl, ui_impl};
}

/// Builds retained UI from markup (the grammar is `stencil_macros`' crate
/// docs).
///
/// `ui!(retain doc, parent => <div>…</div>)` patches the same root for this
/// source location and parent on every evaluation. `ui!(patch doc, root =>
/// <div>…</div>)` patches an existing root. These forms return the root ID.
/// The expansion names this crate through `$crate`, so it works under any
/// name.
/// Static slots mount once; interpolated text and `class:name={bool}` patch
/// in place, and dynamic `class`, `style` and attributes write only what
/// changed (`style={…}` owns just its own declarations; an attribute's
/// `None` removes it). Bind a longhand directly with `style:width={width}`
/// (numbers are pixels for lengths) or a variable with `style:--gap={gap}`.
/// Both accept `Option`: `None` clears just that declaration. Use
/// [`css::Length::Percent`] for percentages and [`css::Transform`] for
/// transforms.
///
/// An `{expr}` child is text, a number, an existing
/// [`NodeId`] placed but not owned, `None`, or a `{|doc, parent| …}` closure
/// returning a retained subview the slot owns ([`PatchChild`]).
/// `for row in rows, key = row.id { … }` moves retained rows. A row root with
/// `key-scope=cards` shares its keys across all destinations declaring
/// `cards` in this view. A move between parents keeps the same node.
/// `memo={revision}` skips the entire subtree while its key is unchanged, and
/// nothing else: paint retention is `retain="fragment"` or
/// `retain="windowed"` on the element that records it (or
/// `retain={Retention}`, set again only when it changes), on any element in
/// any `ui!` form, never implied by `memo`. `ref={&mut slot}` writes the
/// element's ID into a `NodeId` or `Option<NodeId>` on each patch that
/// visits it. `on:click={action}` bubbles a typed action
/// ([`Document::emit`]): the first patch installs one listener, later
/// patches replace only the payload it emits next. On component tags,
/// `on:action={|doc, root, action| …}` receives `&Component::Action` just like
/// [`Document::receive_action`]. Return `true` to consume it or `false` to
/// let it bubble. `<i:{icon}/>` updates a dynamic glyph on the same node.
/// `bind:text`, `bind:value`, `bind:class:NAME`,
/// `bind:style:PROPERTY` and `bind:attr:NAME={signal}` patch just the bound
/// leaf. Component tags take `props={inputs}` or named props (`<Card
/// title={t}/>`: the props type's `Default` with `#[derive(Props)]` setters)
/// and can select a child slot. `<VirtualList>` takes `rows={(key,stamp)
/// iterator}`, `estimate={fn}`, `selection={policy}` and one row template,
/// `|index, key| <li>…</li>` or `|index, key| match kind { A => <li>…</li>,
/// B => <div>…</div> }` (each kind of row its own root and handlers; a key
/// stays one kind), which the engine pulls for the rows it shows; it reads
/// owned data. `<VirtualGrid>` also takes `columns={count}` and its
/// template `|index, key, column|`. `<layer tier={tier} trap={trap}
/// anchor={placement}>` promotes an ordinary retained subtree; `keys` and
/// `dismiss` configure its key scope and light-dismiss invoker. An
/// `exit={transition}` keeps a leaving element inert until its animation
/// finishes.
#[macro_export]
macro_rules! ui {
	($($markup:tt)*) => {
		$crate::__private::ui_impl!($crate; $($markup)*)
	};
}
