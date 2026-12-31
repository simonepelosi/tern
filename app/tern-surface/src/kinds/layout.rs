//! Layout kinds (`docs/src/elements/layout.md`): `col`, `row`, `card`,
//! `section`, `rule`, `spacer`.
//!
//! DOM:
//! - `col`/`row`: the element is the slot, with `gap-*`, `al-*`, `js-*` and
//!   `wrap` classes.
//! - `card`: `div.sf-card[data-tone][.noic] > div.sf-card-head(role=button when
//!   collapsible)[.meta] > [span.sf-card-ic (the `icon` prop, else the role's),
//!   div.sf-head (head spans or the `head` child), span.sf-card-meta (`meta`
//!   spans, dim), div.sf-card-end (the `end` child: controls whose clicks never
//!   fold the card), span.sf-chip.st-<status>, span.sf-chev] + div.sf-card-body
//!   (the other children) + button.sf-more ("N more lines")`. Without an icon
//!   (`.noic`) the body lines up with the head text. Collapsed with a `preview`
//!   the body is clamped to that many lines under a fade (`.clamped`, guessed
//!   from the content's estimated height as the card is first drawn and decided
//!   in [`fit`]); collapsed without one it is hidden (`.nopreview`).
//!   `variant:"bare"` (`.bare`) drops the ring, fill and insets: a plain head
//!   row over its body, for grouped and compact presentations (a read group, a
//!   file inside a multi-file edit) that keep a card's status, collapse and
//!   preview. An IRC card ([`irc`]) is also `.sf-irc[data-irc=in|out]` with
//!   `span.sf-irc-preview` (its first line) and `span.sf-irc-age` (its age row)
//!   before the chevron; it never clamps, and folds by itself.
//! - `section`: `div.sf-section > div.sf-section-head(chevron, head) +
//!   div.sf-section-body`, and a thought's `button.sf-thought-copy` off the
//!   phone ([`crate::thoughts::copy_button`]).
//! - `rule`: `div.sf-rule[.bare][.v-note[.framed]|.v-pin]` (`role=separator`,
//!   `group` with an `end` child): `line` puts `span.sf-rule-label >
//!   [svg.sf-rule-ic, label, span.sf-rule-time]` between two hairlines; `note`
//!   lays out `svg.sf-rule-ic, span.sf-rule-label, span.sf-rule-time` in a row;
//!   `pin` puts them in `span.sf-rule-pill` on a rail (`::before`); all end
//!   with `span.sf-rule-end` (the `end` child) when it has one. `spacer`:
//!   vertical space.
//!
//! Collapse is view state the user owns locally (the `toggle` action): a click
//! on the head (or "N more lines") flips it at once, remembered by the node's
//! sibling-scoped `key` so it survives rebuilds under the same parent with
//! new ids, and the program hears a
//! `toggle` event. A later `collapsed` prop from the program wins again.
//! omp's thoughts under Tern's "Expand thoughts" never collapse
//! ([`Cx::held_open`]).

use stencil_i18n::tr;
use stencil_term::{Kind, Node, surface::Derived};
use stencil_ui::{Document, EventKind, Key, NodeId, PointerButton, Tag, css::Length};
use tern_icons::Icon;

use crate::{
	icons, irc,
	kinds::chips,
	props::Props,
	text::{self, Span},
	view::{self, Cx, FitWhen, LocalKey, Mounted, Pass, State, local_key},
};

/// Lines a collapsed card shows for `preview:"auto"`.
const AUTO_PREVIEW: usize = 10;

/// A drawn card or section.
#[derive(Default)]
struct Fold {
	/// The header row.
	head:        Option<NodeId>,
	/// Where the head spans or head child go.
	title:       Option<NodeId>,
	/// The role icon holder (cards).
	icon:        Option<NodeId>,
	/// The icon shown.
	shown_icon:  Option<Icon>,
	/// The status chip (cards).
	chip:        Option<NodeId>,
	/// The status shown.
	shown_chip:  Option<String>,
	/// The body (children slot).
	body:        Option<NodeId>,
	/// "N more lines" (cards).
	more:        Option<NodeId>,
	/// Hidden line count last drawn in the affordance.
	more_at:     Option<usize>,
	/// `--sf-clamp` CSS px currently set on `body`.
	clamp_px:    Option<f32>,
	/// The node's sibling-scoped local-state identity.
	key:         LocalKey<'static>,
	/// Whether the head toggles.
	collapsible: bool,
	/// Whether it is collapsed now.
	collapsed:   bool,
	/// Preview lines while collapsed (`None`: the body hides).
	preview:     Option<usize>,
	/// The `collapsed` prop last seen (a change from the program resets the
	/// local state).
	prop:        Option<bool>,
	/// Head spans drawn (inline heads).
	spans:       Vec<Span>,
	/// The head child drawn.
	head_child:  Option<String>,
	/// The `meta` holder (cards).
	meta:        Option<NodeId>,
	/// Meta spans drawn.
	meta_spans:  Vec<Span>,
	/// The `end` child's holder (cards).
	end:         Option<NodeId>,
	/// The head has its toggle handlers ([`listen`]).
	listening:   bool,
	/// The message's first line on the head (IRC cards, [`irc`]).
	irc_preview: Option<NodeId>,
	/// Where the age row goes on the head (IRC cards).
	irc_age:     Option<NodeId>,
	/// The auto-fold is armed ([`irc::schedule_fold`]).
	irc_armed:   bool,
	/// Body children were intentionally skipped while collapsed without a
	/// preview so expanding must re-render to hydrate them.
	body_hidden: bool,
	/// Props epoch last drawn.
	props:       Derived<()>,
}

/// A local collapse flip ([`toggle`]).
pub struct Toggle {
	/// The node's sibling-scoped local-state identity.
	pub key:       LocalKey<'static>,
	/// The new state.
	pub collapsed: bool,
}

/// Builds or patches a layout node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let p = Props(node.props());
	match node.kind() {
		Kind::Col | Kind::Row => {
			flex(cx.ui, m.el, p);
			if p.str("role") == Some("omp.btn") {
				btn_glyph(cx.ui, m, p);
			}
			// The composer bar's chips (model, effort…) act on a press without
			// taking the prompt's focus: its caret stays, as on a toolbar.
			if pass.first
				&& p
					.str("role")
					.is_some_and(|r| r.starts_with("omp.composer."))
			{
				cx.on(m.el, EventKind::PointerDown, |_: &mut State, _ui, ev| {
					if ev.button == PointerButton::Primary {
						ev.keep_focus();
					}
				});
			}
		},
		Kind::Card | Kind::Section => fold(cx, node, m, pass),
		Kind::Rule => rule(cx, node, m, pass),
		Kind::Spacer => {
			swap_class(cx.ui, m.el, "sz-", p.str("size").unwrap_or("md"));
			cx.ui.set_attr(m.el, "aria-hidden", "true");
		},
		_ => {},
	}
}

/// An `omp.btn` row's drawn glyph ([`btn_glyph`]).
#[derive(Default)]
struct BtnGlyph {
	/// Its holder.
	el:    Option<NodeId>,
	/// The glyph drawn.
	shown: Option<Icon>,
}

/// Draws an `omp.btn` row's glyph: its `icon`, else the one its click action
/// names (omp's `copyPlan` → copy), leading the row ([`Mounted::lead`]: the
/// walk projects it onto whichever child comes first). Sheets show it where
/// a button reads as its glyph (`span.sf-btn-ic`, hidden otherwise).
fn btn_glyph(ui: &mut Document, m: &mut Mounted, p: Props<'_>) {
	let icon = p
		.str("icon")
		.or_else(|| p.obj("actions").and_then(|a| a.str("click")))
		.and_then(icons::named);
	let el = m.el;
	let held = m.state::<BtnGlyph>();
	if held.shown == icon && held.el.is_some_and(|h| ui.contains(h)) == icon.is_some() {
		return;
	}
	if let Some(old) = held.el.take() {
		ui.remove(old);
	}
	held.shown = icon;
	let holder = icon.map(|icon| {
		let holder = ui.create(Tag::Span);
		ui.add_class(holder, "sf-deco");
		ui.add_class(holder, "sf-btn-ic");
		ui.set_attr(holder, "aria-hidden", "true");
		chips::append_icon(ui, holder, icon);
		crate::view::lead(ui, el, &[holder]);
		holder
	});
	held.el = holder;
	m.lead = holder.into_iter().collect();
}

/// A drawn rule: where its `end` child goes.
#[derive(Default)]
struct RuleEnd {
	/// The `end` child's holder, when the rule has one.
	holder:    Option<NodeId>,
	/// Props epoch last drawn.
	props:     Derived<()>,
	/// Monotonic generation for reconciling rule content without disturbing
	/// `holder`.
	build_seq: u64,
}

/// Builds or patches a `rule`: `line` (a hairline with an optional centered
/// icon, label and time), `note` (a left-aligned note row, framed as a
/// checkpoint when it has an `end` child) or `pin` (a pill on a transcript
/// rail with the `end` child beside it).
fn rule(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, _pass: Pass) {
	let p = Props(node.props());
	let end_child = match p.get("end") {
		Some(serde_json::Value::String(id)) if node.children().iter().any(|c| **c == **id) => {
			Some(id.clone())
		},
		_ => None,
	};
	let epoch = cx.doc().node_epoch(node);
	let force = cx.st.look.force;
	let props_due = {
		let r = m.state::<RuleEnd>();
		if force {
			r.props.clear();
		}
		if r.props.get(epoch).is_none() {
			r.props.set(epoch, ());
			r.build_seq = r.build_seq.wrapping_add(1);
			true
		} else {
			false
		}
	};
	if props_due {
		let seq = m.state::<RuleEnd>().build_seq;
		let ui = &mut *cx.ui;
		// A separator's content is presentational: with a control in it, a group.
		ui.set_attr(
			m.el,
			"role",
			if end_child.is_some() {
				"group"
			} else {
				"separator"
			},
		);
		let variant = p
			.str("variant")
			.filter(|v| matches!(*v, "note" | "pin"))
			.unwrap_or("line");
		ui.toggle_class(m.el, "v-note", variant == "note");
		ui.toggle_class(m.el, "v-pin", variant == "pin");
		ui.toggle_class(m.el, "framed", variant == "note" && end_child.is_some());
		let label = p.text("label");
		let icon = p.str("icon").and_then(icons::named);
		let time = p.str("time").filter(|t| !t.is_empty());
		let bare = label.is_empty() && icon.is_none() && time.is_none() && end_child.is_none();
		ui.toggle_class(m.el, "bare", bare);
		#[derive(Clone, Copy, PartialEq, Eq, Hash)]
		enum RulePart {
			Pin(u64),
			LineLabel(u64),
			NoteIcon(u64),
			NoteLabel(u64),
			NoteTime(u64),
			End,
		}
		let fill_note = |ui: &mut Document, host: NodeId| {
			if let Some(icon) = icon {
				let ic = chips::append_icon(ui, host, icon);
				ui.add_class(ic, "sf-rule-ic");
			}
			let el = ui.create(Tag::Span);
			ui.add_class(el, "sf-rule-label");
			text::append(ui, el, &label);
			ui.append(host, el);
			if let Some(time) = time {
				let t = ui.create(Tag::Span);
				ui.add_class(t, "sf-rule-time");
				ui.append_text(t, time);
				ui.append(host, t);
			}
		};
		let mut rows = Vec::new();
		if variant == "pin" {
			rows.push((m.el, RulePart::Pin(seq), ()));
		} else if variant == "line" {
			if !label.is_empty() || icon.is_some() || time.is_some() {
				rows.push((m.el, RulePart::LineLabel(seq), ()));
			}
		} else {
			if icon.is_some() {
				rows.push((m.el, RulePart::NoteIcon(seq), ()));
			}
			rows.push((m.el, RulePart::NoteLabel(seq), ()));
			if time.is_some() {
				rows.push((m.el, RulePart::NoteTime(seq), ()));
			}
		}
		rows.push((m.el, RulePart::End, ()));
		let mut end_holder = m.state::<RuleEnd>().holder;
		ui.reconcile_children(
			m.el,
			rows,
			|ui, parent, part, _| match part {
				RulePart::Pin(_) => {
					let pill = ui.create(Tag::Span);
					ui.add_class(pill, "sf-rule-pill");
					ui.append(parent, pill);
					fill_note(ui, pill);
					pill
				},
				RulePart::LineLabel(_) => {
					let el = ui.create(Tag::Span);
					ui.add_class(el, "sf-rule-label");
					if let Some(icon) = icon {
						let ic = chips::append_icon(ui, el, icon);
						ui.add_class(ic, "sf-rule-ic");
					}
					text::append(ui, el, &label);
					if let Some(time) = time {
						let t = ui.create(Tag::Span);
						ui.add_class(t, "sf-rule-time");
						let shown = if label.is_empty() {
							time.to_owned()
						} else {
							format!(" · {time}")
						};
						ui.append_text(t, &shown);
						ui.append(el, t);
					}
					ui.append(parent, el);
					el
				},
				RulePart::NoteIcon(_) => {
					let ic = chips::append_icon(ui, parent, icon.expect("checked icon"));
					ui.add_class(ic, "sf-rule-ic");
					ic
				},
				RulePart::NoteLabel(_) => {
					let el = ui.create(Tag::Span);
					ui.add_class(el, "sf-rule-label");
					text::append(ui, el, &label);
					ui.append(parent, el);
					el
				},
				RulePart::NoteTime(_) => {
					let t = ui.create(Tag::Span);
					ui.add_class(t, "sf-rule-time");
					ui.append_text(t, time.expect("checked time"));
					ui.append(parent, t);
					t
				},
				RulePart::End => {
					let h = ui.create(Tag::Span);
					ui.add_class(h, "sf-rule-end");
					ui.append(parent, h);
					end_holder = Some(h);
					h
				},
			},
			|_, _, _, _| {},
		);
		if let Some(h) = end_holder {
			ui.toggle_class(h, "sf-hidden", end_child.is_none());
			m.state::<RuleEnd>().holder = Some(h);
		}
	}
	let holder = m.state::<RuleEnd>().holder;
	m.kids = match (&end_child, holder) {
		(Some(id), Some(h)) => cx.place_children(h, std::slice::from_ref(id)),
		(None, Some(h)) => cx.place_children::<&str>(h, &[]),
		_ => Vec::new(),
	};
}

/// Applies `col`/`row` props.
fn flex(ui: &mut Document, el: NodeId, p: Props<'_>) {
	swap_class(ui, el, "gap-", p.str("gap").unwrap_or("none"));
	match p.str("align") {
		Some(a @ ("start" | "center" | "end" | "baseline" | "stretch")) => {
			swap_class(ui, el, "al-", a);
		},
		_ => swap_class(ui, el, "al-", ""),
	}
	match p.str("justify") {
		Some(j @ ("between" | "end")) => swap_class(ui, el, "js-", j),
		_ => swap_class(ui, el, "js-", ""),
	}
	ui.toggle_class(el, "wrap", p.flag("wrap"));
}

/// Replaces `el`'s class starting with `prefix` by `prefix + value` (none
/// when `value` is empty).
fn swap_class(ui: &mut Document, el: NodeId, prefix: &str, value: &str) {
	let old: Vec<String> = ui
		.node(el)
		.classes
		.iter()
		.map(|c| c.text().to_string())
		.filter(|c| c.starts_with(prefix))
		.collect();
	let new = format!("{prefix}{value}");
	for class in old {
		if class != new {
			ui.remove_class(el, &class);
		}
	}
	if !value.is_empty() {
		ui.add_class(el, &new);
	}
}

/// Builds or patches a card or section (see the module docs).
fn fold(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let card = node.kind() == Kind::Card;
	let irc_card = card && irc::is_card(node);
	if pass.first {
		build(cx, node.id(), m, card, irc_card);
		if !card && view::is_thought(node) && !cx.env.phone {
			crate::thoughts::copy_button(cx, node.id(), m.el);
		}
	}
	let p = Props(node.props());
	let child = |prop: &str| match p.get(prop) {
		Some(serde_json::Value::String(id)) if node.children().iter().any(|c| **c == **id) => {
			Some(id.clone())
		},
		_ => None,
	};
	let head_child = child("head");
	let end_child = child("end").filter(|id| card && head_child.as_ref() != Some(id));
	let epoch = cx.doc().node_epoch(node);
	let force = cx.st.look.force;
	let props_due = {
		let s = m.state::<Fold>();
		if force {
			s.props.clear();
		}
		if s.props.get(epoch).is_none() {
			s.props.set(epoch, ());
			true
		} else {
			false
		}
	};
	if props_due {
		let spans = if head_child.is_some() {
			Vec::new()
		} else {
			p.text("head")
		};
		let held_open = cx.held_open(node);
		let ui = &mut *cx.ui;
		let el = m.el;
		let s = m.state::<Fold>();
		s.key = local_key(node).into_owned();
		s.collapsible = p.flag("collapsible") && !held_open;
		let prop = p.bool("collapsed");
		if prop != s.prop {
			s.prop = prop;
			if !pass.first {
				// The program set it: its word wins over a local toggle.
				cx.st.local.collapsed.remove(&s.key);
			}
		}
		// Sections have no preview clamp: collapsed, their body always hides.
		// An IRC message folds to its head line, never to a clamped preview.
		s.preview = match p.get("preview").filter(|_| card && !irc_card) {
			Some(serde_json::Value::String(a)) if a == "auto" => Some(AUTO_PREVIEW),
			Some(serde_json::Value::Object(o)) => Props(o).count("lines").filter(|&n| n > 0),
			_ => None,
		};
		if s.spans != spans
			&& let Some(title) = s.title
		{
			if head_child.is_none() {
				text::render(ui, title, &spans);
			}
			s.spans = spans;
		}
		let mut has_head = head_child.is_some() || !s.spans.is_empty();
		if card {
			ui.toggle_class(el, "sf-irc", irc_card);
			if irc_card {
				ui.set_attr(el, "data-irc", irc::card_direction(node));
			} else {
				ui.remove_attr(el, "data-irc");
			}
			ui.toggle_class(el, "selected", p.flag("selected"));
			ui.toggle_class(el, "inset", p.flag("inset"));
			ui.toggle_class(el, "bare", p.str("variant") == Some("bare"));
			let icon = p
				.str("icon")
				.and_then(icons::named)
				.or_else(|| p.str("role").and_then(icons::for_role));
			if icon != s.shown_icon
				&& let Some(holder) = s.icon
			{
				chips::set_icon(ui, holder, icon);
				ui.toggle_class(holder, "sf-hidden", icon.is_none());
				s.shown_icon = icon;
			}
			ui.toggle_class(el, "noic", icon.is_none());
			let meta = p.text("meta");
			if meta != s.meta_spans
				&& let (Some(holder), Some(head)) = (s.meta, s.head)
			{
				text::render(ui, holder, &meta);
				ui.toggle_class(holder, "sf-hidden", meta.is_empty());
				ui.toggle_class(head, "meta", !meta.is_empty());
				s.meta_spans = meta;
			}
			if let Some(end) = s.end {
				ui.toggle_class(end, "sf-hidden", end_child.is_none());
			}
			has_head |= !s.meta_spans.is_empty() || end_child.is_some();
			let status = p
				.str("status")
				.filter(|st| STATUSES.contains(st))
				.map(str::to_owned);
			if status != s.shown_chip
				&& let Some(chip) = s.chip
			{
				status_chip(ui, chip, status.as_deref());
				s.shown_chip = status;
			}
			// The role icon alone makes no header.
			let bare = !has_head && s.shown_chip.is_none() && !s.collapsible;
			ui.toggle_class(el, "nohead", bare);
			if let Some(head) = s.head {
				ui.toggle_class(head, "sf-hidden", bare);
			}
		}
		ui.toggle_class(el, "collapsible", s.collapsible);
		if let Some(head) = s.head {
			if s.collapsible {
				ui.set_attr(head, "role", "button");
				ui.set_attr(head, "tabindex", "0");
			} else {
				ui.remove_attr(head, "role");
				ui.remove_attr(head, "tabindex");
				ui.remove_attr(head, "aria-expanded");
			}
		}
	}
	if pass.first && irc_card {
		// Live, it lands open and folds by itself; drawn already old (a
		// resumed session), it starts folded.
		let s = m.state::<Fold>();
		if s.collapsible && s.prop.is_none() && cx.st.local.collapsed.get(&s.key).is_none() {
			let key = s.key.clone();
			if irc::is_historical(cx.doc(), node) {
				cx.st.local.collapsed.insert(key, true);
			} else if !s.irc_armed {
				s.irc_armed = true;
				irc::schedule_fold(cx, node.id(), key, m.el);
			}
		}
	}
	if let Some(slot) = m.state::<Fold>().irc_preview {
		let line = irc::preview_line(cx.doc(), node);
		if cx.ui.text_content(slot) != line {
			cx.ui.set_text(slot, &line);
		}
		cx.ui.toggle_class(slot, "sf-hidden", line.is_empty());
	}
	listen(cx, node.id(), m);
	let collapsed = m.get::<Fold>().is_some_and(|s| s.collapsible) && cx.collapsed(node);
	let flipped = !pass.first && m.get::<Fold>().is_some_and(|s| s.collapsed != collapsed);
	apply_collapsed(cx.ui, m, collapsed);
	// Children: the head child into the head, the rest into the body.
	let (title, body, end, age) = {
		let s = m.state::<Fold>();
		(s.title, s.body, s.end, s.irc_age)
	};
	let mut kids = Vec::new();
	// An IRC card's age row reads on its head, beside the preview.
	let age_child = if irc_card {
		irc::age_row(cx.doc(), node)
	} else {
		None
	};
	if let Some(age) = age {
		kids.extend(cx.place_children(age, age_child.as_slice()));
		cx.ui.toggle_class(age, "sf-hidden", age_child.is_none());
	}
	if let (Some(id), Some(end)) = (&end_child, end) {
		kids.extend(cx.place_children(end, std::slice::from_ref(id)));
	}
	if let (Some(id), Some(title)) = (&head_child, title) {
		kids.extend(cx.place_children(title, std::slice::from_ref(id)));
	} else if let Some(old) = m.state::<Fold>().head_child.take()
		&& let Some(title) = title
	{
		// The head went back to spans: redraw them over the old child.
		cx.drop_node(&old);
		let spans = m.state::<Fold>().spans.clone();
		text::render(cx.ui, title, &spans);
	}
	m.state::<Fold>().head_child.clone_from(&head_child);
	let rest: Vec<&str> = node
		.children()
		.iter()
		.map(|id| &**id)
		.filter(|id| {
			head_child.as_deref() != Some(*id)
				&& end_child.as_deref() != Some(*id)
				&& age_child != Some(*id)
		})
		.collect();
	// Collapsed with no preview, the body is `display: none` (except Console's
	// thinking section, which transitions `grid-template-rows: 1fr -> 0fr`
	// while folding). Skip mounting hidden body children until expanded,
	// mirroring `kinds::tool`'s `hide_body`.
	let console_thought =
		!card && cx.st.look.skin == Some(crate::view::Chat::Console) && view::is_thought(node);
	let hide_body =
		collapsed && m.get::<Fold>().is_some_and(|s| s.preview.is_none()) && !console_thought;
	let had_body: Vec<String> = if hide_body {
		m.kids
			.iter()
			.filter(|k| !kids.iter().any(|kept| kept == *k))
			.cloned()
			.collect()
	} else {
		Vec::new()
	};
	if hide_body {
		for kid in had_body {
			view::release(cx.ui, cx.st, cx.surface.doc(), &kid, node.id());
		}
	} else if let Some(body) = body {
		kids.extend(cx.place_children(body, &rest));
	}
	m.state::<Fold>().body_hidden = hide_body && !rest.is_empty();
	m.kids = kids;
	if flipped {
		// Previews below follow the open state (the program set `collapsed`).
		cx.st.refit_below(&m.kids);
	}
	m.slot = body;
	m.fit = (card && !hide_body).then_some(FitWhen { resize: true, ..FitWhen::default() });
	let previews = m
		.get::<Fold>()
		.is_some_and(|s| s.collapsed && s.preview.is_some());
	if pass.first && previews {
		// Clamped by what its content is estimated to take, so its first
		// style pass already has what the first fit would add after it and
		// restyle the whole card for; that fit corrects a wrong guess.
		let estimate = estimated_height(cx, rest.iter().copied(), cx.st.text_line());
		clamp(cx, m, Some(estimate));
	}
}

/// Card statuses the chip knows.
const STATUSES: &[&str] = &["pending", "running", "done", "error", "cancelled"];

/// Mounts the card/section skeleton (its head's toggle handlers come with
/// [`listen`]).
fn build(cx: &mut Cx<'_>, id: &str, m: &mut Mounted, card: bool, irc: bool) {
	let prefix = if card { "sf-card" } else { "sf-section" };
	let ui = &mut *cx.ui;
	let head = ui.create(Tag::Div);
	ui.add_class(head, &format!("{prefix}-head"));
	ui.append(m.el, head);
	let mut s = Fold { head: Some(head), ..Fold::default() };
	let chev = ui.create(Tag::Span);
	ui.add_class(chev, "sf-chev");
	ui.set_attr(chev, "aria-hidden", "true");
	chips::set_icon(ui, chev, Some(Icon::Chev));
	if card {
		let icon = ui.create(Tag::Span);
		ui.add_class(icon, "sf-card-ic");
		ui.add_class(icon, "sf-hidden");
		ui.set_attr(icon, "aria-hidden", "true");
		ui.append(head, icon);
		s.icon = Some(icon);
	} else {
		ui.append(head, chev);
	}
	let title = ui.create(Tag::Div);
	ui.add_class(title, "sf-head");
	ui.append(head, title);
	s.title = Some(title);
	if card {
		let meta = ui.create(Tag::Span);
		ui.add_class(meta, "sf-card-meta");
		ui.add_class(meta, "sf-hidden");
		ui.append(head, meta);
		s.meta = Some(meta);
		let end = ui.create(Tag::Div);
		ui.add_class(end, "sf-card-end");
		ui.add_class(end, "sf-hidden");
		ui.append(head, end);
		s.end = Some(end);
		let chip = ui.mount_component::<stencil_kit::Chip<()>>(
			head,
			stencil_kit::Chip::default().class("sf-chip sf-hidden"),
		);
		let dot = ui.create(Tag::Span);
		ui.add_class(dot, "dot");
		ui.add_class(dot, "sf-hidden");
		ui.insert_before(chip, dot, ui.children(chip).first().copied());
		s.chip = Some(chip);
		if irc {
			let preview = ui.create(Tag::Span);
			ui.add_class(preview, "sf-irc-preview");
			ui.add_class(preview, "sf-hidden");
			ui.append(head, preview);
			s.irc_preview = Some(preview);
			let age = ui.create(Tag::Span);
			ui.add_class(age, "sf-irc-age");
			ui.add_class(age, "sf-hidden");
			ui.append(head, age);
			s.irc_age = Some(age);
		}
		ui.append(head, chev);
	}
	let body = ui.create(Tag::Div);
	ui.add_class(body, &format!("{prefix}-body"));
	ui.append(m.el, body);
	s.body = Some(body);
	if card {
		let more = ui.create(Tag::Button);
		ui.add_class(more, "sf-more");
		let lbl = ui.create(Tag::Span);
		ui.append(more, lbl);
		chips::append_icon(ui, more, Icon::Chev);
		ui.append(m.el, more);
		s.more = Some(more);
		let id = id.to_owned();
		cx.on(more, EventKind::Click, move |st: &mut State, ui, ev| {
			ev.stop();
			st.toggle(ui, &id);
		});
	}
	m.state = Some(Box::new(s));
}

/// Gives the head of `m` (node `id`) its toggle handlers while it collapses
/// and takes them away while it doesn't: a head that only titles its node
/// takes no clicks or taps.
fn listen(cx: &mut Cx<'_>, id: &str, m: &mut Mounted) {
	let s = m.state::<Fold>();
	let Some(head) = s.head else {
		return;
	};
	if s.collapsible == s.listening {
		return;
	}
	s.listening = s.collapsible;
	if !s.listening {
		cx.ui.off(head, EventKind::Click);
		cx.ui.off(head, EventKind::KeyDown);
		return;
	}
	let key = id.to_owned();
	cx.on(head, EventKind::Click, move |st: &mut State, ui, ev| {
		let Some((collapsible, end)) = st
			.nodes
			.get(&key)
			.and_then(|m| m.get::<Fold>())
			.map(|s| (s.collapsible, s.end))
		else {
			return;
		};
		// The `end` child's controls never fold the card, even where they
		// take no click themselves (a gap between buttons, a badge).
		let in_end = end.is_some_and(|end| ui.inclusive_ancestors(ev.target).any(|n| n == end));
		// Links and controls inside the head keep their own clicks, and a drag
		// that selected the head's text leaves it as it is.
		if collapsible && !in_end && !ev.mods.primary && !view::click_selected(ui) {
			st.toggle(ui, &key);
		}
	});
	let key = id.to_owned();
	cx.on(head, EventKind::KeyDown, move |st: &mut State, ui, ev| {
		if matches!(ev.key, Some(Key::Enter | Key::Space)) {
			ev.prevent();
			st.toggle(ui, &key);
		}
	});
}

/// Shows collapse state `collapsed` on `m`'s element.
fn apply_collapsed(ui: &mut Document, m: &mut Mounted, collapsed: bool) {
	let el = m.el;
	let s = m.state::<Fold>();
	s.collapsed = collapsed;
	ui.toggle_class(el, "collapsed", collapsed);
	ui.toggle_class(el, "nopreview", collapsed && s.preview.is_none());
	if !collapsed {
		ui.remove_class(el, "clamped");
	}
	if let Some(head) = s.head
		&& s.collapsible
	{
		ui.set_attr(head, "aria-expanded", if collapsed { "false" } else { "true" });
	}
	if let Some(more) = s.more {
		ui.set_attr(more, "aria-hidden", if collapsed { "false" } else { "true" });
	}
}

/// Draws the status chip for `status` (hidden when none).
fn status_chip(ui: &mut Document, chip: NodeId, status: Option<&str>) {
	for st in STATUSES {
		ui.remove_class(chip, &format!("st-{st}"));
	}
	let Some(status) = status else {
		ui.add_class(chip, "sf-hidden");
		return;
	};
	ui.remove_class(chip, "sf-hidden");
	ui.add_class(chip, &format!("st-{status}"));
	let (icon, label) = match status {
		"pending" => (Some(Icon::Clock), tr!("layout.pending")),
		"running" => (None, tr!("layout.running")),
		"done" => (Some(Icon::Check), tr!("layout.done")),
		"error" => (Some(Icon::X), tr!("layout.failed")),
		_ => (Some(Icon::Stop), tr!("layout.canceled")),
	};
	if let Some(&dot) = ui
		.children(chip)
		.first()
		.filter(|&&c| ui.has_class(c, "dot"))
	{
		ui.toggle_class(dot, "sf-hidden", icon.is_some());
	}
	let mut component = stencil_kit::Chip::default().label(label);
	if let Some(icon) = icon {
		component = component.icon(icon);
	}
	ui.patch_component::<stencil_kit::Chip<()>>(chip, component);
}

/// Flips `m`'s collapse state in the DOM (the `toggle` action); `None` when
/// the node does not collapse.
pub fn toggle(ui: &mut Document, m: &mut Mounted) -> Option<Toggle> {
	let s = m.get::<Fold>()?;
	if !s.collapsible {
		return None;
	}
	let collapsed = !s.collapsed;
	let key = s.key.clone();
	apply_collapsed(ui, m, collapsed);
	Some(Toggle { key, collapsed })
}

/// Whether a card or section may fold by itself ([`irc::schedule_fold`]):
/// collapsible, open, and with no `collapsed` from the program.
pub fn foldable(m: &Mounted) -> bool {
	m.get::<Fold>()
		.is_some_and(|s| s.collapsible && !s.collapsed && s.prop.is_none())
}

/// Whether a collapsible card or section is drawn collapsed; `None` for
/// anything that does not collapse. [`crate::thoughts`] matches a chain's
/// followers to its lead with it.
pub fn collapsed(m: &Mounted) -> Option<bool> {
	m.get::<Fold>()
		.filter(|s| s.collapsible)
		.map(|s| s.collapsed)
}

/// Whether a card or section skipped mounting its body while collapsed, so
/// expanding it needs a redraw to hydrate its children.
pub fn body_hidden(m: &Mounted) -> bool {
	m.get::<Fold>().is_some_and(|s| s.body_hidden)
}

/// Whether a card shows part of its body while collapsed (a `preview`;
/// sections never do).
pub fn previews(m: &Mounted) -> bool {
	m.get::<Fold>().is_some_and(|s| s.preview.is_some())
}

/// The element a card or section draws its head into (`div.sf-head`);
/// [`crate::thoughts`] puts a chain's label there.
pub fn title(m: &Mounted) -> Option<NodeId> {
	m.get::<Fold>()?.title
}

/// Collapsed cards with a preview: clamps the body to the preview when it
/// is taller, with the "N more lines" affordance.
pub fn fit(cx: &mut Cx<'_>, _node: &Node, m: &mut Mounted) {
	clamp(cx, m, None);
}

/// Applies the clamp the body's content height decides: as laid out, or
/// `estimate` (px) before it is ([`fold`]'s first draw).
fn clamp(cx: &mut Cx<'_>, m: &mut Mounted, estimate: Option<f32>) {
	let el = m.el;
	let line = cx.st.text_line();
	let s = m.state::<Fold>();
	let (Some(body), Some(more)) = (s.body, s.more) else {
		return;
	};
	let Some(lines) = s.preview.filter(|_| s.collapsed) else {
		cx.ui.remove_class(el, "clamped");
		return;
	};
	#[expect(clippy::cast_precision_loss, reason = "a small line count")]
	let clamp = lines as f32 * line;
	let natural = match estimate {
		Some(px) => px,
		None => content_height(cx.ui, body),
	};
	match clamp_state(natural, clamp, line) {
		Some(hidden) => {
			cx.ui.add_class(el, "clamped");
			// On the body: the card's own inline style is the common
			// props', which every `set` replaces.
			let css = cx.st.css(clamp);
			if s.clamp_px != Some(css) {
				s.clamp_px = Some(css);
				cx.ui.style(body).var("--sf-clamp", Length::Px(css));
			}
			if s.more_at == Some(hidden) {
				return;
			}
			s.more_at = Some(hidden);
			let label = tr!("layout.more_lines", count = hidden);
			if let Some(&lbl) = cx.ui.children(more).first() {
				cx.ui.set_text(lbl, &label);
			}
			cx.ui
				.set_attr(more, "title", tr!("layout.show_all", label = label));
		},
		None => cx.ui.remove_class(el, "clamped"),
	}
}

/// What the children `kids` of a body are estimated to take (px) before
/// they are laid out.
///
/// Their content's rows wrapped at `main`'s columns
/// ([`view::content_rows`]), `line` px each; a hidden child takes none. A
/// collapsed card or tool guesses its clamp from it as it is first drawn.
pub fn estimated_height<'a>(
	cx: &Cx<'_>,
	kids: impl IntoIterator<Item = &'a str>,
	line: f32,
) -> f32 {
	let doc = cx.doc();
	let cols = cx.cols(cx.ui.node(cx.st.regions[0]).layout().width);
	let rows: f32 = kids
		.into_iter()
		.filter_map(|id| doc.get(id))
		.filter(|kid| !Props(kid.props()).flag("hidden"))
		.map(|kid| view::content_rows(doc, kid, cols))
		.sum();
	rows * line
}

/// Height of `body`'s content: from its first laid-out child's top to its
/// last one's bottom.
///
/// Unlike the body's scroll size it leaves out the body's
/// padding and does not change once the body is clamped (a tail clamp aligns
/// the content to the bottom, and the overflow above it does not scroll), as
/// long as the clamped body's children do not shrink: the sheets give them
/// `flex-shrink:0`, since a child that clips its own overflow (code, diff)
/// would otherwise shrink to the clamp and read as fitting.
pub fn content_height(ui: &Document, body: NodeId) -> f32 {
	let (mut top, mut bottom) = (f32::INFINITY, f32::NEG_INFINITY);
	for &kid in ui.children(body) {
		let l = ui.node(kid).layout();
		if l.has_box && l.height > 0.0 {
			top = top.min(l.y);
			bottom = bottom.max(l.y + l.height);
		}
	}
	(bottom - top).max(0.0)
}

/// What a clamped preview's button offers: code's and an output's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Note {
	/// "N more lines" (a tail preview's "N earlier lines"): expands the block
	/// in place.
	More(usize),
	/// "Expand": opens the folded disclosure around the block, which shows
	/// more than these lines, so it names no count.
	Open,
	/// "Show less": folds the expanded block again.
	Less,
}

/// Whether content `natural` px tall overflows a `clamp` px preview of
/// `line` px lines: the lines it hides, `None` when it fits.
///
/// A partial line
/// counts once it shows more than a quarter line, so rounding noise in the
/// measured height never adds a line.
pub fn clamp_state(natural: f32, clamp: f32, line: f32) -> Option<usize> {
	if line <= 0.0 || natural <= clamp + line * 0.25 {
		return None;
	}
	#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "positive, small")]
	Some(((natural - clamp) / line - 0.25).ceil().max(1.0) as usize)
}

#[cfg(test)]
mod tests {
	use super::clamp_state;

	#[test]
	fn a_body_within_the_preview_is_not_clamped() {
		assert_eq!(clamp_state(170.0, 170.0, 17.0), None);
		assert_eq!(clamp_state(174.0, 170.0, 17.0), None, "a sliver under a quarter line fits");
		assert_eq!(clamp_state(0.0, 170.0, 17.0), None);
	}

	#[test]
	fn overflow_counts_hidden_lines_rounding_partial_ones_up() {
		assert_eq!(clamp_state(187.0, 170.0, 17.0), Some(1));
		assert_eq!(clamp_state(340.0, 170.0, 17.0), Some(10));
		assert_eq!(
			clamp_state(341.0, 170.0, 17.0),
			Some(10),
			"a sliver past whole lines is not a line"
		);
		assert_eq!(clamp_state(346.0, 170.0, 17.0), Some(11));
		assert_eq!(clamp_state(500.0, 170.0, 0.0), None);
	}
}
