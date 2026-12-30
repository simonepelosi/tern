//! The dock's composer: finding it, folding it while unfocused, and the
//! decos the view draws around it (caption, brand, + button, place and
//! tag chips, the welcome card's slot, the bar's chips in an ask).

use stencil_i18n::tr;
use stencil_ui::css::Transform;

use super::*;

/// A level above the subagent omp shows ([`ancestors`]).
pub struct Level {
	/// What it is called.
	pub(crate) label: String,
	/// The node whose click goes there.
	pub(crate) node:  String,
	/// That click's action.
	pub(crate) act:   String,
}

/// Only an actionable exit provides a way back; crumbs alone do not.
fn click(node: &Node) -> Option<&str> {
	Props(node.props()).obj("actions")?.str("click")
}

impl Composer {
	/// Whether [`ancestors`] would offer a way back, without building any
	/// labels.
	pub(super) fn has_ancestors(&self, doc: &Document) -> bool {
		let Some(dock) = doc.get("dock") else {
			return false;
		};
		*self
			.ids
			.borrow_mut()
			.ancestors
			.update(doc.subtree_epoch(dock), |_| {
				find(doc, dock, |n| part::composer(n) == Some("exit") && click(n).is_some()).is_some()
			})
	}
}

/// The levels above the subagent the dock shows, root first: the main
/// session (the composer's `exit` part), then each `crumb` part in order,
/// each with a click action. Empty without a way back.
pub fn ancestors(doc: &Document) -> Vec<Level> {
	let Some(dock) = doc.get("dock") else {
		return Vec::new();
	};
	let mut root = None;
	let mut crumbs = Vec::new();
	let mut stack = vec![dock];
	while let Some(node) = stack.pop() {
		let p = Props(node.props());
		let level = part::composer(node);
		if matches!(level, Some("exit" | "crumb"))
			&& let Some(act) = click(node)
		{
			let exit = level == Some("exit");
			let level = Level {
				label: if exit {
					tr!("view_composer.main_session").into_owned()
				} else {
					p.str("text").unwrap_or_default().to_owned()
				},
				node:  node.id().to_owned(),
				act:   act.to_owned(),
			};
			if exit {
				root = Some(level);
			} else {
				crumbs.push(level);
			}
		}
		let at = stack.len();
		stack.extend(doc.children(node));
		stack[at..].reverse();
	}
	let Some(root) = root else {
		return Vec::new();
	};
	let mut out = Vec::with_capacity(crumbs.len() + 1);
	out.push(root);
	out.extend(crumbs);
	out
}

/// The first node under `root` (itself included) satisfying `want`, depth
/// first.
pub(super) fn find<'d>(
	doc: &'d Document,
	root: &'d Node,
	want: impl Fn(&Node) -> bool + Copy,
) -> Option<&'d Node> {
	// TSP bounds the tree depth, so the call stack suffices even for a wide
	// dock.
	if want(root) {
		return Some(root);
	}
	doc.children(root).find_map(|child| find(doc, child, want))
}

/// A transcript before its first turn, with or without a welcome card.
pub(super) struct Opening<'a> {
	/// The welcome card that seats a floating composer, when present.
	pub(super) welcome: Option<&'a Node>,
}

/// Finds the opening if `main` holds only a welcome card and startup
/// chrome (spacers, toasts, role-less text, notices). Stops at the first
/// transcript item, so a long chat costs its first few children.
pub(super) fn opening(doc: &Document) -> Option<Opening<'_>> {
	let mut welcome = None;
	for node in doc.children(doc.get("main")?) {
		match (node.kind(), part::chat(node)) {
			(Kind::Card, Some(part::Chat::Welcome)) => welcome = Some(node),
			(_, Some(part::Chat::Notice)) => {},
			(Kind::Spacer | Kind::Toast, _) => {},
			(Kind::Text, None) if Props(node.props()).str("role").is_none() => {},
			_ => return None,
		}
	}
	Some(Opening { welcome })
}

/// A welcome followed by a conversation, not a first send. A new prompt
/// can itself arrive settled, and can already have a streaming reply.
pub(super) fn restoring_history(doc: &Document) -> bool {
	let Some(main) = doc.get("main") else {
		return false;
	};
	let mut saw_prompt = false;
	for node in doc.children(main) {
		if node.settled() && part::reply_shaped(node) {
			return true;
		}
		if part::chat(node) == Some(part::Chat::Prompt) {
			if saw_prompt {
				return true;
			}
			saw_prompt = true;
		}
	}
	false
}

/// The dock's composer column (omp's `omp.editor*`) node in `doc`, if omp
/// shows one.
pub fn composer_node<'d>(st: &State, doc: &'d Document) -> Option<&'d Node> {
	let [col, _] = composer_parts(st, doc);
	col
}

/// The bar (`omp.composer.bar`) of the dock's composer ([`composer_node`]).
pub fn composer_bar<'d>(st: &State, doc: &'d Document) -> Option<&'d Node> {
	let [_, bar] = composer_parts(st, doc);
	bar
}

/// The dock's composer column and its bar, searched for again only once the
/// dock's subtree stamp moved ([`ComposerIds`]).
fn composer_parts<'d>(st: &State, doc: &'d Document) -> [Option<&'d Node>; 2] {
	let Some(dock) = doc.get("dock") else {
		return [None, None];
	};
	let mut ids = st.composer.ids.borrow_mut();
	let epoch = doc.subtree_epoch(dock);
	if ids.at != Some(epoch) {
		let col = find(doc, dock, |n| part::composer(n) == Some("composer"));
		let bar = col.and_then(|col| find(doc, col, |n| part::composer(n) == Some("bar")));
		ids.at = Some(epoch);
		ids.col = col.map(|n| n.id().into());
		ids.bar = bar.map(|n| n.id().into());
	}
	[ids.col.as_deref(), ids.bar.as_deref()].map(|id| id.and_then(|id| doc.get(id)))
}

/// The dock's composer ([`composer_node`]) as drawn.
pub fn composer(cx: &Cx<'_>) -> Option<NodeId> {
	Some(cx.st.nodes.get(composer_node(cx.st, cx.doc())?.id())?.el)
}

/// The dialog omp draws over its composer (`omp.dock.dialog`: the call
/// panel, a question, a waiting approval) as drawn; the upper one of two.
pub fn composer_dialog(cx: &Cx<'_>) -> Option<NodeId> {
	let dialog = dialogs(cx.st, cx.doc())?.next()?;
	Some(cx.st.nodes.get(dialog.id())?.el)
}

/// The dialogs over the dock's composer ([`composer_dialog`]), top first.
pub(super) fn dialogs<'d>(st: &State, doc: &'d Document) -> Option<impl Iterator<Item = &'d Node>> {
	let column = doc.get(composer_node(st, doc)?.parent()?)?;
	Some(
		doc.children(column)
			.filter(|n| n.role() == Some("omp.dock.dialog")),
	)
}

/// How long the composer's fold and unfold motion takes (ms). Hosts keep a
/// pane's motion at full rate at least this long once it loses focus, so
/// the fold never plays under a background frame cap.
pub const FOLD_MS: f64 = 320.0;

/// The composer's rows whose height closes while the pane is unfocused.
fn composer_rows(cx: &Cx<'_>) -> Vec<NodeId> {
	let Some(col) = composer(cx) else {
		return Vec::new();
	};
	cx.ui
		.children(col)
		.iter()
		.copied()
		.filter(|&c| {
			cx.ui.has_class(c, "sf-editor")
				|| cx
					.ui
					.attr(c, "data-composer-part")
					.and_then(|v| v.text())
					.is_some_and(|r| matches!(&*r, "fold-row" | "attachments"))
		})
		.collect()
}

/// Measures new folded rows and remembers open heights at the frame's layout.
/// Nothing showed such a row open (it is new, or its pane is shown again), so
/// it closes at once.
pub(super) fn measure_fold(cx: &mut Cx<'_>) {
	if cx.st.composer.fold.folded {
		for row in std::mem::take(&mut cx.st.composer.fold.due) {
			if cx.ui.contains(row) {
				let h = cx.ui.box_size(row).h;
				if h > 0.0 {
					cx.st.composer.fold.heights.insert(row, h);
				}
				cap_row(cx, row, 0.0);
			}
		}
		return;
	}
	cx.st.composer.fold.due.clear();
	if cx.st.composer.fold.unfold_end.is_some() {
		return;
	}
	for row in composer_rows(cx) {
		let h = cx.ui.box_size(row).h;
		if h > 0.0 {
			cx.st.composer.fold.heights.insert(row, h);
		}
	}
}

/// Caps a row at `height` at once, ending the motion it had.
fn cap_row(cx: &mut Cx<'_>, row: NodeId, height: f32) {
	if let Some(anim) = cx.st.composer.fold.anims.remove(&row) {
		cx.ui.anim_cancel(anim);
	}
	cx.ui.style(row).set(Property::MaxHeight, cx.st.css(height));
}

/// Moves a row from its last laid-out height to its new cap without a flush.
/// A row nothing showed at that height (the view out of sight or catching up
/// as it shows again, [`State::out_of_sight`], or the row laid out nowhere
/// last frame) takes its cap at once.
fn fold_row(cx: &mut Cx<'_>, row: NodeId, height: f32) {
	let shown = !cx.st.out_of_sight() && cx.ui.node(row).layout().has_box;
	let from = cx.st.css(cx.ui.box_size(row).h);
	let to = cx.st.css(height);
	cap_row(cx, row, height);
	if shown && (from - to).abs() > 0.5 {
		let anim = cx.ui.animate(
			row,
			vec![
				Keyframe::new().set(Property::MaxHeight, from),
				Keyframe::new().set(Property::MaxHeight, to),
			],
			timing(FOLD_MS, TimingFunction::CubicBezier(0.2, 0.7, 0.2, 1.0), Fill::None),
		);
		cx.st.composer.fold.anims.insert(row, anim);
	}
}

/// Slides the bar's items that a fold flip moved ([`sync_fold`]: the end
/// slot left the row or rejoined it) from their last frame's places into
/// their new ones, across only: the rows' height motion carries the bar down
/// and up. Runs once the bar's fit laid the new row out.
pub(super) fn glide_bar(cx: &mut Cx<'_>) {
	let glide = std::mem::take(&mut cx.st.composer.fold.glide);
	if glide.is_empty() || cx.st.out_of_sight() {
		return;
	}
	for (el, from) in glide {
		if !cx.ui.contains(el) {
			continue;
		}
		if let Some(anim) = cx.st.composer.fold.anims.remove(&el) {
			cx.ui.anim_cancel(anim);
		}
		let dx = cx.st.css(from - cx.ui.node(el).layout().x);
		if dx.abs() < 0.5 {
			continue;
		}
		let anim = cx.ui.animate(
			el,
			vec![
				Keyframe::new().set(Property::Translate, Transform::translate_x(dx)),
				Keyframe::new().set(Property::Translate, Transform::translate(0.0_f32, 0.0_f32)),
			],
			timing(FOLD_MS, TimingFunction::CubicBezier(0.2, 0.7, 0.2, 1.0), Fill::None),
		);
		cx.st.composer.fold.anims.insert(el, anim);
	}
}

/// Whether the dock's composer folds to its one row: the pane lost the keys
/// ([`unfocused_fold`]), or the program folds it itself
/// (`folded`: its keys are elsewhere in its document, such as on omp's
/// question above the composer).
pub(super) fn composer_folds(env: &Env<'_>, st: &State, doc: &Document) -> bool {
	unfocused_fold(env, st, doc)
		|| composer_node(st, doc).is_some_and(|n| Props(n.props()).bool("folded").unwrap_or(false))
}

/// Whether the dock's composer folds for the pane having lost the keys
/// ([`Env::focused`]): the user ([`Env::fold_unfocused`]) and the composer
/// (`foldUnfocused`) let it fold. The tray folds to its dots with it
/// ([`crate::tray::sync`]).
pub fn unfocused_fold(env: &Env<'_>, st: &State, doc: &Document) -> bool {
	!env.focused
		&& env.fold_unfocused
		&& composer_node(st, doc)
			.is_some_and(|n| Props(n.props()).bool("foldUnfocused").unwrap_or(true))
}

/// Folds from the last frame's geometry; unfolded rows grow freely once motion
/// lands.
pub(super) fn sync_fold(cx: &mut Cx<'_>) {
	let folded = composer_folds(cx.env, cx.st, cx.doc());
	let flipped = cx.st.composer.fold.folded != folded;
	cx.st.composer.fold.folded = folded;
	if flipped {
		// The end slot leaves the bar's row or rejoins it (omp-composer.css):
		// the caption's end moves with the usage, and what moved glides.
		cx.st.composer.bar.refit();
		cx.st.composer.fold.glide = bar_el(cx).map_or_default(|bar| {
			cx.ui
				.children(bar)
				.iter()
				.filter(|&&c| cx.ui.node(c).layout().has_box)
				.map(|&c| (c, cx.ui.node(c).layout().x))
				.collect()
		});
	}
	let rows = composer_rows(cx);
	cx.st
		.composer
		.fold
		.heights
		.retain(|row, _| cx.ui.contains(*row));
	cx.st
		.composer
		.fold
		.anims
		.retain(|row, _| cx.ui.contains(*row));
	if folded {
		cx.st.composer.fold.unfold_end = None;
		for &row in &rows {
			if !cx.ui.node(row).layout().has_box {
				if cx.st.composer.fold.heights.contains_key(&row) {
					cap_row(cx, row, 0.0);
				} else if !cx.st.composer.fold.due.contains(&row) {
					cx.st.composer.fold.due.push(row);
				}
			} else if flipped {
				fold_row(cx, row, 0.0);
			} else {
				// Rows rebuilt while folded start capped too.
				cx.ui.style(row).set(Property::MaxHeight, 0.0);
			}
		}
	} else if flipped
		&& (cx.st.out_of_sight() || rows.iter().all(|&r| !cx.ui.node(r).layout().has_box))
	{
		// Nothing showed it folded: it opens at once.
		cx.st.composer.fold.unfold_end = None;
		for &row in &rows {
			if let Some(anim) = cx.st.composer.fold.anims.remove(&row) {
				cx.ui.anim_cancel(anim);
			}
			cx.ui.style(row).clear(Property::MaxHeight);
		}
	} else if flipped {
		for &row in &rows {
			let h = cx
				.st
				.composer
				.fold
				.heights
				.get(&row)
				.copied()
				.unwrap_or(cx.st.line + 4.0 * cx.st.zoom);
			fold_row(cx, row, h);
		}
		let end = cx.env.now + FOLD_MS;
		cx.st.composer.fold.unfold_end = Some(end);
		let rc = Rc::clone(cx.rc);
		let dock = cx.st.regions[1];
		cx.ui.after_for(dock, FOLD_MS + 40.0, move |ui| {
			let Ok(mut st) = rc.try_borrow_mut() else {
				return;
			};
			if st.composer.fold.folded || st.composer.fold.unfold_end != Some(end) {
				return;
			}
			st.composer.fold.unfold_end = None;
			for &row in &rows {
				if ui.contains(row) {
					ui.style(row).clear(Property::MaxHeight);
				}
			}
		});
	} else if cx
		.st
		.composer
		.fold
		.unfold_end
		.is_some_and(|end| cx.env.now >= end)
	{
		cx.st.composer.fold.unfold_end = None;
		for &row in &rows {
			cx.ui.style(row).clear(Property::MaxHeight);
		}
	}
}

/// Longest draft preview the caption carries (chars); CSS ellipsizes it to
/// the bar long before.
const DRAFT_CHARS: usize = 160;

/// What composer `col` holds unsent, as the folded caption previews it: its
/// editor's text on one line (whitespace runs as one space, at most
/// [`DRAFT_CHARS`]), else how many attachments wait. Empty: nothing.
pub(super) fn draft(doc: &Document, col: &Node) -> String {
	let mut out = String::new();
	if let Some(editor) = find(doc, col, |n| n.kind() == Kind::Editor) {
		for word in editor.text().split_whitespace() {
			if out.len() >= DRAFT_CHARS {
				break;
			}
			if !out.is_empty() {
				out.push(' ');
			}
			out.push_str(word);
		}
		if let Some((cut, _)) = out.char_indices().nth(DRAFT_CHARS) {
			out.truncate(cut);
		}
	}
	if out.is_empty()
		&& let Some(chips) = find(doc, col, |n| part::composer(n) == Some("attachments"))
		&& !Props(chips.props()).flag("hidden")
	{
		match doc.children(chips).count() {
			0 => {},
			1 => out.push_str("1 attachment"),
			n => {
				let _ = write!(out, "{n} attachments");
			},
		}
	}
	out
}

/// Keeps the folded composer's caption as a `div.sf-deco.sf-caption` in the
/// dock's composer bar (omp's `omp.composer.bar` row; `place` leaves
/// `.sf-deco` children alone, `order` in CSS puts it first): the name
/// ([`Env::caption`]) and, while the composer holds one, a preview of the
/// unsent draft ([`draft`]), so a folded pane still shows what waits in it.
/// A phone's top bar names the session: there the name says who a message
/// goes to ([`crate::agents::addressee`]), and what omp says it is doing
/// moves in ahead of it ([`sync_status`]). Nowhere when there is no bar, or
/// neither name nor draft. True when the DOM changed.
pub(super) fn sync_caption(cx: &mut Cx<'_>) -> bool {
	let name = if cx.env.phone {
		Cow::Owned(tr!("view_composer.message_recipient", name = crate::agents::addressee(cx)))
	} else {
		Cow::Borrowed(cx.env.caption.title)
	};
	let (glyph, turn) = if cx.env.phone {
		("", None)
	} else {
		(cx.env.caption.glyph, cx.env.caption.state)
	};
	let col = composer_node(cx.st, cx.doc());
	let turn = if turn == Some(CaptionState::Idle)
		&& col.is_some_and(|col| Props(col.props()).tone() == Some("pending"))
	{
		Some(CaptionState::Working)
	} else {
		turn
	};
	let draft = col.map_or_default(|col| draft(cx.doc(), col));
	let host = col
		.filter(|_| !name.is_empty() || !draft.is_empty())
		.and_then(|_| bar_el(cx));
	let editor = col
		.and_then(|col| find(cx.doc(), col, |n| n.kind() == Kind::Editor))
		.map(|n| n.id().to_owned());
	let old = cx
		.st
		.composer
		.caption
		.take()
		.filter(|c| cx.ui.contains(c.el));
	let Some(host) = host else {
		let Some(old) = old else {
			return false;
		};
		// What it shows goes back where it was, not with it.
		for id in [&old.status, &old.usage].into_iter().flatten() {
			unport(cx, id);
		}
		cx.ui.remove(old.el);
		cx.st.composer.bar.refit();
		return true;
	};
	let mut changed = false;
	let mut cap = if let Some(cap) = old {
		cap
	} else {
		let el = cx.ui.create(Tag::Div);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-caption");
		// The folded row stands for the composer: a click on it brings the
		// keys to its editor, as a click into the editor does. A program
		// that folds its composer while its keys are elsewhere (`folded`)
		// unfolds it there.
		cx.on(el, EventKind::Click, |st, _, _| {
			let id = st.composer.caption.as_ref().and_then(|c| c.editor.clone());
			if let Some(id) = id.filter(|id| st.editing.focus.as_ref() != Some(id)) {
				st.event(json!({ "ev": "focus", "id": id }));
			}
		});
		CaptionView {
			el,
			name: String::new(),
			glyph: String::new(),
			turn: None,
			draft: String::new(),
			editor: None,
			status: None,
			usage: None,
		}
	};
	cap.editor = editor;
	if cx.ui.parent(cap.el) != Some(host) {
		let first = cx.ui.children(host).first().copied();
		cx.ui.insert_before(host, cap.el, first);
		changed = true;
	}
	let fallback = if glyph.is_empty() {
		outcome_icon(turn)
	} else {
		None
	};
	if cap.name != name
		|| cap.glyph != glyph
		|| cap.draft != draft
		|| (glyph.is_empty() && outcome_icon(cap.turn) != fallback)
	{
		draw_caption(cx.ui, cap.el, &name, glyph, fallback, &draft);
		name.as_ref().clone_into(&mut cap.name);
		glyph.clone_into(&mut cap.glyph);
		cap.draft = draft;
		changed = true;
	}
	if cap.turn != turn {
		cx.ui
			.patch_attr(cap.el, "data-turn", turn.map(CaptionState::key));
		cap.turn = turn;
		changed = true;
	}
	// Joining the bar or saying something else, the caption lies over the
	// row and leaves its fit be while it holds; what it shows coming from
	// the row or going back moves the row's items.
	if changed {
		cx.st.composer.bar.check();
	}
	if sync_status(cx, &mut cap) {
		cx.st.composer.bar.refit();
		changed = true;
	}
	cx.st.composer.caption = Some(cap);
	fold_usage(cx);
	changed
}

/// On a phone, writes the composer's usage as one total of what it bills
/// ([`total`]) over the text omp drew, which its `title` keeps whole.
fn fold_usage(cx: &mut Cx<'_>) {
	if !cx.env.phone {
		return;
	}
	let doc = cx.doc();
	let Some(node) = composer_bar(cx.st, doc).and_then(|bar| {
		doc.children(bar)
			.find(|n| part::composer(n) == Some("usage"))
	}) else {
		return;
	};
	let Some(el) = cx.st.nodes.get(node.id()).map(|m| m.el) else {
		return;
	};
	let Some(folded) = total(Props(node.props())) else {
		return;
	};
	if cx.ui.text_content(el) != folded {
		cx.ui.set_text(el, &folded);
	}
}

/// One total of what a cost text bills (its `spend`: `paid` dollars and
/// `subscription` use): the paid amount, starred when subscription use
/// mixes in, else the subscription's (`S`). `None` without a `spend` or an
/// amount: the text stays.
fn total(p: Props<'_>) -> Option<String> {
	let spend = p.obj("spend")?;
	let paid = spend.num("paid").unwrap_or(0.0);
	let sub = spend.num("subscription").unwrap_or(0.0);
	match (paid > 0.0, sub > 0.0) {
		(true, true) => Some(format!("${paid:.2}*")),
		(true, false) => Some(format!("${paid:.2}")),
		(false, true) => Some(format!("S{sub:.2}")),
		(false, false) => None,
	}
}

/// Shows the dock's status column ([`status_column`]: omp's working row,
/// the Spindle, the turn's time and what it is doing, or its retry hint) in
/// caption `cap` on a phone while the composer folds, in the place of the
/// session's name, and puts it back over the composer otherwise ([`port`]).
/// While it shows something the caption is `.sf-busy` and holds the
/// composer's usage too, which the sheet sets under the turn's time. True
/// when the DOM changed.
fn sync_status(cx: &mut Cx<'_>, cap: &mut CaptionView) -> bool {
	let doc = cx.doc();
	let status = (cx.env.phone && composer_folds(cx.env, cx.st, doc))
		.then(|| status_column(doc))
		.flatten()
		.and_then(|n| cx.st.nodes.get(n.id()).map(|m| (n.id(), m.el)));
	let mut changed = hold(cx, &mut cap.status, status, cap.el);
	let busy = status.is_some_and(|(_, el)| !cx.ui.has_class(el, "sf-void"));
	cx.ui.toggle_class(cap.el, "sf-busy", busy);
	let usage = busy
		.then(|| composer_bar(cx.st, doc))
		.flatten()
		.and_then(|bar| {
			doc.children(bar)
				.find(|n| part::composer(n) == Some("usage"))
		})
		.and_then(|n| cx.st.nodes.get(n.id()).map(|m| (n.id(), m.el)));
	changed |= hold(cx, &mut cap.usage, usage, cap.el);
	changed
}

/// Keeps drawn node `want` (its id and element) shown in caption element
/// `host` ([`port`]), the node `held` names until then going back where it
/// was ([`unport`]); `held` names `want` after. True when the DOM changed.
fn hold(
	cx: &mut Cx<'_>,
	held: &mut Option<String>,
	want: Option<(&str, NodeId)>,
	host: NodeId,
) -> bool {
	let old = held.take_if(|old| want.is_none_or(|(id, _)| id != old.as_str()));
	if let Some(old) = &old {
		unport(cx, old);
	}
	let Some((id, el)) = want else {
		return old.is_some();
	};
	let moved = cx.ui.parent(el) != Some(host);
	port(cx, id, host);
	*held = Some(id.to_owned());
	old.is_some() || moved
}

/// omp's status column in the dock (`omp.hud.status`): a child of its
/// activity line (`omp.hud.activity`), or of the dock itself from an omp
/// without one.
fn status_column(doc: &Document) -> Option<&Node> {
	let is = |n: &Node, role: &str| Props(n.props()).str("role") == Some(role);
	doc.children(doc.get("dock")?).find_map(|c| {
		if is(c, "omp.hud.status") {
			Some(c)
		} else if is(c, "omp.hud.activity") {
			doc.children(c).find(|k| is(k, "omp.hud.status"))
		} else {
			None
		}
	})
}

/// Keeps the program's mark (its app icon: omp's, hermes's) as a
/// `div.sf-deco.sf-brand` leading the dock's composer bar, for chat styles
/// that draw the bar as a status strip led by it (Console); others hide it.
/// A program that never said `hello` but speaks omp's composer roles is omp;
/// an app without an icon gets no mark. True when the DOM changed.
pub(super) fn sync_brand(cx: &mut Cx<'_>) -> bool {
	let app = cx.env.surfaces.app().unwrap_or("omp");
	let host = bar_el(cx).zip(crate::icons::named(app));
	let mut old = cx
		.st
		.composer
		.brand
		.take()
		.filter(|(el, _)| cx.ui.contains(*el));
	if let Some((el, drawn)) = &old
		&& (host.is_none() || drawn != app)
	{
		cx.ui.remove(*el);
		old = None;
		if host.is_none() {
			return true;
		}
	}
	let Some((host, icon)) = host else {
		return false;
	};
	let el = old.map_or_else(
		|| {
			let el = cx.ui.create(Tag::Div);
			cx.ui.add_class(el, "sf-deco");
			cx.ui.add_class(el, "sf-brand");
			cx.ui.set_attr(el, "title", app.to_owned());
			chips::append_icon(cx.ui, el, icon);
			el
		},
		|(el, _)| el,
	);
	let moved = cx.ui.parent(el) != Some(host);
	if moved {
		let first = cx.ui.children(host).first().copied();
		cx.ui.insert_before(host, el, first);
	}
	cx.st.composer.brand = Some((el, app.to_owned()));
	moved
}

/// The composer's own buttons, whose press is never a paste: +, Send,
/// Stop and Skip & send.
const COMPOSER_BUTTONS: &str = concat!(
	".sf-attach,",
	"[data-role='omp.composer.send'],",
	"[data-role='omp.composer.stop'],",
	"[data-role='omp.composer.skip']",
);

/// A finger held on the dock's composer outside its focused field (the bar
/// and its chips, the folded caption, the card around the text): the
/// composer's, never the pane's context menu, which is no menu for a
/// thumb. On a phone whose session has agents, it lists them, rising out of
/// the composer ([`crate::agents::list`]): a tap types, a hold goes to an
/// agent. Otherwise what a finger holds a composer for is Paste: the host is
/// asked for the field's menu where the finger is ([`Output::FieldMenu`]),
/// as a hold in the field asks on its lift ([`kinds::editor`]). Held on one
/// of its buttons ([`COMPOSER_BUTTONS`]), nothing opens.
pub(super) fn composer_hold(st: &mut State, ui: &stencil_ui::Document, ev: &mut Event) {
	// The finger's own press is still down (an assistive context menu
	// request has none, and a mouse's secondary button is the pane's).
	if ev.button != PointerButton::Secondary
		|| !ui.direct(ev.pointer)
		|| ui.input().pressed() != Some(PointerButton::Primary)
	{
		return;
	}
	let Some(composer) = ui.closest(ev.target, "[data-composer-part='composer']") else {
		return;
	};
	ev.prevent();
	ev.stop();
	if ui.closest(ev.target, COMPOSER_BUTTONS).is_none()
		&& !crate::agents::list(st, composer, ev.x, ev.y)
	{
		st.out.push(Output::FieldMenu { x: ev.x, y: ev.y });
	}
}

/// Keeps + as a `button.sf-deco.sf-attach` leading the dock's composer bar
/// (after the program's mark) while the host can attach to the prompt
/// ([`Env::attach`]): a tap asks the host what to attach
/// ([`Output::Attach`]). Nowhere without a bar. True when the DOM changed.
pub(super) fn sync_attach(cx: &mut Cx<'_>) -> bool {
	let host = bar_el(cx).filter(|_| cx.env.attach);
	let old = cx
		.st
		.composer
		.attach
		.take()
		.filter(|&el| cx.ui.contains(el));
	let Some(host) = host else {
		let Some(el) = old else {
			return false;
		};
		cx.ui.remove(el);
		return true;
	};
	let el = old.unwrap_or_else(|| {
		let el = cx.ui.create(Tag::Button);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-attach");
		cx.ui
			.set_attr(el, "aria-label", tr!("view_composer.attach"));
		cx.ui.set_attr(el, "title", tr!("view_composer.attach"));
		cx.ui.set_attr(el, "aria-haspopup", "menu");
		chips::append_icon(cx.ui, el, Icon::Plus);
		// The keys stay in the prompt: its keyboard, and the composer on
		// it, stay put under the menu.
		cx.on(el, EventKind::PointerDown, |_, _, ev| ev.keep_focus());
		cx.on(el, EventKind::Click, move |st, _, ev| {
			ev.stop();
			st.out.push(Output::Attach { anchor: el });
		});
		el
	});
	// After the mark when it leads the bar, else first.
	let brand = cx
		.st
		.composer
		.brand
		.as_ref()
		.map(|&(b, _)| b)
		.filter(|&b| cx.ui.parent(b) == Some(host));
	let kids = cx.ui.children(host);
	let at = brand
		.and_then(|b| kids.iter().position(|&k| k == b))
		.map_or(0, |i| i + 1);
	let next = kids.get(at).copied();
	let placed = next == Some(el);
	if !placed {
		cx.ui.insert_before(host, el, next);
	}
	cx.st.composer.attach = Some(el);
	!placed
}

/// Fits the composer's rim, context line and Spine's paper to the mode chip.
/// Read the drawn row so an exiting chip keeps its room until it disappears.
/// A props pass can replace the column's inline style without moving the chip:
/// let the style setter compare against the value actually on the column.
pub(super) fn fit_bud(cx: &mut Cx<'_>) {
	let ui = &*cx.ui;
	let child = |parent, role: &str| {
		ui.children(parent).iter().copied().find(|&el| {
			ui.attr(el, "data-role")
				.and_then(|v| v.text())
				.is_some_and(|r| r == role)
		})
	};
	let bud = composer(cx).and_then(|col| {
		let row = child(col, "omp.composer.line")?;
		let chip = ui.node(child(row, "omp.composer.mode")?);
		let style = &chip.style().computed;
		if !chip.layout().has_box || !style.is(Property::Position, Keyword::Absolute) {
			return None;
		}
		Some((ui.parent(col)?, cx.st.css(chip.layout().width)))
	});
	let holder = bud.map(|(el, _)| el);
	if let Some(old) = std::mem::replace(&mut cx.st.composer.bud_holder, holder)
		&& Some(old) != holder
		&& ui.contains(old)
	{
		cx.ui.style(old).clear_var("--sf-bud-w");
	}
	if let Some((el, width)) = bud {
		cx.ui.style(el).var("--sf-bud-w", Length::Px(width));
	}
}

/// Keeps the expand button as a `button.sf-deco.sf-expand` at the top right
/// of the dock composer's draft ([`expand_host`]) while the host edits
/// drafts in its own editor ([`Env::draft_editor`]) and the program applies
/// `edit` events: a click asks the host to ([`Output::EditDraft`]). It
/// shows (`.on`) once the draft runs past a line ([`fit_expand`]). True when
/// the DOM changed.
pub(super) fn sync_expand(cx: &mut Cx<'_>) -> bool {
	let host = (cx.env.draft_editor && cx.st.host.features.edit)
		.then(|| expand_host(cx))
		.flatten();
	let old = cx
		.st
		.composer
		.expand
		.take()
		.filter(|&el| cx.ui.contains(el));
	let Some(host) = host else {
		let Some(el) = old else {
			return false;
		};
		cx.ui.remove(el);
		return true;
	};
	let el = old.unwrap_or_else(|| {
		let el = cx.ui.create(Tag::Button);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-expand");
		cx.ui
			.set_attr(el, "aria-label", tr!("view_composer.open_in_editor"));
		cx.ui
			.set_attr(el, "title", tr!("view_composer.open_in_editor"));
		chips::append_icon(cx.ui, el, Icon::Expand);
		// The keys stay in the composer until the editor takes them.
		cx.on(el, EventKind::PointerDown, |_, _, ev| ev.keep_focus());
		cx.on(el, EventKind::Click, |st, _, ev| {
			ev.stop();
			st.out.push(Output::EditDraft);
		});
		el
	});
	let moved = cx.ui.parent(el) != Some(host);
	if moved {
		cx.ui.append(host, el);
	}
	cx.st.composer.expand = Some(el);
	moved
}

/// The row the expand button ([`sync_expand`]) tops: the composer's
/// attachments row while it shows cards, so the button takes the
/// composer's top right over them, else the editor's own row. A style
/// that frames the prompt line alone ([`Chat::frames_line`]) keeps it on
/// the editor's row, inside the frame.
fn expand_host(cx: &Cx<'_>) -> Option<NodeId> {
	let doc = cx.doc();
	let chips = (!cx.st.look.skin.is_some_and(Chat::frames_line))
		.then(|| composer_node(cx.st, doc))
		.flatten()
		.and_then(|col| find(doc, col, |n| part::composer(n) == Some("attachments")))
		.filter(|n| !Props(n.props()).flag("hidden") && doc.children(n).next().is_some())
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el)
		.filter(|&el| cx.ui.contains(el));
	chips.or_else(|| cx.ui.parent(composer_editor(cx.ui, cx.st)?.1.el))
}

/// Shows the expand button ([`sync_expand`]) while the composer's draft runs
/// past a line as laid out ([`kinds::editor::multiline`]). True when that
/// changed.
pub(super) fn fit_expand(cx: &mut Cx<'_>) -> bool {
	let Some(el) = cx.st.composer.expand.filter(|&el| cx.ui.contains(el)) else {
		return false;
	};
	let on = composer_editor(cx.ui, cx.st).is_some_and(|(_, m)| kinds::editor::multiline(cx.ui, m));
	if cx.ui.has_class(el, "on") == on {
		return false;
	}
	cx.ui.toggle_class(el, "on", on);
	true
}

/// Keeps the composer's place in an empty chat ([`Composer::fresh`]) as a
/// `div.sf-deco.sf-slot` closing the welcome card ([`opening`]): `.open`
/// while fresh, as tall as the dock with room around it (the chat sheet's,
/// by the host's `--tv-dock-h`), where the host seats the dock
/// ([`View::slot`]). Once something is said it closes (the sheet's
/// transition) and stays, empty, with its card. True when the DOM changed.
pub(super) fn sync_slot(cx: &mut Cx<'_>) -> bool {
	let old = cx.st.composer.slot.filter(|&el| cx.ui.contains(el));
	let card = cx
		.st
		.composer
		.fresh
		.then(|| opening(cx.doc()).and_then(|opening| opening.welcome))
		.flatten()
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el);
	let Some(card) = card else {
		if let Some(el) = old {
			cx.ui.toggle_class(el, "open", false);
		}
		cx.st.composer.slot = old;
		return false;
	};
	let el = old.unwrap_or_else(|| {
		let el = cx.ui.create(Tag::Div);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-slot");
		cx.ui.set_attr(el, "aria-hidden", "true");
		el
	});
	let moved = cx.ui.children(card).last() != Some(&el);
	if moved {
		cx.ui.append(card, el);
	}
	cx.ui.toggle_class(el, "open", true);
	cx.st.composer.slot = Some(el);
	moved
}

/// Publishes where the welcome card's mark sits for the intro to land it
/// there (`omp-intro()` in `omp-chat-reader.css`), from the open slot's
/// middle (the horizon), in its own px: `--sf-mark-*` the card's first image's
/// middle (x right, y up) and width, `--sf-sky` the room from the horizon up
/// to the top of `main`'s host (the pane; `main` itself starts at the card
/// while the chat is empty). Read after layout, written only when they move
/// half a px; nothing while the chat is not fresh.
pub(super) fn fit_slot(cx: &mut Cx<'_>) {
	let Some(slot) = cx.st.composer.slot.filter(|_| cx.st.composer.fresh) else {
		return;
	};
	let logo = opening(cx.doc())
		.and_then(|opening| opening.welcome)
		.and_then(|card| find(cx.doc(), card, |n| n.kind() == Kind::Image))
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el);
	let Some(logo) = logo else {
		return;
	};
	let main = cx.st.regions[0];
	let host = cx.ui.parent(main).unwrap_or(main);
	let s = cx.ui.rect_now(slot).raw();
	let l = cx.ui.rect_now(logo).raw();
	let top = cx.ui.rect_now(host).raw().y;
	let laid = cx.ui.node(slot).layout().width;
	if laid <= 0.0 || s.w <= 0.0 {
		return;
	}
	// Rects are viewport px after transforms: undo a transform scaling the
	// pane, then the regions' zoom.
	let per_px = s.w / laid * cx.ui.node(slot).style().computed.zoom();
	let own = |px: f32| (px / per_px * 2.0).round() / 2.0;
	let (hx, hy) = (s.x + s.w / 2.0, s.y + s.h / 2.0);
	let mark = [own(l.x + l.w / 2.0 - hx), own(hy - (l.y + l.h / 2.0)), own(l.w), own(hy - top)];
	if cx.st.composer.mark == Some(mark) {
		return;
	}
	cx.st.composer.mark = Some(mark);
	let [x, y, w, sky] = mark;
	cx.ui
		.style(slot)
		.var("--sf-mark-x", Length::Px(x))
		.var("--sf-mark-y", Length::Px(y))
		.var("--sf-mark-w", Length::Px(w))
		.var("--sf-sky", Length::Px(sky));
}

/// Keeps the directory the program works in ([`Env::place`]) as a
/// `div.sf-deco.sf-place` in the dock's composer bar, before omp's facts
/// (`omp.composer.extras`, else at the bar's end): its icon, then the
/// label's leading directories (`span.sf-place-dir`, ellipsized first), the
/// `/` after them (`span.sf-place-sep`) and its last directory
/// (`span.sf-place-leaf`), the whole path in its tooltip; a click asks the
/// host to move the session elsewhere ([`Output::MoveSession`]). Nowhere
/// without a bar or a place, or while the bar leaves it out
/// ([`takes_chip`]). True when the DOM changed.
pub(super) fn sync_place(cx: &mut Cx<'_>) -> bool {
	let place = cx.env.place;
	let col =
		composer_node(cx.st, cx.doc()).filter(|_| !place.label.is_empty() && takes_chip(cx, "place"));
	let host = col.and_then(|_| bar_el(cx));
	let extras = col
		.and_then(|col| find(cx.doc(), col, |n| part::composer(n) == Some("extras")))
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el);
	let old = cx
		.st
		.composer
		.place
		.take()
		.filter(|(el, _)| cx.ui.contains(*el));
	let Some(host) = host else {
		let Some((el, _)) = old else {
			return false;
		};
		cx.ui.remove(el);
		return true;
	};
	let mut changed = false;
	let (el, mut drawn) = old.unwrap_or_else(|| {
		let el = cx.ui.create(Tag::Div);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-place");
		cx.ui.set_attr(el, "role", "button");
		cx.on(el, EventKind::Click, |st: &mut State, _, ev| {
			ev.stop();
			st.out.push(Output::MoveSession);
		});
		(el, Placed::default())
	});
	let before = extras.filter(|&e| cx.ui.parent(e) == Some(host));
	// The checkout chip follows the place chip ([`sync_tags`]).
	let tags = cx.st.composer.tags.as_ref().map(|&(t, _)| t);
	let kids = cx.ui.children(host);
	let placed = kids.iter().position(|&k| k == el).is_some_and(|i| {
		let next = kids.get(i + 1).copied();
		let next = if next.is_some() && next == tags {
			kids.get(i + 2).copied()
		} else {
			next
		};
		before.is_none() || next == before
	});
	if !placed {
		cx.ui.insert_before(host, el, before);
		changed = true;
	}
	if !drawn.holds(place) {
		draw_place(cx.ui, el, place);
		drawn.set(place);
		changed = true;
	}
	cx.st.composer.place = Some((el, drawn));
	changed
}

/// Fills place chip `el` with `place`: its icon, then, when the label has a
/// `/` before its last directory, `span.sf-place-dir` (the label before
/// that `/`, absent for a root's `/tmp`) and `span.sf-place-sep` (the `/`),
/// then `span.sf-place-leaf`; the path as the tooltip. The `/` stands apart
/// so that an ellipsized dir still reads as a path (`stencil/cra…/src`).
fn draw_place(ui: &mut stencil_ui::Document, el: NodeId, place: Place<'_>) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum PlacePart {
		Icon,
		Text(&'static str),
	}
	enum PlaceVal<'a> {
		Icon(Icon),
		Text(&'a str),
	}
	let label = place.label;
	let (dir, sep, leaf) = match label.trim_end_matches('/').rfind('/') {
		Some(i) => (&label[..i], "/", &label[i + 1..]),
		None => ("", "", label),
	};
	let mut rows = vec![(el, PlacePart::Icon, PlaceVal::Icon(place.icon))];
	for (class, text) in [("sf-place-dir", dir), ("sf-place-sep", sep), ("sf-place-leaf", leaf)] {
		if !text.is_empty() {
			rows.push((el, PlacePart::Text(class), PlaceVal::Text(text)));
		}
	}
	ui.reconcile_children(
		el,
		rows,
		|ui, parent, part, val| match (part, val) {
			(PlacePart::Icon, PlaceVal::Icon(icon)) => chips::append_icon(ui, parent, *icon),
			(PlacePart::Text(class), PlaceVal::Text(text)) => {
				let s = ui.create(Tag::Span);
				ui.add_class(s, class);
				ui.append_text(s, text);
				ui.append(parent, s);
				s
			},
			_ => unreachable!(),
		},
		|ui, row, _, val| match val {
			PlaceVal::Icon(icon) => chips::patch_icon_node(ui, row, *icon),
			PlaceVal::Text(text) => ui.set_text(row, text),
		},
	);
	ui.set_attr(el, "title", place.path.to_owned());
}

/// Keeps what the host knows of the program besides its directory
/// ([`Env::tags`]) as a `div.sf-deco.sf-tags` in the dock's composer bar,
/// right after the place chip (else where that would go, [`sync_place`]):
/// `span.sf-profile` naming the omp profile (omp's mark, then the name),
/// `span.sf-git` with the checkout (branch, counts, upstream distance), which
/// reviews its changes, and `span.sf-pull` (a link) with the branch's pull
/// request (`#123`, its title in the tooltip), which opens it
/// ([`Output::Open`]). The checkout and the pull request only while the bar
/// takes them ([`takes_chip`]). Nowhere without a bar or a tag. True when
/// the DOM changed.
pub(super) fn sync_tags(cx: &mut Cx<'_>) -> bool {
	let mut tags = cx.env.tags;
	if !takes_chip(cx, "git") {
		tags.git = None;
	}
	if !takes_chip(cx, "pull") {
		tags.pull = None;
	}
	let shown = !tags.profile.is_empty() || tags.pull.is_some() || tags.git.is_some();
	let col = composer_node(cx.st, cx.doc()).filter(|_| shown);
	let host = col.and_then(|_| bar_el(cx));
	let extras = col
		.and_then(|col| find(cx.doc(), col, |n| part::composer(n) == Some("extras")))
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el);
	let old = cx
		.st
		.composer
		.tags
		.take()
		.filter(|(el, _)| cx.ui.contains(*el));
	let Some(host) = host else {
		let Some((el, _)) = old else {
			return false;
		};
		cx.ui.remove(el);
		cx.st.composer.bar.refit();
		return true;
	};
	let mut changed = false;
	let (el, mut drawn) = old.unwrap_or_else(|| {
		let el = cx.ui.create(Tag::Div);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-tags");
		cx.on(el, EventKind::Click, |st: &mut State, ui, ev| {
			if ui.closest(ev.target, ".sf-git").is_some() {
				ev.stop();
				st.out.push(Output::ReviewChanges);
				return;
			}
			let Some(pull) = ui.closest(ev.target, ".sf-pull") else {
				return;
			};
			let Some(url) = ui.attr(pull, "data-href").and_then(|v| v.text()) else {
				return;
			};
			ev.stop();
			st.out
				.push(Output::Open { target: url.into_owned(), mods: ev.mods });
		});
		(el, Tagged::default())
	});
	// After the place chip when it is drawn, else before omp's facts.
	let place = cx
		.st
		.composer
		.place
		.as_ref()
		.map(|&(p, _)| p)
		.filter(|&p| cx.ui.parent(p) == Some(host));
	let kids = cx.ui.children(host);
	let before = match place {
		Some(p) => kids
			.iter()
			.position(|&k| k == p)
			.and_then(|i| kids.get(i + 1).copied())
			.filter(|&k| k != el),
		None => extras.filter(|&e| cx.ui.parent(e) == Some(host)),
	};
	let at = kids.iter().position(|&k| k == el);
	let placed = at.is_some_and(|i| match (place, before) {
		(Some(p), _) => i > 0 && kids[i - 1] == p,
		(None, Some(b)) => kids.get(i + 1) == Some(&b),
		(None, None) => i + 1 == kids.len(),
	});
	if !placed {
		cx.ui.insert_before(host, el, before);
		cx.st.composer.bar.refit();
		changed = true;
	}
	// What the chip says (the checkout's counts) keeps the bar's fit while
	// it holds.
	if !drawn.holds(tags) {
		draw_tags(cx.ui, el, tags);
		drawn.set(tags);
		cx.st.composer.bar.check();
		changed = true;
	}
	cx.st.composer.tags = Some((el, drawn));
	changed
}

/// Folds omp's notices (`main`'s `omp.notice.*` rows: a startup warning, an
/// update) into a `div.sf-deco.sf-notes` chip in the composer bar while a
/// compact host's chat is empty ([`Env::compact`], [`Composer::fresh`]),
/// right after omp's facts: the first notice's icon and, past one, their
/// count, their text its tooltip. A click shows them under the composer
/// (`.sf-notes-open` on `main`, `.on` on the chip) or folds them again.
/// Nowhere otherwise. True when the DOM changed.
pub(super) fn sync_notes(cx: &mut Cx<'_>) -> bool {
	let main = cx.st.regions[0];
	let notes = if cx.env.compact && cx.st.composer.fresh {
		notices(cx.doc())
	} else {
		Vec::new()
	};
	let host = (!notes.is_empty())
		.then(|| composer_node(cx.st, cx.doc()))
		.flatten()
		.and_then(|col| find(cx.doc(), col, |n| part::composer(n) == Some("extras")))
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el)
		.and_then(|extras| Some((cx.ui.parent(extras)?, extras)));
	let old = cx
		.st
		.composer
		.notes
		.take()
		.filter(|(el, _)| cx.ui.contains(*el));
	let Some((host, extras)) = host else {
		cx.ui.toggle_class(main, "sf-notes-open", false);
		let Some((el, _)) = old else {
			return false;
		};
		cx.ui.remove(el);
		return true;
	};
	let mut changed = false;
	let (el, drawn) = old.unwrap_or_else(|| {
		let el = cx.ui.create(Tag::Div);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-notes");
		cx.ui.set_attr(el, "role", "button");
		cx.ui.set_attr(el, "aria-expanded", "false");
		cx.on(el, EventKind::Click, move |st: &mut State, ui, ev| {
			ev.stop();
			let main = st.regions[0];
			let open = !ui.has_class(main, "sf-notes-open");
			ui.toggle_class(main, "sf-notes-open", open);
			ui.toggle_class(el, "on", open);
			ui.set_attr(el, "aria-expanded", if open { "true" } else { "false" });
		});
		(el, 0)
	});
	let kids = cx.ui.children(host);
	let after = kids.iter().position(|&k| k == extras);
	let placed = after.is_some_and(|i| kids.get(i + 1) == Some(&el));
	if !placed {
		let before = after
			.and_then(|i| kids.get(i + 1).copied())
			.filter(|&k| k != el);
		cx.ui.insert_before(host, el, before);
		changed = true;
	}
	let mut h = stencil_hash::hasher();
	notes.hash(&mut h);
	let hash = h.finish();
	if hash != drawn {
		draw_notes(cx.ui, el, &notes);
		changed = true;
	}
	cx.st.composer.notes = Some((el, hash));
	changed
}

/// Puts the logo of the vendor that makes the composer's model
/// ([`Icon::of_model`] of the model chip's name) in the chip, before its
/// name, as a `span.sf-deco.sf-provider` named by the model, in a compact
/// host ([`Env::compact`]), whose sheet shows it in place of omp's model
/// icon. Nowhere otherwise, or for a vendor without a logo. True when the
/// DOM changed.
pub(super) fn sync_provider(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	let found = cx
		.env
		.compact
		.then(|| composer_node(cx.st, doc))
		.flatten()
		.and_then(|col| find(doc, col, |n| part::composer(n) == Some("model")))
		.and_then(|chip| {
			let name = find(doc, chip, |n| n.kind() == Kind::Text)?;
			let model = text::plain(&Props(name.props()).spans_or_text());
			let logo = Icon::of_model(&model)?;
			let el = cx.st.nodes.get(chip.id())?.el;
			let before = cx.st.nodes.get(name.id())?.el;
			Some((el, before, logo, model))
		});
	let old = cx
		.st
		.composer
		.provider
		.take()
		.filter(|(el, _)| cx.ui.contains(*el));
	let Some((chip, before, logo, model)) = found.filter(|f| cx.ui.parent(f.1) == Some(f.0)) else {
		let Some((el, _)) = old else {
			return false;
		};
		cx.ui.remove(el);
		return true;
	};
	let mut changed = false;
	let (el, drawn) = old.map_or_else(
		|| {
			let el = cx.ui.create(Tag::Span);
			cx.ui.add_class(el, "sf-deco");
			cx.ui.add_class(el, "sf-provider");
			(el, None)
		},
		|(el, logo)| (el, Some(logo)),
	);
	let kids = cx.ui.children(chip);
	let placed = kids
		.iter()
		.position(|&k| k == el)
		.is_some_and(|i| kids.get(i + 1) == Some(&before));
	if !placed {
		cx.ui.insert_before(chip, el, Some(before));
		changed = true;
	}
	if drawn != Some(logo) {
		chips::set_icon(cx.ui, el, Some(logo));
		changed = true;
	}
	cx.ui.set_attr(el, "title", model);
	cx.st.composer.provider = Some((el, logo));
	changed
}

/// omp's notices in `doc`'s `main`, in order: each row's icon name and
/// tone (its first icon's) and its text.
fn notices(doc: &Document) -> Vec<(Option<String>, Option<String>, String)> {
	let Some(main) = doc.get("main") else {
		return Vec::new();
	};
	doc.children(main)
		.filter(|n| {
			Props(n.props())
				.str("role")
				.is_some_and(|r| r.starts_with("omp.notice."))
		})
		.map(|row| {
			let icon = doc.children(row).find(|k| k.kind() == Kind::Icon);
			let p = icon.map(|i| Props(i.props()));
			let text = doc
				.children(row)
				.filter(|k| k.kind() == Kind::Text)
				.map(|k| text::plain(&Props(k.props()).spans_or_text()))
				.collect::<Vec<_>>()
				.join(" ");
			(
				p.and_then(|p| p.str("name")).map(str::to_owned),
				p.and_then(Props::tone).map(str::to_owned),
				text,
			)
		})
		.collect()
}

/// Fills notices chip `el` with `notes` ([`sync_notes`]).
fn draw_notes(
	ui: &mut stencil_ui::Document,
	el: NodeId,
	notes: &[(Option<String>, Option<String>, String)],
) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum NotePart {
		Icon,
		Count,
	}
	enum NoteVal {
		Icon(Icon),
		Count(usize),
	}
	let Some((icon, tone, _)) = notes.first() else {
		ui.reconcile_children(
			el,
			std::iter::empty::<(NodeId, NotePart, NoteVal)>(),
			|_, _, _, _| unreachable!(),
			|_, _, _, _| {},
		);
		return;
	};
	let icon = icon
		.as_deref()
		.and_then(crate::icons::named)
		.unwrap_or(Icon::Info);
	let mut rows = vec![(el, NotePart::Icon, NoteVal::Icon(icon))];
	if notes.len() > 1 {
		rows.push((el, NotePart::Count, NoteVal::Count(notes.len())));
	}
	ui.reconcile_children(
		el,
		rows,
		|ui, parent, _, val| match val {
			NoteVal::Icon(icon) => chips::append_icon(ui, parent, *icon),
			NoteVal::Count(len) => {
				let n = ui.create(Tag::Span);
				ui.append_text(n, len.format_into(&mut std::fmt::NumBuffer::new()));
				ui.append(parent, n);
				n
			},
		},
		|ui, row, _, val| match val {
			NoteVal::Icon(icon) => chips::patch_icon_node(ui, row, *icon),
			NoteVal::Count(len) => ui.set_text(row, len.format_into(&mut std::fmt::NumBuffer::new())),
		},
	);
	match tone {
		Some(tone) => ui.set_attr(el, "data-tone", tone.clone()),
		None => ui.remove_attr(el, "data-tone"),
	}
	let text: Vec<&str> = notes.iter().map(|(_, _, t)| t.as_str()).collect();
	ui.set_attr(el, "title", text.join("\n"));
	ui.set_attr(el, "aria-label", tr!("view_composer.notices", count = notes.len()));
}

/// Whether the dock composer's bar shows the host's chip `chip` (`place`,
/// `git`, `pull`): one its `hostChips` names, or every one while it names
/// none (a program from before them).
fn takes_chip(cx: &Cx<'_>, chip: &str) -> bool {
	composer_bar(cx.st, cx.doc()).is_none_or(|bar| {
		let props = Props(bar.props());
		props.get("hostChips").is_none()
			|| props
				.arr("hostChips")
				.iter()
				.any(|v| v.as_str() == Some(chip))
	})
}

/// Fills tags chip `el` with `tags` ([`sync_tags`]).
fn draw_tags(ui: &mut stencil_ui::Document, el: NodeId, tags: Tags<'_>) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum TagPart {
		Profile,
		Git,
		Pull,
	}
	enum TagVal<'a> {
		Profile(&'a str),
		Git(&'a Checkout),
		Pull(Pull<'a>),
	}
	let mut rows = Vec::new();
	if !tags.profile.is_empty() {
		rows.push((el, TagPart::Profile, TagVal::Profile(tags.profile)));
	}
	if let Some(git) = tags.git {
		rows.push((el, TagPart::Git, TagVal::Git(git)));
	}
	if let Some(pull) = tags.pull {
		rows.push((el, TagPart::Pull, TagVal::Pull(pull)));
	}
	let patch_pull = |ui: &mut stencil_ui::Document, a: NodeId, pull: &Pull<'_>| {
		ui.set_attr(a, "data-href", pull.url.to_owned());
		let t = ui.children(a)[1];
		ui.set_text(t, &format!("#{}", pull.number));
		let title = if pull.title.is_empty() {
			tr!("view_composer.open_pull_request", number = pull.number)
		} else {
			format!("#{} {}", pull.number, pull.title)
		};
		ui.set_attr(a, "aria-label", tr!("view_composer.pull_request", number = pull.number));
		ui.set_attr(a, "title", title);
	};
	ui.reconcile_children(
		el,
		rows,
		|ui, parent, _, val| match val {
			TagVal::Profile(profile) => {
				let s = ui.create(Tag::Span);
				ui.add_class(s, "sf-profile");
				chips::append_icon(ui, s, Icon::PiMark);
				let t = ui.create(Tag::Span);
				ui.append_text(t, profile);
				ui.append(s, t);
				ui.set_attr(s, "title", tr!("view_composer.profile_named", name = *profile));
				ui.append(parent, s);
				s
			},
			TagVal::Git(git) => {
				let s = ui.create(Tag::Span);
				ui.add_class(s, "sf-git");
				ui.append(parent, s);
				draw_git(ui, s, git);
				s
			},
			TagVal::Pull(pull) => {
				let a = ui.create(Tag::Span);
				ui.add_class(a, "sf-pull");
				ui.set_attr(a, "role", "link");
				chips::append_icon(ui, a, Icon::Merge);
				let t = ui.create(Tag::Span);
				ui.append(a, t);
				patch_pull(ui, a, pull);
				ui.append(parent, a);
				a
			},
		},
		|ui, row, _, val| match val {
			TagVal::Profile(profile) => {
				let t = ui.children(row)[1];
				ui.set_text(t, profile);
				ui.set_attr(row, "title", tr!("view_composer.profile_named", name = *profile));
			},
			TagVal::Git(git) => draw_git(ui, row, git),
			TagVal::Pull(pull) => patch_pull(ui, row, pull),
		},
	);
}

/// Fills tags chip `el` (`span.sf-git`) with the checkout ([`Tags::git`]): the
/// branch icon (a commit when `HEAD` is detached), `span.sf-git-br` with the
/// branch — or its short commit, dim (`.det`) — then `span.sf-git-c` counts
/// (`n.bad`, `n.mod`, `n.stg`, `n.new`) and the upstream distance
/// (`ab.up`, `ab.dn`), each hidden at 0. The whole story is the tooltip.
fn draw_git(ui: &mut stencil_ui::Document, s: NodeId, git: &Checkout) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum GitPart {
		Icon,
		Branch,
		Count(&'static str, &'static str),
	}
	enum GitVal {
		Icon(Icon),
		Branch(String, bool),
		Count(&'static str, &'static str, u32),
	}
	let lead = if git.branch.is_some() {
		Icon::Branch
	} else {
		Icon::Commit
	};
	let name = match (&git.branch, &git.commit) {
		(Some(branch), _) => branch.clone(),
		(None, Some(commit)) => commit.chars().take(7).collect(),
		(None, None) => String::from("HEAD"),
	};
	let mut rows = vec![
		(s, GitPart::Icon, GitVal::Icon(lead)),
		(s, GitPart::Branch, GitVal::Branch(name, git.branch.is_none())),
	];
	for (part, kind, n) in [
		("n", "bad", git.conflicted),
		("n", "mod", git.modified),
		("n", "stg", git.staged),
		("n", "new", git.untracked),
		("ab", "up", git.ahead),
		("ab", "dn", git.behind),
	] {
		rows.push((s, GitPart::Count(part, kind), GitVal::Count(part, kind, n)));
	}
	ui.reconcile_children(
		s,
		rows,
		|ui, parent, _, val| match val {
			GitVal::Icon(icon) => chips::append_icon(ui, parent, *icon),
			GitVal::Branch(name, detached) => {
				let br = ui.create(Tag::Span);
				ui.add_class(br, "sf-git-br");
				ui.append_text(br, name);
				ui.toggle_class(br, "det", *detached);
				ui.append(parent, br);
				br
			},
			GitVal::Count(part, kind, n) => {
				let c = ui.create(Tag::Span);
				ui.add_class(c, "sf-git-c");
				ui.add_class(c, part);
				ui.add_class(c, kind);
				ui.append_text(c, &n.to_string());
				if *n == 0 {
					ui.set_attr(c, "hidden", true);
				}
				ui.append(parent, c);
				c
			},
		},
		|ui, row, _, val| match val {
			GitVal::Icon(icon) => chips::patch_icon_node(ui, row, *icon),
			GitVal::Branch(name, detached) => {
				ui.set_text(row, name);
				ui.toggle_class(row, "det", *detached);
			},
			GitVal::Count(_, _, n) => {
				ui.set_text(row, &n.to_string());
				if *n == 0 {
					ui.set_attr(row, "hidden", true);
				} else {
					ui.remove_attr(row, "hidden");
				}
			},
		},
	);
	ui.set_attr(s, "title", git.describe());
}

/// Keeps the composer bar's model and effort chips, as last drawn, in an
/// open ask (a composer that [`part::asks`], which takes the draft's place and
/// its bar with it) as a read-only `div.sf-deco.sf-ask-bar` in the ask's
/// footer (its [`part::ask_actions`] row, before the spacer that pushes the
/// answer actions to the end, else first), so it takes no height from the
/// question: `span.sf-ask-model` (the model's icon and name) and
/// `span.sf-ask-effort` (the level's glyph and label). Gone once the
/// composer returns. True when the DOM changed.
pub(super) fn sync_ask_bar(cx: &mut Cx<'_>) -> bool {
	let doc = cx.doc();
	if let Some(bar) = composer_bar(cx.st, doc)
		&& cx.st.composer.bar_chips.0 != Some(doc.subtree_epoch(bar))
	{
		let chips = bar_chips(cx.st, doc, bar);
		cx.st.composer.bar_chips = (Some(doc.subtree_epoch(bar)), chips);
	}
	let chips = &cx.st.composer.bar_chips.1;
	let shows = !chips.model.is_empty() || !chips.level.is_empty() || !chips.effort.is_empty();
	let actions = composer_node(cx.st, doc)
		.filter(|col| shows && part::asks(col))
		.and_then(|col| doc.children(col).filter(|n| part::ask_actions(n)).last());
	let host = actions.and_then(|n| cx.st.nodes.get(n.id())).map(|m| m.el);
	let spacer = actions
		.and_then(|n| doc.children(n).find(|k| k.kind() == Kind::Spacer))
		.and_then(|k| cx.st.nodes.get(k.id()))
		.map(|m| m.el);
	let old = cx
		.st
		.composer
		.ask_bar
		.take()
		.filter(|b| cx.ui.contains(b.el));
	let Some(host) = host else {
		let Some(old) = old else {
			return false;
		};
		cx.ui.remove(old.el);
		return true;
	};
	let mut changed = false;
	let mut drawn = old.unwrap_or_else(|| {
		let el = cx.ui.create(Tag::Div);
		cx.ui.add_class(el, "sf-deco");
		cx.ui.add_class(el, "sf-ask-bar");
		AskBar { el, shown: BarChips::default(), glyph: kinds::effort::Glyph::default() }
	});
	let before = spacer
		.filter(|&s| cx.ui.parent(s) == Some(host))
		.or_else(|| cx.ui.children(host).first().copied());
	let kids = cx.ui.children(host);
	let placed = kids
		.iter()
		.position(|&k| k == drawn.el)
		.is_some_and(|i| before.is_none_or(|b| b == drawn.el || kids.get(i + 1) == Some(&b)));
	if !placed {
		cx.ui
			.insert_before(host, drawn.el, before.filter(|&b| b != drawn.el));
		changed = true;
	}
	if drawn.shown != cx.st.composer.bar_chips.1 {
		draw_ask_bar(cx.ui, drawn.el, &cx.st.composer.bar_chips.1, &mut drawn.glyph);
		drawn.shown = cx.st.composer.bar_chips.1.clone();
		changed = true;
	}
	cx.st.composer.ask_bar = Some(drawn);
	changed
}

/// The model and effort chips of composer bar `bar`.
fn bar_chips(st: &State, doc: &Document, bar: &Node) -> BarChips {
	let mut out = BarChips::default();
	for n in doc.children(bar) {
		match part::composer(n) {
			Some("model") => {
				out.icon.clear();
				if let Some(name) = doc
					.children(n)
					.find(|k| k.kind() == Kind::Icon)
					.and_then(|k| Props(k.props()).str("name"))
				{
					out.icon.push_str(name);
				}
				out.model = copy_text(doc, n).replace('\n', " ");
			},
			Some("effort") => out.effort = copy_text(doc, n).replace('\n', " "),
			_ => {},
		}
	}
	out.level = kinds::effort::session(st, doc).map_or_default(|session| session.level);
	out
}

/// Fills ask bar `el` with `shown` (see [`sync_ask_bar`]), its effort glyph
/// drawn anew into `glyph`, still.
fn draw_ask_bar(
	ui: &mut stencil_ui::Document,
	el: NodeId,
	shown: &BarChips,
	glyph: &mut kinds::effort::Glyph,
) {
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum AskPart {
		Model,
		Effort,
	}
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum ModelPart {
		Icon,
		Name,
	}
	#[derive(Clone, Copy, PartialEq, Eq, Hash)]
	enum EffortPart {
		Glyph,
		Label,
	}
	let glyph_cell = RefCell::new(glyph);
	let reconcile_model = |ui: &mut stencil_ui::Document, model: NodeId| {
		let mut m_rows = Vec::new();
		if let Some(icon) = crate::icons::named(&shown.icon) {
			m_rows.push((model, ModelPart::Icon, Some(icon)));
		}
		m_rows.push((model, ModelPart::Name, None));
		ui.reconcile_children(
			model,
			m_rows,
			|ui, parent, part, icon| match part {
				ModelPart::Icon => chips::append_icon(ui, parent, icon.expect("icon")),
				ModelPart::Name => {
					let name = ui.create(Tag::Span);
					ui.append_text(name, &shown.model);
					ui.append(parent, name);
					name
				},
			},
			|ui, row, part, icon| match part {
				ModelPart::Icon => chips::patch_icon_node(ui, row, icon.expect("icon")),
				ModelPart::Name => ui.set_text(row, &shown.model),
			},
		);
	};
	let reconcile_effort = |ui: &mut stencil_ui::Document, effort: NodeId| {
		let mut e_rows = Vec::new();
		if !shown.level.is_empty() {
			e_rows.push((effort, EffortPart::Glyph, ()));
		}
		if !shown.effort.is_empty() {
			e_rows.push((effort, EffortPart::Label, ()));
		}
		ui.reconcile_children(
			effort,
			e_rows,
			|ui, parent, part, _| match part {
				EffortPart::Glyph => {
					let g = ui.create(Tag::Span);
					ui.add_class(g, "sf-effort");
					let mut glyph = glyph_cell.borrow_mut();
					**glyph = kinds::effort::Glyph::default();
					kinds::effort::paint(ui, g, &mut glyph, &shown.level, true);
					ui.append(parent, g);
					g
				},
				EffortPart::Label => {
					let label = ui.create(Tag::Span);
					ui.append_text(label, &shown.effort);
					ui.append(parent, label);
					label
				},
			},
			|ui, row, part, _| match part {
				EffortPart::Glyph => {
					kinds::effort::paint(ui, row, *glyph_cell.borrow_mut(), &shown.level, true);
				},
				EffortPart::Label => ui.set_text(row, &shown.effort),
			},
		);
	};
	let mut rows = Vec::new();
	if !shown.model.is_empty() {
		rows.push((el, AskPart::Model, ()));
	}
	if !shown.level.is_empty() || !shown.effort.is_empty() {
		rows.push((el, AskPart::Effort, ()));
	}
	ui.reconcile_children(
		el,
		rows,
		|ui, parent, part, _| match part {
			AskPart::Model => {
				let model = ui.create(Tag::Span);
				ui.add_class(model, "sf-ask-model");
				ui.append(parent, model);
				reconcile_model(ui, model);
				model
			},
			AskPart::Effort => {
				let effort = ui.create(Tag::Span);
				ui.add_class(effort, "sf-ask-effort");
				ui.append(parent, effort);
				reconcile_effort(ui, effort);
				effort
			},
		},
		|ui, row, part, _| match part {
			AskPart::Model => reconcile_model(ui, row),
			AskPart::Effort => reconcile_effort(ui, row),
		},
	);
	ui.set_attr(el, "title", tr!("view_composer.model_and_thinking_effort_change_them"));
}

/// The drawn element of the composer's bar ([`composer_bar`]).
fn bar_el(cx: &Cx<'_>) -> Option<NodeId> {
	composer_bar(cx.st, cx.doc())
		.and_then(|n| cx.st.nodes.get(n.id()))
		.map(|m| m.el)
}

/// The result symbol for a title without its own glyph.
fn outcome_icon(turn: Option<CaptionState>) -> Option<Icon> {
	match turn {
		Some(CaptionState::Finished) => Some(Icon::Check),
		Some(CaptionState::Failed) => Some(Icon::X),
		_ => None,
	}
}

/// Fills the title and draft without moving a ported status column.
fn draw_caption(
	ui: &mut stencil_ui::Document,
	el: NodeId,
	name: &str,
	glyph: &str,
	fallback: Option<Icon>,
	draft: &str,
) {
	for i in (0..ui.children(el).len()).rev() {
		let part = ui.children(el)[i];
		if ui.has_class(part, "sf-caption-name") || ui.has_class(part, "sf-caption-draft") {
			ui.remove(part);
		}
	}
	ui.toggle_class(el, "sf-drafted", !draft.is_empty());
	if !name.is_empty() {
		let n = ui.create(Tag::Span);
		ui.add_class(n, "sf-caption-name");
		if !glyph.is_empty() || fallback.is_some() {
			let icon = ui.create(Tag::Span);
			ui.add_class(icon, "sf-caption-icon");
			ui.set_attr(icon, "aria-hidden", "true");
			if let Some(fallback) = fallback {
				chips::append_icon(ui, icon, fallback);
			} else {
				ui.add_class(icon, "sf-caption-glyph");
				let text = ui.create(Tag::Span);
				ui.append_text(text, glyph);
				ui.append(icon, text);
			}
			ui.append(n, icon);
		}
		let text = ui.create(Tag::Span);
		ui.add_class(text, "sf-caption-title");
		ui.append_text(text, name);
		ui.append(n, text);
		ui.append(el, n);
	}
	let title = if glyph.is_empty() {
		Cow::Borrowed(name)
	} else {
		Cow::Owned(format!("{glyph} {name}"))
	};
	let title = if draft.is_empty() {
		title
	} else {
		let d = ui.create(Tag::Span);
		ui.add_class(d, "sf-caption-draft");
		chips::append_icon(ui, d, Icon::Pen);
		let t = ui.create(Tag::Span);
		ui.append_text(t, draft);
		ui.append(d, t);
		ui.append(el, d);
		if name.is_empty() {
			Cow::Owned(tr!("view_composer.draft_text", draft = draft))
		} else {
			Cow::Owned(format!("{title}\nDraft: {draft}"))
		}
	};
	ui.set_attr(el, "title", title.into_owned());
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};

	use super::total;
	use crate::props::Props;

	fn of(props: &Value) -> Option<String> {
		total(Props(props.as_object().expect("an object")))
	}

	#[test]
	fn a_phone_shows_one_total_and_stars_paid_spend_mixed_with_a_subscription() {
		let spend = |paid: f64, subscription: f64| json!({"spend": {"paid": paid, "subscription": subscription}});
		assert_eq!(of(&spend(5.62, 0.0)).as_deref(), Some("$5.62"));
		assert_eq!(of(&spend(1.2, 0.3)).as_deref(), Some("$1.20*"));
		assert_eq!(of(&spend(0.0, 1.5)).as_deref(), Some("S1.50"));
		assert_eq!(of(&spend(0.0, 0.0)), None, "nothing billed: omp's text stays");
		assert_eq!(of(&json!({"text": "$0.42"})), None, "an omp without amounts: its text stays");
	}
}
