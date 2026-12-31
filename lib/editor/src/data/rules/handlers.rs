//! The rules view's event handlers and edits.
//!
//! | Keys | Does |
//! |---|---|
//! | ↑ ↓, Home End | move the selection |
//! | ⏎ | edit the pattern inline (⏎ commits, Esc cancels) |
//! | ⌘⏎ | a new rule after the selection |
//! | ⌥⏎ | edit the comment above the rule |
//! | ⌘↑ ⌘↓ | move the rule |
//! | ⌫ | delete the rule |
//! | ⌘. | apply the lint's fix |
//! | ⌘F | filter the rules |
//! | ⌘L | check a path |
//! | ⇧F10, the menu key | the context menu |

use std::{rc::Rc, sync::Arc};

use stencil_code::CodePolicy;
use stencil_data::{
	Splice,
	rules::{RuleOp, State},
};
use stencil_i18n::tr;
use stencil_textbuf::{ChangeSet, EditKind, Selections, Transaction};
use stencil_ui::{Document, Event, EventKind, Key, NodeId, PointerButton, Tag};

use super::{Edit, RulesView, model::Row};
use crate::{
	GitOp,
	data::{popup_row, replace_children},
	host::{EditorAction, FileHandle, PopupItem, apply_edit, open_popup, with_state},
};

/// The elements handlers are wired to.
pub(super) struct Nodes {
	pub root:     NodeId,
	pub list:     NodeId,
	pub check_in: NodeId,
	pub verdict:  NodeId,
	pub find_in:  NodeId,
	pub add_in:   NodeId,
	pub foot:     NodeId,
	pub pane:     NodeId,
}

/// Re-borrows the rules view mounted at `root`.
fn with<R>(
	doc: &mut Document,
	root: NodeId,
	f: impl FnOnce(&mut Document, &mut RulesView) -> R,
) -> Option<R> {
	with_state(doc, root, f)
}

/// Wires the view's listeners (rows delegate to the list, chips to their
/// pane).
pub(super) fn wire(doc: &mut Document, n: &Nodes) {
	let root = n.root;
	doc.on(n.root, EventKind::KeyDown, move |doc, ev| keydown(doc, root, ev));
	doc.on(n.list, EventKind::PointerDown, move |doc, ev| press(doc, root, ev));
	doc.on(n.list, EventKind::Click, move |doc, ev| click(doc, root, ev));
	doc.on(n.list, EventKind::DblClick, move |doc, ev| {
		if ev.button == PointerButton::Primary && part(doc, ev.target).1.is_none() {
			act(doc, root, Act::Edit);
		}
	});
	doc.on(n.check_in, EventKind::Input, move |doc, _| check(doc, root));
	doc.on(n.check_in, EventKind::KeyDown, move |doc, ev| {
		ev.stop();
		if ev.key == Some(Key::Escape) || ev.key == Some(Key::Down) {
			ev.prevent();
			doc.focus(root);
		}
	});
	doc.on(n.verdict, EventKind::Click, move |doc, _| decider(doc, root));
	doc.on(n.find_in, EventKind::Input, move |doc, _| filtered(doc, root));
	doc.on(n.find_in, EventKind::KeyDown, move |doc, ev| {
		ev.stop();
		if matches!(ev.key, Some(Key::Escape | Key::Enter | Key::Down)) {
			ev.prevent();
			let close = ev.key == Some(Key::Escape);
			with(doc, root, |doc, r| {
				if close {
					doc.set_input_value(r.find_in, "");
					doc.set_attr(r.find, "hidden", true);
					if !r.query.is_empty() {
						r.query.clear();
						r.render_rows(doc);
					}
				}
				doc.focus(r.root);
			});
		}
	});
	doc.on(n.add_in, EventKind::KeyDown, move |doc, ev| {
		ev.stop();
		match ev.key {
			Some(Key::Enter) => {
				ev.prevent();
				let line = doc.input_value(ev.current).trim_end().to_owned();
				if line.is_empty() {
					return;
				}
				let end = with(doc, root, |_, r| r.rules.as_ref().map(|x| x.rules.len()))
					.flatten()
					.unwrap_or(0);
				if apply(doc, root, &Op::Insert { index: end, line }, Some(end)) {
					doc.set_input_value(ev.current, "");
				}
			},
			Some(Key::Escape) => {
				ev.prevent();
				with(doc, root, |doc, r| {
					doc.set_input_value(r.add_in, "");
					doc.focus(r.root);
				});
			},
			_ => {},
		}
	});
	doc.on(n.foot, EventKind::Click, move |doc, ev| foot_click(doc, root, ev));
	doc.on(n.pane, EventKind::Click, move |doc, ev| pane_click(doc, root, ev));
}

/// A rules edit, owned (paths resolve against the text it applies to).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Op {
	Insert {
		index: usize,
		line:  String,
	},
	AddSection {
		title: Option<String>,
		lines: Vec<String>,
	},
	Remove(usize),
	Move {
		rule:  usize,
		index: usize,
	},
	SetPattern {
		rule:    usize,
		pattern: String,
	},
	SetAttr {
		rule:  usize,
		name:  String,
		state: Option<State>,
	},
	Comment {
		rule: usize,
		text: Option<String>,
	},
	/// A lint's fix: its replacement for the bytes at fault.
	Splice(Splice),
}

/// Applies `op` to the file's text as one undoable edit, selecting rule
/// `select` once it shows; an error shows under the list. True when the
/// text changed.
pub(super) fn apply(doc: &mut Document, root: NodeId, op: &Op, select: Option<usize>) -> bool {
	let file_root = doc.closest(root, ".ed");
	let source = file_root.and_then(|fr| {
		FileHandle::from_root(fr)
			.with(doc, |_, _, text_doc| {
				text_doc.map(|d| {
					(d.text.text(0..d.text.len()).into_owned(), d.text.len(), d.meta.read_only.clone())
				})
			})
			.flatten()
	});
	let (len, splices) = {
		let Some((text, len, read_only)) = source.or_else(|| {
			with(doc, root, |_, r| {
				let ro = r
					.read_only
					.then(|| tr!("data_outline.read_only").into_owned());
				(r.text.clone(), r.text.len(), ro)
			})
		}) else {
			return false;
		};
		let Some(out) = with(doc, root, |doc, r| {
			if let Some(reason) = read_only {
				r.set_status(doc, Some(&reason));
				return None;
			}
			let rules = stencil_data::rules::parse(&text, r.flavor);
			let result = match op {
				Op::Insert { index, line } => {
					stencil_data::rules::edit(&rules, &text, &RuleOp::Insert { index: *index, line })
				},
				Op::AddSection { title, lines } => {
					let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
					stencil_data::rules::edit(&rules, &text, &RuleOp::AddSection {
						title: title.as_deref(),
						lines: &lines,
					})
				},
				Op::Remove(rule) => {
					stencil_data::rules::edit(&rules, &text, &RuleOp::Remove { rule: *rule })
				},
				Op::Move { rule, index } => stencil_data::rules::edit(&rules, &text, &RuleOp::Move {
					rule:  *rule,
					index: *index,
				}),
				Op::SetPattern { rule, pattern } => {
					stencil_data::rules::edit(&rules, &text, &RuleOp::SetPattern {
						rule: *rule,
						pattern,
					})
				},
				Op::SetAttr { rule, name, state } => {
					stencil_data::rules::edit(&rules, &text, &RuleOp::SetAttr {
						rule: *rule,
						name,
						state: state.clone(),
					})
				},
				Op::Comment { rule, text: comment } => {
					stencil_data::rules::edit(&rules, &text, &RuleOp::Comment {
						rule: *rule,
						text: comment.as_deref(),
					})
				},
				Op::Splice(s) => Ok(vec![s.clone()]),
			};
			match result {
				Err(e) => {
					tracing::debug!(error = %e, "rules edit refused");
					r.set_status(doc, Some(&e.to_string()));
					None
				},
				Ok(splices) => {
					r.set_status(doc, None);
					r.pending = select;
					Some((len, splices))
				},
			}
		})
		.flatten() else {
			return false;
		};
		out
	};
	if splices.is_empty() {
		return false;
	}
	let edits = splices
		.into_iter()
		.map(|s| (s.range, Arc::<str>::from(s.text)));
	let Ok(changes) = ChangeSet::from_edits(len, edits) else {
		tracing::warn!("rules splices out of order");
		return false;
	};
	tracing::debug!(?op, "rules edit");
	if let Some(fr) = file_root
		&& FileHandle::from_root(fr).view(doc).is_some()
	{
		apply_edit(doc, fr, changes, EditKind::Other);
	} else {
		let before = Selections::caret(0);
		let after = before.mapped(&changes);
		doc.emit(
			root,
			EditorAction::Edited(Transaction {
				changes,
				before,
				after,
				kind: EditKind::Other,
				at_ms: doc.now,
			}),
		);
		doc.emit(root, EditorAction::SelectionSynced);
	}
	true
}

/// What a key or menu item does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
	Step(isize),
	First,
	Last,
	Edit,
	Insert,
	Comment,
	MoveBy(isize),
	Delete,
	Fix,
	Find,
	Check,
	Copy,
	Menu,
}

/// Keys on the rows (see the module docs).
fn keydown(doc: &mut Document, root: NodeId, ev: &mut Event) {
	if ev.target != ev.current {
		return;
	}
	let Some(press) = ev.key_press() else {
		return;
	};
	let host = doc.closest(root, ".ed").unwrap_or(root);
	if doc
		.context::<CodePolicy>(root)
		.is_some_and(|p| p.keeps.as_ref().is_some_and(|f| f(doc, host, &press)))
	{
		return;
	}
	let m = press.mods;
	let a = match press.key.lowercase() {
		Key::Up if m.primary => Act::MoveBy(-1),
		Key::Down if m.primary => Act::MoveBy(1),
		Key::Up => Act::Step(-1),
		Key::Down => Act::Step(1),
		Key::Home => Act::First,
		Key::End => Act::Last,
		Key::Enter if m.primary => Act::Insert,
		Key::Enter if m.alt => Act::Comment,
		Key::Enter => Act::Edit,
		Key::Backspace | Key::Delete if !m.primary => Act::Delete,
		Key::Char('.') if m.primary => Act::Fix,
		Key::Char('f') if m.primary && !m.shift => Act::Find,
		Key::Char('l') if m.primary && !m.shift => Act::Check,
		Key::Char('c') if m.primary && !m.shift => Act::Copy,
		Key::F(10) if m.shift => Act::Menu,
		Key::Other(stencil_ui::Code::ContextMenu) => Act::Menu,
		_ => return,
	};
	ev.prevent();
	ev.stop();
	act(doc, root, a);
}

/// Carries out `a` on the selection.
fn act(doc: &mut Document, root: NodeId, a: Act) {
	let op = with(doc, root, |doc, r| {
		let order: Vec<usize> = r
			.rows
			.iter()
			.filter_map(|row| {
				if let Row::Rule(i) = row {
					Some(*i)
				} else {
					None
				}
			})
			.collect();
		let at = r.sel.and_then(|s| order.iter().position(|&i| i == s));
		let n = r.rules.as_ref().map_or(0, |x| x.rules.len());
		let editable = !r.read_only;
		match a {
			Act::Step(by) => {
				let to = match at {
					Some(k) => order.get((k as isize + by).clamp(0, order.len() as isize - 1) as usize),
					None => order.first(),
				};
				r.select(doc, to.copied(), true);
				None
			},
			Act::First => {
				r.select(doc, order.first().copied(), true);
				None
			},
			Act::Last => {
				r.select(doc, order.last().copied(), true);
				None
			},
			Act::Edit if editable => {
				if let Some(s) = r.sel {
					begin(doc, r, Edit::Pattern(s));
				}
				None
			},
			Act::Insert if editable => {
				let at = r.sel.map_or(n, |s| s + 1);
				begin(doc, r, Edit::Insert(at));
				None
			},
			Act::Comment if editable => {
				if let Some(s) = r.sel {
					begin(doc, r, Edit::Comment(s));
				}
				None
			},
			Act::MoveBy(by) if editable => r.sel.and_then(|s| {
				let index = if by < 0 {
					s.checked_sub(1)?
				} else {
					(s + 1 < n).then_some(s + 2)?
				};
				let to = if by < 0 { s - 1 } else { s + 1 };
				Some((Op::Move { rule: s, index }, Some(to)))
			}),
			Act::Delete if editable => r
				.sel
				.map(|s| (Op::Remove(s), Some(s.min(n.saturating_sub(2))))),
			Act::Fix if editable => r.sel.and_then(|s| {
				let l = r.lints.iter().find(|l| l.rule == s && l.fix.is_some())?;
				let (text, _) = l.fix.clone()?;
				Some((Op::Splice(Splice { range: l.span.clone(), text }), Some(s)))
			}),
			Act::Find => {
				r.open_find(doc);
				None
			},
			Act::Check => {
				doc.focus(r.check_in);
				doc.select_input(r.check_in);
				None
			},
			Act::Copy => {
				if let Some(rule) = r.selected() {
					let text = r.text.get(rule.span.clone()).unwrap_or_default().to_owned();
					doc.copy(text);
				}
				None
			},
			Act::Menu => None,
			_ => None,
		}
	})
	.flatten();
	if a == Act::Menu {
		let at = with(doc, root, |doc, r| {
			let s = r.sel?;
			let el = r.row_els.iter().find(|(k, _)| *k == s)?.1;
			let rect = doc.rect(el).raw();
			Some((rect.x + 40.0, rect.y + rect.h, el))
		})
		.flatten();
		if let Some((x, y, el)) = at {
			menu(doc, root, x, y, el);
		}
		return;
	}
	let edited = op.is_some_and(|(op, select)| apply(doc, root, &op, select));
	if !edited {
		doc.emit(root, EditorAction::SelectionChanged);
	}
}

/// Starts the inline edit `edit`: an input on the rule's row (a new row
/// for an insert), or in the right pane for attribute values.
fn begin(doc: &mut Document, r: &mut RulesView, edit: Edit) {
	let Some(rules) = &r.rules else {
		return;
	};
	let root = r.root;
	let row_of = |i: usize| r.row_els.iter().find(|(k, _)| *k == i).map(|&(_, e)| e);
	let (host, initial, hint) = match &edit {
		Edit::Pattern(i) => {
			let Some(rule) = rules.rules.get(*i) else {
				return;
			};
			let Some(el) = row_of(*i) else { return };
			let p = doc
				.children(el)
				.iter()
				.copied()
				.find(|&c| doc.has_class(c, "ed-dr-p"))
				.unwrap_or(el);
			replace_children(doc, p, |_, _| {});
			doc.add_class(p, "editing");
			(
				p,
				r.text
					.get(rule.pattern_span.clone())
					.unwrap_or_default()
					.to_owned(),
				None,
			)
		},
		Edit::Insert(i) => {
			let row = doc.create(Tag::Div);
			doc.add_class(row, "ed-dr-row");
			doc.add_class(row, "new");
			let after = i.checked_sub(1).and_then(row_of);
			let next = after.and_then(|a| {
				let kids = doc.children(r.list);
				kids
					.iter()
					.position(|&c| c == a)
					.and_then(|p| kids.get(p + 1).copied())
			});
			doc.insert_before(r.list, row, next);
			let n = doc.create(Tag::Span);
			doc.add_class(n, "ed-dr-n");
			doc.append(row, n);
			let p = doc.create(Tag::Span);
			doc.add_class(p, "ed-dr-p");
			doc.append(row, p);
			doc.scroll_into_view(row, stencil_ui::ScrollBlock::Nearest);
			(p, String::new(), Some(tr!("data_rules.add_pattern").into_owned()))
		},
		Edit::Comment(i) => {
			let Some(rule) = rules.rules.get(*i) else {
				return;
			};
			let Some(el) = row_of(*i) else { return };
			let row = doc.create(Tag::Div);
			doc.add_class(row, "ed-dr-sec");
			doc.add_class(row, "new");
			doc.insert_before(r.list, row, Some(el));
			let m = doc.create(Tag::Span);
			doc.add_class(m, "m");
			doc.set_text(m, "#");
			doc.append(row, m);
			let t = doc.create(Tag::Span);
			doc.add_class(t, "t");
			doc.append(row, t);
			let first = rules.rules.iter().position(|x| x.section == rule.section) == Some(*i);
			let title = rule
				.section
				.filter(|_| first)
				.and_then(|s| rules.sections.get(s))
				.map(|s| s.title.clone());
			if let Some(prev) = doc
				.children(r.list)
				.iter()
				.copied()
				.take_while(|&c| c != row)
				.last()
				&& title.is_some()
				&& doc.has_class(prev, "ed-dr-sec")
			{
				doc.add_class(prev, "ed-off");
			}
			(t, title.unwrap_or_default(), Some(tr!("data_rules.comment").into_owned()))
		},
		Edit::AttrValue(i, name) => {
			let Some(rule) = rules.rules.get(*i) else {
				return;
			};
			let value = rule
				.attrs
				.iter()
				.find(|a| &a.name == name)
				.and_then(|a| match &a.state {
					State::Value(v) => Some(v.clone()),
					_ => None,
				});
			let host = attr_host(doc, r);
			(host, value.unwrap_or_default(), Some(format!("{name}=")))
		},
		Edit::AttrNew(_) => {
			let host = attr_host(doc, r);
			(host, String::new(), Some(tr!("data_rules.attr_placeholder").into_owned()))
		},
	};
	let input = doc.create(Tag::Input);
	doc.add_class(input, "ed-dr-in");
	doc.set_attr(input, "type", "text");
	doc.set_attr(input, "spellcheck", "false");
	doc.set_attr(input, "autocomplete", "off");
	if let Some(h) = hint {
		doc.set_attr(input, "placeholder", h);
	}
	doc.append(host, input);
	doc.set_input_value(input, &initial);
	doc.on(input, EventKind::KeyDown, move |doc, ev| {
		ev.stop();
		match ev.key {
			Some(Key::Enter) => {
				ev.prevent();
				commit(doc, root);
			},
			Some(Key::Escape) => {
				ev.prevent();
				cancel(doc, root);
			},
			Some(Key::Tab) => {
				ev.prevent();
				commit(doc, root);
			},
			_ => {},
		}
	});
	doc.on(input, EventKind::Blur, move |doc, _| {
		if with(doc, root, |_, r| r.editing.is_some()) == Some(true) {
			commit(doc, root);
		}
	});
	r.editing = Some((edit, input));
	doc.focus(input);
	doc.select_input(input);
}

/// The right pane's place for an attribute input (under the chips).
fn attr_host(doc: &mut Document, r: &RulesView) -> NodeId {
	let chips = find_class(doc, r.pane, "ed-dr-chips").unwrap_or(r.pane);
	let host = doc.create(Tag::Div);
	doc.add_class(host, "ed-dr-attr-in");
	doc.append(chips, host);
	host
}

/// The first element of class `class` under `root`.
fn find_class(doc: &Document, root: NodeId, class: &str) -> Option<NodeId> {
	let mut stack = vec![root];
	while let Some(n) = stack.pop() {
		if doc.has_class(n, class) {
			return Some(n);
		}
		stack.extend(doc.children(n).iter().rev().copied());
	}
	None
}

/// Drops the inline edit, showing the rows as they were.
fn cancel(doc: &mut Document, root: NodeId) {
	with(doc, root, |doc, r| {
		r.editing = None;
		r.render_rows(doc);
		r.render_pane(doc);
		doc.focus(r.root);
	});
}

/// Commits the inline edit.
fn commit(doc: &mut Document, root: NodeId) {
	let op = with(doc, root, |doc, r| {
		let (edit, input) = r.editing.take()?;
		let value = doc.input_value(input).to_owned();
		let rules = r.rules.as_ref();
		let op = match edit {
			Edit::Pattern(i) => {
				let old = rules
					.and_then(|x| x.rules.get(i))
					.and_then(|x| r.text.get(x.pattern_span.clone()));
				(old != Some(value.trim_end()) && !value.trim().is_empty())
					.then(|| (Op::SetPattern { rule: i, pattern: value.trim_end().to_owned() }, Some(i)))
			},
			Edit::Insert(i) => (!value.trim().is_empty())
				.then(|| (Op::Insert { index: i, line: value.trim_end().to_owned() }, Some(i))),
			Edit::Comment(i) => {
				let text = value.trim();
				Some((
					Op::Comment { rule: i, text: (!text.is_empty()).then(|| text.to_owned()) },
					Some(i),
				))
			},
			Edit::AttrValue(i, name) => (!value.is_empty()).then(|| {
				(Op::SetAttr { rule: i, name, state: Some(State::Value(value.clone())) }, Some(i))
			}),
			Edit::AttrNew(i) => parse_attr(&value)
				.map(|(name, state)| (Op::SetAttr { rule: i, name, state: Some(state) }, Some(i))),
		};
		r.render_rows(doc);
		r.render_pane(doc);
		doc.focus(r.root);
		op
	})
	.flatten();
	if let Some((op, select)) = op {
		apply(doc, root, &op, select);
	}
}

/// An attribute as typed: `name`, `-name`, `!name`, `name=value`.
pub(super) fn parse_attr(s: &str) -> Option<(String, State)> {
	let s = s.trim();
	let (name, state) = if let Some(n) = s.strip_prefix('-') {
		(n, State::Unset)
	} else if let Some(n) = s.strip_prefix('!') {
		(n, State::Unspecified)
	} else if let Some((n, v)) = s.split_once('=') {
		(n, State::Value(v.to_owned()))
	} else {
		(s, State::Set)
	};
	let ok = !name.is_empty() && !name.contains(char::is_whitespace) && !name.contains('=');
	ok.then(|| (name.to_owned(), state))
}

/// The row and action part under `target`: rule index, `data-act`, `data-n`.
fn part(doc: &Document, target: NodeId) -> (Option<usize>, Option<(String, usize)>) {
	let mut act = None;
	for el in doc.inclusive_ancestors(target) {
		if act.is_none()
			&& let Some(a) = doc
				.attr(el, "data-act")
				.and_then(|v| v.text().map(|t| t.into_owned()))
		{
			let n = match doc.attr(el, "data-n") {
				Some(stencil_ui::AttrValue::Num(n)) => *n as usize,
				_ => 0,
			};
			act = Some((a, n));
		}
		if let Some(stencil_ui::AttrValue::Num(n)) = doc.attr(el, "data-rule") {
			return (Some(*n as usize), act);
		}
	}
	(None, act)
}

/// A press on a row selects it; the secondary button opens the menu.
fn press(doc: &mut Document, root: NodeId, ev: &mut Event) {
	let menu_at = with(doc, root, |doc, r| {
		let (rule, _) = part(doc, ev.target);
		let rule = rule?;
		if r.editing.is_none() {
			doc.focus(r.root);
		}
		r.select(doc, Some(rule), false);
		(ev.button == PointerButton::Secondary).then(|| {
			ev.prevent();
			let el = r
				.row_els
				.iter()
				.find(|(k, _)| *k == rule)
				.map_or(ev.target, |&(_, e)| e);
			(ev.x, ev.y, el)
		})
	})
	.flatten();
	doc.emit(root, EditorAction::SelectionChanged);
	if let Some((x, y, el)) = menu_at {
		menu(doc, root, x, y, el);
	}
}

/// A click on a row's part: Untrack…, the fix.
fn click(doc: &mut Document, root: NodeId, ev: &Event) {
	let (rule, act_part) = part(doc, ev.target);
	let (Some(rule), Some((a, _))) = (rule, act_part) else {
		return;
	};
	match a.as_str() {
		"untrack" => {
			let tracked = with(doc, root, |_, r| {
				r.facts()
					.and_then(|f| f.rules.get(rule))
					.map(|f| f.tracked.clone())
			})
			.flatten()
			.unwrap_or_default();
			if !tracked.is_empty() {
				doc.emit(root, EditorAction::GitOp(GitOp::Untrack(tracked)));
			}
		},
		"fix" => act(doc, root, Act::Fix),
		_ => {},
	}
}

/// The check field changed: ask the host about the path.
fn check(doc: &mut Document, root: NodeId) {
	let Some(rel) = with(doc, root, |doc, r| {
		let rel = doc.input_value(r.check_in).trim().to_owned();
		if rel.is_empty() {
			r.verdict_v = None;
		}
		r.render_verdict(doc);
		if rel.is_empty() {
			r.render_pane(doc);
		}
		rel
	}) else {
		return;
	};
	if !rel.is_empty() {
		doc.emit(root, EditorAction::CheckPath(rel));
	}
}

/// The verdict's rule: select it here, or open its file beside.
fn decider(doc: &mut Document, root: NodeId) {
	let target = with(doc, root, |doc, r| {
		let d = r.verdict_v.as_ref().and_then(|v| v.ignore.clone())?;
		match (&d.source, &d.path) {
			(None, _) => {
				let i = r
					.rules
					.as_ref()
					.and_then(|x| x.rules.iter().position(|ru| ru.line == d.line));
				r.select(doc, i, true);
				doc.focus(r.root);
				None
			},
			(Some(_), Some(path)) => Some(path.clone()),
			(Some(_), None) => None,
		}
	})
	.flatten();
	if let Some(path) = target {
		doc.emit(root, EditorAction::OpenBeside {
			path: std::path::PathBuf::from(path),
			key:  Vec::new(),
		});
	}
	doc.emit(root, EditorAction::SelectionChanged);
}

/// The filter changed: the rows follow.
fn filtered(doc: &mut Document, root: NodeId) {
	with(doc, root, |doc, r| {
		r.query = doc.input_value(r.find_in).trim().to_lowercase();
		r.render_rows(doc);
	});
}

/// A suggestion chip, Add template…, or Track both.
fn foot_click(doc: &mut Document, root: NodeId, ev: &Event) {
	let (_, act_part) = part(doc, ev.target);
	let Some((a, n)) = act_part else {
		return;
	};
	match a.as_str() {
		"suggest" => {
			let pattern = with(doc, root, |_, r| {
				r.facts()
					.and_then(|f| f.untracked.get(n))
					.map(|s| s.pattern.clone())
			})
			.flatten();
			if let Some(p) = pattern {
				let end = with(doc, root, |_, r| r.rules.as_ref().map(|x| x.rules.len()))
					.flatten()
					.unwrap_or(0);
				apply(doc, root, &Op::AddSection { title: None, lines: vec![p] }, Some(end));
			}
		},
		"template" => {
			let items: Vec<PopupItem> = stencil_data::rules::templates()
				.iter()
				.map(|t| {
					let name = t.name;
					popup_row(name, move |doc| {
						let Some(t) = stencil_data::rules::templates()
							.iter()
							.find(|t| t.name == name)
						else {
							return;
						};
						let lines = super::model::template_lines(t)
							.into_iter()
							.map(str::to_owned)
							.collect();
						let end = with(doc, root, |_, r| r.rules.as_ref().map(|x| x.rules.len()))
							.flatten()
							.unwrap_or(0);
						apply(
							doc,
							root,
							&Op::AddSection { title: Some(name.to_owned()), lines },
							Some(end),
						);
					})
				})
				.collect();
			let rect = doc.rect(ev.target).raw();
			open_popup(doc, root, rect.x, rect.y + rect.h + 4.0, Some(ev.target), items);
		},
		"track" => {
			let patterns: Vec<String> = with(doc, root, |_, r| {
				r.facts()
					.map(|f| f.large.iter().map(|l| l.pattern.clone()).collect())
			})
			.flatten()
			.unwrap_or_default();
			for p in patterns {
				doc.emit(root, EditorAction::GitOp(GitOp::LfsTrack(p)));
			}
		},
		_ => {},
	}
}

/// A click in the right pane: a rules file, an attribute chip, the LFS
/// switch, the four attributes.
fn pane_click(doc: &mut Document, root: NodeId, ev: &Event) {
	let (rule_at, act_part) = part(doc, ev.target);
	let Some((a, n)) = act_part else {
		return;
	};
	let sel = with(doc, root, |_, r| r.sel).flatten();
	match a.as_str() {
		"source" => {
			let path = with(doc, root, |_, r| {
				r.facts
					.as_ref()
					.and_then(|f| f.sources.get(n))
					.map(|s| s.path.clone())
			})
			.flatten();
			if let Some(p) = path {
				doc.emit(root, EditorAction::OpenBeside {
					path: std::path::PathBuf::from(p),
					key:  Vec::new(),
				});
			}
		},
		"lfs" => {
			let pattern = with(doc, root, |_, r| {
				let rule = r.selected()?;
				Some((r.written(rule).to_owned(), stencil_data::rules::is_lfs(rule)))
			})
			.flatten();
			if let Some((p, on)) = pattern {
				let op = if on {
					GitOp::LfsUntrack(p)
				} else {
					GitOp::LfsTrack(p)
				};
				doc.emit(root, EditorAction::GitOp(op));
			}
		},
		"quad" => {
			with(doc, root, |doc, r| {
				r.show_quad = !r.show_quad;
				r.render_pane(doc);
			});
		},
		"attr-add" => {
			if let Some(s) = sel {
				with(doc, root, |doc, r| {
					if !r.read_only {
						begin(doc, r, Edit::AttrNew(s));
					}
				});
			}
		},
		"attr" => {
			let Some(rule) = rule_at.or(sel) else {
				return;
			};
			attr_menu(doc, root, rule, n, ev.target);
		},
		_ => {},
	}
}

/// The menu of attribute `k` of rule `rule`: set, unset, unspecified, a
/// value, remove.
fn attr_menu(doc: &mut Document, root: NodeId, rule: usize, k: usize, chip: NodeId) {
	let Some((name, state)) = with(doc, root, |_, r| {
		if r.read_only {
			return None;
		}
		r.rules
			.as_ref()?
			.rules
			.get(rule)?
			.attrs
			.get(k)
			.map(|a| (a.name.clone(), a.state.clone()))
	})
	.flatten() else {
		return;
	};
	let set = |label: std::borrow::Cow<'static, str>, to: Option<State>, on: bool, danger: bool| {
		let name = name.clone();
		PopupItem::Row {
			label: label.into_owned(),
			detail: None,
			keys: None,
			icon: None,
			checked: Some(on),
			radio: false,
			disabled: false,
			danger,
			on_click: Rc::new(move |doc| {
				apply(
					doc,
					root,
					&Op::SetAttr { rule, name: name.clone(), state: to.clone() },
					Some(rule),
				);
			}),
		}
	};
	let value_name = name.clone();
	let items = vec![
		set(tr!("data_rules.state_set_menu"), Some(State::Set), state == State::Set, false),
		set(tr!("data_rules.state_unset_menu"), Some(State::Unset), state == State::Unset, false),
		set(
			tr!("data_rules.state_unspecified_menu"),
			Some(State::Unspecified),
			state == State::Unspecified,
			false,
		),
		PopupItem::Row {
			label:    tr!("data_rules.state_value_menu").into_owned(),
			detail:   None,
			keys:     None,
			icon:     None,
			checked:  Some(matches!(state, State::Value(_))),
			radio:    false,
			disabled: false,
			danger:   false,
			on_click: Rc::new(move |doc| {
				// After the menu closes and hands focus back to the chip.
				let name = value_name.clone();
				doc.after_for(root, 0.0, move |doc| {
					with(doc, root, |doc, r| begin(doc, r, Edit::AttrValue(rule, name)));
				});
			}),
		},
		PopupItem::Separator,
		set(tr!("data_rules.attr_remove"), None, false, true),
	];
	let rect = doc.rect(chip).raw();
	open_popup(doc, root, rect.x, rect.y + rect.h + 4.0, Some(chip), items);
}

/// The context menu of the selected rule.
fn menu(doc: &mut Document, root: NodeId, x: f32, y: f32, invoker: NodeId) {
	let Some((editable, fix)) = with(doc, root, |_, r| {
		let fix = r
			.sel
			.is_some_and(|s| r.lints.iter().any(|l| l.rule == s && l.fix.is_some()));
		(!r.read_only, fix)
	}) else {
		return;
	};
	let item =
		|label: std::borrow::Cow<'static, str>, keys: &[&str], a: Act, danger: bool| PopupItem::Row {
			label: label.into_owned(),
			detail: None,
			keys: (!keys.is_empty()).then(|| stencil_kit::named_chord(keys)),
			icon: None,
			checked: None,
			radio: false,
			disabled: false,
			danger,
			on_click: Rc::new(move |doc| act(doc, root, a)),
		};
	let mut items = Vec::new();
	let keys = super::KeyClaims::get(doc, root).rules;
	if editable && fix {
		items.push(item(tr!("data_rules.menu_fix"), keys.fix_keys(), Act::Fix, false));
		items.push(PopupItem::Separator);
	}
	if editable {
		items.push(item(tr!("data_rules.menu_edit"), &["enter"], Act::Edit, false));
		items.push(item(tr!("data_rules.menu_insert"), keys.insert_keys(), Act::Insert, false));
		items.push(item(tr!("data_rules.menu_comment"), &["alt", "enter"], Act::Comment, false));
		items.push(item(tr!("data_rules.menu_move_up"), &["cmd", "up"], Act::MoveBy(-1), false));
		items.push(item(tr!("data_rules.menu_move_down"), &["cmd", "down"], Act::MoveBy(1), false));
		items.push(PopupItem::Separator);
	}
	items.push(item(tr!("data_rules.menu_copy"), &["cmd", "c"], Act::Copy, false));
	if editable {
		items.push(PopupItem::Separator);
		items.push(item(tr!("data_rules.menu_delete"), &["backspace"], Act::Delete, true));
	}
	open_popup(doc, root, x, y, Some(invoker), items);
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn typed_attributes_read_as_states() {
		assert_eq!(parse_attr("text"), Some(("text".into(), State::Set)));
		assert_eq!(parse_attr("-diff"), Some(("diff".into(), State::Unset)));
		assert_eq!(parse_attr("!eol"), Some(("eol".into(), State::Unspecified)));
		assert_eq!(parse_attr(" eol=lf "), Some(("eol".into(), State::Value("lf".into()))));
		assert_eq!(parse_attr("a b"), None);
		assert_eq!(parse_attr("=x"), None);
		assert_eq!(parse_attr(""), None);
	}
}
