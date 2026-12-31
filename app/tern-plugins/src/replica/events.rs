//! Native event bindings, scoped shortcuts, focus and layout motion of one
//! instance's keyed nodes. Every event leaves as a [`UiEvent`]; nothing here
//! reaches past the instance root, steals an IME composition or claims a
//! chord outside the focused subtree.
use std::{
	cell::{Cell, RefCell},
	rc::Rc,
};

use serde::{Deserialize, Serialize};
use stencil_ui::{
	Document, Event, EventKind, ExitTransition, Flip, Key, NodeId, Shortcut, SiteKey, Tag,
};

use super::{
	Bound, Debouncer, Events, Listener, Tree, UiOp, draw, emit,
	input::{NAME_LIMIT, UiEvent, key_name},
};

/// Longest shortcut category.
const CATEGORY_LIMIT: usize = 64;
/// Distinct `(node, event, pointer)` moves one instance holds between
/// deliveries.
const MOVE_PENDING: usize = 16;

/// One chord a node claims: what its press sends and how the command palette
/// and the keyboard settings name it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
	/// Keymap spelling (`"escape"`, `"cmd+shift+k"`).
	pub chord:    String,
	/// The `shortcut` event's value; empty releases the chord.
	pub action:   String,
	/// What the palette and keyboard settings call it; empty keeps the claim
	/// off both (navigation keys a list handles itself).
	pub label:    String,
	/// The group it lists under (the plugin's own name when empty).
	pub category: String,
}

/// A node's claimed chords and the way back to its instance (document state,
/// so the claims go with the node and never outlive their owner).
struct Claims {
	chords:   Chords,
	key:      Rc<str>,
	events:   Events,
	listener: Option<Listener>,
}

/// A labelled action a replica instance claims for focus inside one of its
/// nodes, as the command palette and keyboard settings list it. It exists
/// only while that node is in the document and in the focus scope it was
/// found from; nothing registers its chord in the window's keymap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopedAction {
	/// The chord that runs it while focus is in scope.
	pub chord:    Shortcut,
	/// Its `shortcut` event value.
	pub action:   String,
	/// Its label.
	pub label:    String,
	/// Its group; empty for the owner's default.
	pub category: String,
	node:         NodeId,
}
impl ScopedAction {
	/// The labelled actions a key press at `focus` could run, innermost claim
	/// first: a chord an inner node claims (labelled or not) shadows the same
	/// chord further out, as it does for the key itself.
	pub fn in_scope(doc: &Document, focus: NodeId) -> Vec<Self> {
		let mut out = Vec::new();
		if !doc.contains(focus) {
			return out;
		}
		let mut seen: Vec<Shortcut> = Vec::new();
		for n in doc.inclusive_ancestors(focus) {
			let Some(claims) = doc.state::<Claims>(n) else {
				continue;
			};
			for (chord, claim) in claims.chords.borrow().iter() {
				if seen.contains(chord) {
					continue;
				}
				seen.push(chord.clone());
				if !claim.label.is_empty() {
					out.push(Self {
						chord:    chord.clone(),
						action:   claim.action.clone(),
						label:    claim.label.clone(),
						category: claim.category.clone(),
						node:     n,
					});
				}
			}
		}
		out
	}

	/// Run it as its chord would at `focus`: only while its owner still claims
	/// it there unshadowed. Returns whether it ran.
	pub fn run(&self, doc: &mut Document, focus: NodeId) -> bool {
		if !Self::in_scope(doc, focus).contains(self) {
			return false;
		}
		let Some(claims) = doc.state::<Claims>(self.node) else {
			return false;
		};
		let (key, events, listener) =
			(claims.key.clone(), claims.events.clone(), claims.listener.clone());
		let mut out = UiEvent::named(&key, "shortcut", &self.action);
		out.target = keyed_target(doc, focus, self.node).to_string();
		emit(doc, &events, &listener, &out);
		true
	}
}

/// A move (or canvas hover) waiting for delivery, folded with later ones of
/// the same node, event and pointer.
pub(super) struct Pending {
	pub(super) node:     NodeId,
	pub(super) out:      UiEvent,
	pub(super) active:   Rc<Cell<bool>>,
	pub(super) events:   Events,
	pub(super) listener: Option<Listener>,
	/// For a state stream (a canvas's hover): the value the script last
	/// heard. Delivery skips the value it already has and records the one it
	/// delivers, so what was dropped (hidden, superseded) never counts as
	/// heard.
	pub(super) heard:    Option<Rc<RefCell<String>>>,
}

/// An instance's pending pointer moves. Moves coalesce per frame instead of
/// running the script per device report; whatever else the instance hears
/// (a release above all) delivers them first, a cancel drops its pointer's,
/// and nodes no longer rendered (a hidden pane) hear none.
pub(super) struct Moves {
	root:    NodeId,
	pending: RefCell<Vec<Pending>>,
	armed:   Cell<bool>,
}
impl Moves {
	pub(super) fn new(root: NodeId) -> Self {
		Self { root, pending: RefCell::default(), armed: Cell::new(false) }
	}

	/// Hold `p` for the next delivery, folding it into a pending one of the
	/// same node, event and pointer.
	pub(super) fn push(self: &Rc<Self>, doc: &mut Document, p: Pending) {
		{
			let id = p.out.pointer.map(|i| i.id);
			let mut list = self.pending.borrow_mut();
			if let Some(old) = list.iter_mut().find(|o| {
				o.node == p.node && o.out.name == p.out.name && o.out.pointer.map(|i| i.id) == id
			}) {
				let folded = old.out.pointer.map_or(1, |i| i.coalesced);
				let (dx, dy) = (old.out.dx, old.out.dy);
				old.out = p.out;
				old.out.dx = old.out.dx.saturating_add(dx);
				old.out.dy = old.out.dy.saturating_add(dy);
				if let Some(info) = &mut old.out.pointer {
					info.coalesced = folded.saturating_add(1);
				}
				old.active = p.active;
				old.heard = p.heard;
			} else if list.len() < MOVE_PENDING {
				list.push(p);
			} else {
				return;
			}
		}
		if doc.contains(self.root) && !self.armed.replace(true) {
			let me = self.clone();
			// Once a frame, after its layout: however fast the display or the
			// device reports, and judged hidden or shown by the layout the
			// frame paints, never by the last one.
			doc.after_layout(self.root, move |doc| {
				me.armed.set(false);
				me.flush(doc);
			});
		}
	}

	/// Deliver every pending move now, in arrival order.
	pub(super) fn flush(&self, doc: &mut Document) {
		if self.pending.borrow().is_empty() {
			return;
		}
		let due = std::mem::take(&mut *self.pending.borrow_mut());
		for p in due {
			if !p.active.get() || !doc.contains(p.node) || !doc.rendered(p.node) {
				continue;
			}
			if let Some(heard) = &p.heard {
				if *heard.borrow() == p.out.value {
					continue;
				}
				heard.borrow_mut().clone_from(&p.out.value);
			}
			emit(doc, &p.events, &p.listener, &p.out);
		}
	}

	/// Drop the cancelled pointer's moves: what it did never completes.
	/// State streams (hover) stay: they report where the pointer is, not
	/// what it did.
	pub(super) fn cancel(&self, pointer: u32) {
		self
			.pending
			.borrow_mut()
			.retain(|p| p.heard.is_some() || p.out.pointer.is_none_or(|i| i.id != pointer));
	}
}

/// The canvas hit region under a pointer or wheel event as its value. A
/// cancel names none: the gesture ended nowhere.
fn route_hit(doc: &Document, n: NodeId, ev: &Event, out: &mut UiEvent) {
	if out.value.is_empty()
		&& ev.kind != EventKind::PointerCancel
		&& (out.pointer.is_some() || ev.kind == EventKind::Wheel)
		&& let Some(hits) = doc.state::<draw::Hits>(n)
		&& let Some(at) = doc.to_local(n, ev.x, ev.y)
		&& let Some(id) = hits.0.borrow().hit(at)
	{
		out.value = id.to_owned();
	}
}

/// The authored key a node carries inside its instance (document state, so it
/// dies with the node).
pub(super) struct KeyOf(pub(super) Rc<str>);

/// Bound names and the engine event each listens to.
fn kind(name: &str) -> Option<EventKind> {
	Some(match name {
		"click" => EventKind::Click,
		"dblclick" => EventKind::DblClick,
		"contextmenu" | "pointerdown" => EventKind::PointerDown,
		"pointerup" => EventKind::PointerUp,
		"pointermove" => EventKind::PointerMove,
		"pointercancel" => EventKind::PointerCancel,
		"pointerenter" => EventKind::PointerEnter,
		"pointerleave" => EventKind::PointerLeave,
		"wheel" => EventKind::Wheel,
		"scroll" => EventKind::Scroll,
		"focus" => EventKind::Focus,
		"blur" => EventKind::Blur,
		"focusin" => EventKind::FocusIn,
		"focusout" => EventKind::FocusOut,
		"keydown" | "submit" => EventKind::KeyDown,
		"keyup" => EventKind::KeyUp,
		"input" => EventKind::Input,
		"dismiss" => EventKind::Dismiss,
		_ => return None,
	})
}

/// Longest exit or layout transition a script may request.
const MOTION_LIMIT_MS: u16 = 2000;
/// Quiet time that ends a wheel or scroll burst.
const BURST_MS: f64 = 80.0;

/// Shortcuts bound on one node: the parsed chord and its claim.
pub(super) type Chords = Rc<RefCell<Vec<(Shortcut, Claim)>>>;

fn is_field(doc: &Document, n: NodeId) -> bool {
	matches!(doc.node(n).tag(), Some(Tag::Input | Tag::Textarea))
}

/// Whether the focused field is composing: keys belong to the IME then.
fn composing(doc: &Document, target: NodeId) -> bool {
	doc.inclusive_ancestors(target)
		.any(|n| is_field(doc, n) && doc.node(n).input().preedit().is_some())
}

/// A chord a text field keeps for editing, which no shortcut may take there.
fn edits_field(doc: &Document, field: NodeId, chord: &Shortcut) -> bool {
	if chord.mods.primary || chord.mods.secondary {
		return false;
	}
	!matches!(chord.key, Key::Escape | Key::Up | Key::Down | Key::PageUp | Key::PageDown | Key::F(_))
		&& !(chord.key == Key::Enter && doc.node(field).tag() == Some(Tag::Input))
}

/// The innermost keyed node from `target` up to the bound `node`.
fn keyed_target(doc: &Document, target: NodeId, node: NodeId) -> Rc<str> {
	for n in doc.inclusive_ancestors(target) {
		if let Some(KeyOf(k)) = doc.state::<KeyOf>(n) {
			return k.clone();
		}
		if n == node {
			break;
		}
	}
	Rc::from("")
}

fn describe(doc: &Document, node: NodeId, key: &str, name: &str, ev: &Event) -> UiEvent {
	let target = keyed_target(doc, ev.target, node);
	UiEvent::capture(doc, node, key, name, &target, ev)
}

// Keep the existing scroll binding on the wire. An older renderer ignores
// this attribute and still delivers the first and last offsets.
pub(super) const FRAME_SCROLL: &str = "data-tern-scroll-frame";

#[derive(Default)]
struct Burst {
	open:    bool,
	pending: Option<UiEvent>,
	armed:   bool,
}
impl Tree {
	/// Bindings, shortcuts, focus and motion; `false` for every other op.
	pub(super) fn interaction(&mut self, doc: &mut Document, op: &UiOp) -> Result<bool, String> {
		if let UiOp::Popup(k, popup) = op {
			self.popup(doc, k, popup)?;
			return Ok(true);
		}
		let (k, b) = match op {
			UiOp::Bind(k, _) | UiOp::Shortcut(k, ..) | UiOp::Focus(k) | UiOp::Motion(k, ..) => {
				let b = self
					.nodes
					.get_mut(k.as_str())
					.ok_or_else(|| format!("unknown UI key: {k}"))?;
				(k.as_str(), b)
			},
			_ => return Ok(false),
		};
		let n = b.node;
		match op {
			UiOp::Bind(_, name) => {
				let kind = kind(name).ok_or_else(|| format!("unsupported event: {name}"))?;
				if let Some(active) = b.events.get(name) {
					active.set(true);
					return Ok(true);
				}
				let active = Rc::new(std::cell::Cell::new(true));
				b.events.insert(name.clone(), active.clone());
				let debounce = (name == "input").then(|| b.debounce.get_or_insert_default().clone());
				let sinks = (&self.events, &self.listener, &self.moves);
				bind(doc, n, k, name, kind, active, debounce, sinks);
			},
			UiOp::Shortcut(_, claim) => {
				let chord = &claim.chord;
				if chord.len() > NAME_LIMIT
					|| claim.action.len() > NAME_LIMIT
					|| claim.label.len() > NAME_LIMIT
					|| claim.category.len() > CATEGORY_LIMIT
				{
					return Err("invalid UI shortcut".into());
				}
				let parsed: Shortcut = chord.parse().map_err(|e| format!("{chord}: {e}"))?;
				if parsed.key == Key::Tab {
					return Err("Tab keeps focus traversal".into());
				}
				let chords = match &b.chords {
					Some(chords) => chords.clone(),
					None => {
						let chords = Chords::default();
						b.chords = Some(chords.clone());
						shortcuts(doc, n, k, chords.clone(), &self.events, &self.listener);
						doc.set_state(n, Claims {
							chords:   chords.clone(),
							key:      Rc::from(k),
							events:   self.events.clone(),
							listener: self.listener.clone(),
						});
						chords
					},
				};
				let mut list = chords.borrow_mut();
				list.retain(|(c, _)| *c != parsed);
				if !claim.action.is_empty() {
					if list.len() >= 64 {
						return Err("UI shortcut budget exceeded".into());
					}
					list.push((parsed, claim.clone()));
				}
			},
			UiOp::Focus(_) => {
				// Only move focus within this instance, or claim it when the
				// window has none: never take it from another surface.
				let here = doc
					.focused()
					.is_none_or(|f| doc.inclusive_ancestors(f).any(|a| a == self.root));
				if here {
					doc.focus(n);
				}
			},
			UiOp::Motion(_, flip, bounce, exit) => {
				if *flip > MOTION_LIMIT_MS || *exit > MOTION_LIMIT_MS || bounce.unsigned_abs() >= 100 {
					return Err("invalid UI motion".into());
				}
				doc.set_flip(
					n,
					(*flip != 0).then(|| Flip::spring(f64::from(*flip), f32::from(*bounce) / 100.0)),
				);
				b.exit = *exit;
			},
			_ => unreachable!(),
		}
		Ok(true)
	}

	/// Retire a removed node, through its exit when it declared one.
	pub(super) fn retire(&mut self, doc: &mut Document, gone: Bound) {
		self.cancel_popup(doc, Some(gone.node));
		if gone.exit == 0 || !doc.contains(gone.node) {
			self.remove_authored(doc, gone.node);
			self.nodes.retain(|_, b| doc.contains(b.node));
			return;
		}
		// Granted leaves go home now; the authored subtree stays drawn,
		// inert and unkeyed, until its exit ends.
		self.rehome_leases(doc, gone.node);
		self.nodes.retain(|_, b| {
			doc.contains(b.node) && !doc.inclusive_ancestors(b.node).any(|a| a == gone.node)
		});
		doc.exit_node(gone.node, ExitTransition::fade(f64::from(gone.exit)));
	}

	/// Forget every shortcut before a complete image restates them.
	pub(super) fn clear_shortcuts(&self) {
		for b in self.nodes.values() {
			if let Some(chords) = &b.chords {
				chords.borrow_mut().clear();
			}
		}
	}
}

fn scroll_metrics(doc: &Document, n: NodeId, out: &mut UiEvent) {
	let at = doc.node(n).scroll;
	(out.dx, out.dy) = (at.x.round() as i32, at.y.round() as i32);
	// The viewport rides in x/y and the content in client_x/client_y.
	let (view, content) = (doc.client_size(n), doc.scroll_size(n));
	(out.x, out.y) = (view.w.round() as i32, view.h.round() as i32);
	(out.client_x, out.client_y) = (content.w.round() as i32, content.h.round() as i32);
}

#[allow(clippy::too_many_arguments)]
fn bind(
	doc: &mut Document,
	n: NodeId,
	key: &str,
	name: &str,
	kind: EventKind,
	active: Rc<std::cell::Cell<bool>>,
	debounce: Option<Rc<RefCell<Debouncer>>>,
	(events, listener, moves): (&Events, &Option<Listener>, &Rc<Moves>),
) {
	let (events, listener, moves, key, name) = (
		events.clone(),
		listener.clone(),
		moves.clone(),
		Rc::<str>::from(key),
		Rc::<str>::from(name),
	);
	if kind == EventKind::PointerMove {
		// A release delivers the moves before it, wherever it is bound (or
		// not at all); a cancel takes its pointer's back.
		let m = moves.clone();
		doc.on_event(n, EventKind::PointerUp, move |doc, _| m.flush(doc));
		let m = moves.clone();
		doc.on_event(n, EventKind::PointerCancel, move |_, ev| m.cancel(ev.pointer.id));
	}
	let burst = matches!(kind, EventKind::Wheel | EventKind::Scroll)
		.then(|| Rc::new(RefCell::new(Burst::default())));
	doc.on_event(n, kind, move |doc, ev| {
		if !active.get() {
			return;
		}
		if kind == EventKind::PointerMove {
			if doc.rendered(n) {
				let mut out = describe(doc, n, &key, &name, ev);
				route_hit(doc, n, ev, &mut out);
				moves.push(doc, Pending {
					node: n,
					out,
					active: active.clone(),
					events: events.clone(),
					listener: listener.clone(),
					heard: None,
				});
			}
			return;
		}
		if kind == EventKind::PointerCancel {
			moves.cancel(ev.pointer.id);
		}
		moves.flush(doc);
		if kind == EventKind::Scroll && doc.attr(n, FRAME_SCROLL).is_some() {
			let burst = burst.as_ref().unwrap();
			let mut b = burst.borrow_mut();
			if b.armed {
				return;
			}
			b.armed = true;
			b.pending = None;
			b.open = false;
			let mut out = describe(doc, n, &key, &name, ev);
			if out.value.is_empty() && is_field(doc, n) {
				out.value = doc.input_value(n).to_owned();
			}
			let (burst, active) = (burst.clone(), active.clone());
			let (events, listener) = (events.clone(), listener.clone());
			doc.after_layout(n, move |doc| {
				burst.borrow_mut().armed = false;
				// Rebinding changes the next scroll, not the report already queued.
				if active.get() {
					scroll_metrics(doc, n, &mut out);
					emit(doc, &events, &listener, &out);
				}
			});
			return;
		}
		let mut out = describe(doc, n, &key, &name, ev);
		route_hit(doc, n, ev, &mut out);
		match &*name {
			"contextmenu" => {
				if ev.button != stencil_ui::PointerButton::Secondary {
					return;
				}
				// Claimed: no system edit menu, and a held press pops.
				ev.prevent();
				ev.stop();
			},
			"submit" => {
				if ev.key != Some(Key::Enter)
					|| composing(doc, n)
					|| doc.node(n).tag() == Some(Tag::Textarea) && !ev.mods.primary && !ev.mods.secondary
				{
					return;
				}
				ev.prevent();
			},
			"keydown" | "keyup" => {
				if composing(doc, ev.target) {
					return;
				}
				let Some(k) = ev.key.and_then(key_name) else {
					return;
				};
				out.value = k;
			},
			"scroll" => scroll_metrics(doc, n, &mut out),
			_ => {},
		}
		if out.value.is_empty() && is_field(doc, n) && !matches!(&*name, "keydown" | "keyup") {
			out.value = doc.input_value(n).to_owned();
		}
		if let Some(burst) = &burst {
			// One event as a burst starts, the coalesced rest once it rests:
			// pane callbacks stay discrete.
			let mut b = burst.borrow_mut();
			if b.open {
				if let Some(p) = &mut b.pending
					&& name.as_ref() == "wheel"
				{
					out.dx += p.dx;
					out.dy += p.dy;
				}
				b.pending = Some(out);
			} else {
				b.open = true;
				drop(b);
				emit(doc, &events, &listener, &out);
			}
			let (burst, events, listener) = (burst.clone(), events.clone(), listener.clone());
			let rest = move |doc: &mut Document| {
				let pending = {
					let mut b = burst.borrow_mut();
					b.open = false;
					b.pending.take()
				};
				if let Some(out) = pending {
					emit(doc, &events, &listener, &out);
				}
			};
			// Separate sites, so a node may bind both.
			struct WheelRest;
			struct ScrollRest;
			let site = if kind == EventKind::Wheel {
				SiteKey::of::<WheelRest>()
			} else {
				SiteKey::of::<ScrollRest>()
			};
			doc.debounce_at(n, site, BURST_MS, rest);
			return;
		}
		if let Some(debounce) = &debounce {
			let mut d = debounce.borrow_mut();
			d.generation += 1;
			if d.delay != 0 {
				let (listener, events, gate, stamp, enabled) =
					(listener.clone(), events.clone(), debounce.clone(), d.generation, active.clone());
				doc.debounce(n, f64::from(d.delay), move |doc| {
					if !enabled.get() || gate.borrow().generation != stamp {
						return;
					}
					let mut out = out;
					out.value = doc.input_value(n).to_owned();
					let node = doc.node(n).input();
					out.selection = Some((node.anchor() as u32, node.caret() as u32));
					emit(doc, &events, &listener, &out);
				});
				return;
			}
		}
		emit(doc, &events, &listener, &out);
	});
}

fn shortcuts(
	doc: &mut Document,
	n: NodeId,
	key: &str,
	chords: Chords,
	events: &Events,
	listener: &Option<Listener>,
) {
	let (events, listener, key) = (events.clone(), listener.clone(), Rc::<str>::from(key));
	doc.on_event(n, EventKind::KeyDown, move |doc, ev| {
		if ev.is_prevented() || composing(doc, ev.target) {
			return;
		}
		let Some(press) = ev.key_press() else {
			return;
		};
		let field = doc
			.inclusive_ancestors(ev.target)
			.find(|&a| is_field(doc, a));
		let action = {
			let list = chords.borrow();
			Shortcut::pressed(&press).find_map(|chord| {
				list
					.iter()
					.find(|(c, _)| *c == chord && field.is_none_or(|f| !edits_field(doc, f, c)))
					.map(|(_, claim)| claim.action.clone())
			})
		};
		let Some(action) = action else {
			return;
		};
		ev.prevent();
		ev.stop();
		let mut out = describe(doc, n, &key, "shortcut", ev);
		out.value = action;
		emit(doc, &events, &listener, &out);
	});
}
