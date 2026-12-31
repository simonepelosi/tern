//! The full-screen page a phone opens from the hold menu ([`crate::hold`]):
//! a code block, a tool's diff (always unified) or a tool's output, edge to
//! edge over the chat (`layer`), wrapped by default.
//!
//! Its head names the file (dim directory, strong name) over a meta line
//! (`+4 −2 · unified diff`, `rust · 42 lines`) beside a Wrap toggle; the
//! body numbers the lines (a diff's old number on a removed line, the new
//! one otherwise). A bar in the thumb zone offers Find, Run (a shell code
//! block the chat can run), Copy and, for a file, Open file. The phone's
//! Back (`‹ Chat` in the top bar, the left-edge swipe, Android's Back)
//! closes it ([`crate::View::page`], [`close`]).
//!
//! - **Find** swaps the bar for a find field over the keyboard: the lines
//!   holding the query (any case) tint, the current one stronger and scrolled
//!   to the middle, `2 of 5` beside ∧ ∨ (Enter steps on, a selection tick each)
//!   and Done, which brings the bar back.
//! - **Run** closes the page and presses the code block's own Run in the chat
//!   ([`crate::kinds::run`]): the run streams in under the block and its toast
//!   follows, as from the chat.
//! - A diff's `⋯ N unchanged lines` between hunks is a bar a finger can hit
//!   (44pt) when the diff names its file: a tap reads the file through the host
//!   ([`State::read_file`]) and puts the lines in its place (a light impact),
//!   numbered on. The file must still hold the diff's own lines where the diff
//!   puts them; one changed since says so on the bar and stays folded.
//!
//! DOM (in `layer`): `div.sf-page[role=dialog] > (div.sf-page-head >
//! (div.sf-page-titles > div.sf-page-title + div.sf-page-sub) +
//! button.sf-page-wrap[.on]) + div.sf-page-body[.wrap] >
//! (div.sf-pl[.add|.del|.more][.hit][.cur] > (span.sf-pl-g + span.sf-pl-m +
//! span.sf-pl-t) | button.sf-pl.gap > span.sf-pl-x)… +
//! div.sf-page-bar[.sf-off] > button.sf-page-btn… [+ div.sf-page-find >
//! (input.sf-page-q + span.sf-page-count + button.sf-page-step ×2 +
//! button.sf-page-done)]`.

use std::{
	cell::RefCell,
	fmt::Write as _,
	rc::{Rc, Weak},
};

use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_ui::{Document, EventKind, Key, Modifiers, NodeId, ScrollBlock, Tag};
use tern_icons::Icon;

use crate::{
	Haptic,
	kinds::{
		chips,
		diff::{Hunk, Op},
	},
	view::{Cx, Output, ReadId, State},
};

/// What a page shows.
#[derive(Clone, Debug)]
pub enum Content {
	/// Code: a fence's or a tool's source.
	Code {
		/// The file it is, or empty.
		title: String,
		/// Its language, or empty.
		lang:  String,
		/// The code.
		text:  String,
		/// The file to open, if any.
		href:  Option<String>,
		/// The Run button of the chat's code block it is, when the chat can
		/// run it ([`crate::kinds::run`]).
		run:   Option<NodeId>,
	},
	/// A tool's diff.
	Diff {
		/// The file.
		title: String,
		/// Its hunks.
		hunks: Vec<Hunk>,
		/// The file to open, if any.
		href:  Option<String>,
	},
	/// A tool's output.
	Output {
		/// The command (or target) that wrote it.
		title: String,
		/// The output.
		text:  String,
	},
}

/// The open page.
pub struct Page {
	root:  NodeId,
	/// What its controls share.
	parts: Rc<RefCell<Parts>>,
	/// The diff's file read under way ([`State::read_file`]).
	read:  Option<ReadId>,
}

/// The page's parts its controls work on.
struct Parts {
	root:  NodeId,
	body:  NodeId,
	bar:   NodeId,
	/// Each line row's text, which Find searches.
	texts: HashMap<NodeId, String>,
	/// The diff's file, which its unchanged lines are read from.
	file:  Option<String>,
	/// The diff's own lines by their number in the file now (context and
	/// added), which the file must still hold.
	known: Vec<(usize, String)>,
	/// The unchanged runs between hunks, in order.
	gaps:  Vec<Gap>,
	/// The file's lines once read, or why its runs cannot open.
	lines: Option<Result<Vec<String>, String>>,
	/// The file was asked for.
	asked: bool,
	/// The find field, while open.
	find:  Option<Find>,
}

/// An unchanged run of a diff: its bar and the file lines it stands for.
struct Gap {
	/// `button.sf-pl.gap`, until it opens.
	el:      Option<NodeId>,
	/// Its first line's number in the file (1-based).
	from:    usize,
	/// How many lines.
	n:       usize,
	/// A tap asked for it before the file arrived.
	waiting: bool,
}

/// The open find field.
struct Find {
	el:    NodeId,
	count: NodeId,
	/// The rows holding the query, in order.
	hits:  Vec<NodeId>,
	/// The current one.
	at:    usize,
}

/// Opens `content` full screen over the chat (closing one already open).
pub fn open(rc: &Weak<RefCell<State>>, st: &mut State, ui: &mut Document, content: Content) {
	close(st, ui);
	let layer = st.regions[2];
	let root = el(ui, layer, Tag::Div, "sf-page");
	ui.set_attr(root, "role", "dialog".to_owned());
	let head = el(ui, root, Tag::Div, "sf-page-head");
	let titles = el(ui, head, Tag::Div, "sf-page-titles");
	let title = el(ui, titles, Tag::Div, "sf-page-title");
	let sub = el(ui, titles, Tag::Div, "sf-page-sub");
	let wrap = el(ui, head, Tag::Button, "sf-page-wrap");
	for class in ["on", "tp-press", "tp-btn"] {
		ui.add_class(wrap, class);
	}
	ui.set_attr(wrap, "aria-pressed", "true".to_owned());
	ui.append_text(wrap, &tr!("page.wrap"));
	let body = el(ui, root, Tag::Div, "sf-page-body");
	ui.add_class(body, "wrap");
	let bar = el(ui, root, Tag::Div, "sf-page-bar");
	let parts = Rc::new(RefCell::new(Parts {
		root,
		body,
		bar,
		texts: HashMap::default(),
		file: None,
		known: Vec::new(),
		gaps: Vec::new(),
		lines: None,
		asked: false,
		find: None,
	}));
	let (name, copy, href, run) = {
		let mut p = parts.borrow_mut();
		match &content {
			Content::Code { title: t, lang, text, href, run } => {
				let mut s = String::new();
				if !lang.is_empty() {
					s.push_str(lang);
					s.push_str(" · ");
				}
				s.push_str(&lines_label(xutf::lines_str(text, xutf::LineEnds::Lf).count()));
				ui.append_text(sub, &s);
				for (i, line) in text.lines().enumerate() {
					line_row(ui, &mut p, None, None, &(i + 1).to_string(), "", line);
				}
				let name = if t.is_empty() {
					lang.clone()
				} else {
					t.clone()
				};
				(name, text.clone(), href.clone(), *run)
			},
			Content::Output { title: t, text } => {
				let lines = xutf::lines_str(text, xutf::LineEnds::Lf).count();
				ui.append_text(sub, &tr!("page.output_lines", lines = lines_label(lines)));
				for (i, line) in text.lines().enumerate() {
					line_row(ui, &mut p, None, None, &(i + 1).to_string(), "", line);
				}
				(t.clone(), text.clone(), None, None)
			},
			Content::Diff { title: t, hunks, href } => {
				p.file.clone_from(href);
				let (add, del) = diff_rows(ui, &mut p, hunks);
				let a = el(ui, sub, Tag::Span, "add");
				ui.append_text(a, &format!("+{add}"));
				ui.append_text(sub, " ");
				let d = el(ui, sub, Tag::Span, "del");
				ui.append_text(d, &format!("−{del}"));
				ui.append_text(sub, &tr!("page.unified_diff"));
				(t.clone(), unified(hunks), href.clone(), None)
			},
		}
	};
	path_title(ui, title, &name);
	ui.set_attr(root, "aria-label", name);
	let rc_wrap = (wrap, body);
	ui.on_event(wrap, EventKind::Click, move |ui, ev| {
		ev.stop();
		let (wrap, body) = rc_wrap;
		let on = !ui.has_class(body, "wrap");
		ui.toggle_class(body, "wrap", on);
		ui.toggle_class(wrap, "on", on);
		ui.set_text(
			wrap,
			&if on {
				tr!("page.wrap")
			} else {
				tr!("page.wrap_off")
			},
		);
		ui.set_attr(wrap, "aria-pressed", on.to_string());
	});
	gap_handlers(rc, &parts, ui);
	let find_btn = button(ui, bar, Icon::Search, &tr!("page.find"));
	let (find_parts, out) = (Rc::clone(&parts), sender(rc));
	ui.on_event(find_btn, EventKind::Click, move |ui, ev| {
		ev.stop();
		open_find(ui, &find_parts, &out);
	});
	if let Some(run) = run {
		let run_btn = button(ui, bar, Icon::Play, &tr!("page.run"));
		let rc = rc.clone();
		ui.on_event(run_btn, EventKind::Click, move |ui, ev| {
			ev.stop();
			if let Some(rc) = rc.upgrade()
				&& let Ok(mut st) = rc.try_borrow_mut()
			{
				close(&mut st, ui);
				crate::kinds::run::trigger(&mut st, ui, run);
			}
		});
	}
	let copy_btn = button(ui, bar, Icon::Copy, &tr!("page.copy"));
	let out = sender(rc);
	ui.on_event(copy_btn, EventKind::Click, move |ui, ev| {
		ev.stop();
		if let Some(&label) = ui.children(copy_btn).last() {
			ui.set_text(label, &tr!("page.copied"));
		}
		out(ui, Output::Copy { text: copy.clone(), node: None });
		out(ui, Output::Haptic(Haptic::Light));
	});
	if let Some(target) = href {
		let open_btn = button(ui, bar, Icon::Open, &tr!("page.open_file"));
		ui.add_class(open_btn, "primary");
		let out = sender(rc);
		ui.on_event(open_btn, EventKind::Click, move |ui, ev| {
			ev.stop();
			out(ui, Output::Open { target: target.clone(), mods: Modifiers::default() });
		});
	}
	st.chrome.page = Some(Page { root, parts, read: None });
	st.out.push(Output::Paged);
	st.dirty = true;
}

/// Hands the page the file its unchanged lines are read from, once the
/// host read it, and opens the runs a tap asked for; whether the DOM
/// changed.
pub fn sync(cx: &mut Cx<'_>) -> bool {
	let Some(id) = cx.st.chrome.page.as_ref().and_then(|p| p.read) else {
		return false;
	};
	let Some(text) = cx.st.take_read(id) else {
		return false;
	};
	let Some(page) = cx.st.chrome.page.as_mut() else {
		return false;
	};
	page.read = None;
	let parts = Rc::clone(&page.parts);
	let mut p = parts.borrow_mut();
	let lines = text.and_then(|t| still_holds(&p.known, &t));
	p.lines = Some(lines);
	#[expect(
		clippy::needless_collect,
		reason = "the indices are gathered before `expand` borrows `p` mutably"
	)]
	let waiting: Vec<usize> = (0..p.gaps.len()).filter(|&i| p.gaps[i].waiting).collect();
	let opened = waiting
		.into_iter()
		.fold(false, |opened, i| expand(cx.ui, &mut p, i) | opened);
	if opened && cx.st.host.phone {
		cx.st.out.push(Output::Haptic(Haptic::Light));
	}
	true
}

/// The file's lines when they still hold the diff's own lines `known`
/// where the diff puts them; else why the unchanged runs cannot open.
fn still_holds(known: &[(usize, String)], text: &str) -> Result<Vec<String>, String> {
	let lines: Vec<String> = text
		.lines()
		.map(|l| l.trim_end_matches('\r').to_owned())
		.collect();
	let holds = known
		.iter()
		.all(|(n, line)| lines.get(n.wrapping_sub(1)).is_some_and(|l| l == line));
	if holds {
		Ok(lines)
	} else {
		Err(tr!("page.file_changed").into_owned())
	}
}

/// Opens gap `i`: its file lines in its bar's place, or, when the file
/// cannot give them, why on the bar; whether it opened.
fn expand(ui: &mut Document, p: &mut Parts, i: usize) -> bool {
	let Some(gap) = p.gaps.get_mut(i) else {
		return false;
	};
	gap.waiting = false;
	let (Some(bar), from, n) = (gap.el, gap.from, gap.n) else {
		return false;
	};
	let lines = match &p.lines {
		Some(Ok(lines)) => {
			let Some(run) = from
				.checked_sub(1)
				.and_then(|start| lines.get(start..))
				.and_then(|tail| tail.get(..n))
				.filter(|run| !run.is_empty())
			else {
				gap_note(ui, bar, &tr!("page.file_changed"));
				return false;
			};
			run.to_vec()
		},
		Some(Err(why)) => {
			let why = why.clone();
			gap_note(ui, bar, &why);
			return false;
		},
		None => return false,
	};
	for (k, text) in lines.iter().enumerate() {
		line_row(ui, p, Some(bar), Some("more"), &(from + k).to_string(), " ", text);
	}
	ui.remove(bar);
	if let Some(gap) = p.gaps.get_mut(i) {
		gap.el = None;
	}
	true
}

/// Says on gap bar `bar` why it stays folded.
fn gap_note(ui: &mut Document, bar: NodeId, why: &str) {
	ui.add_class(bar, "off");
	if let Some(&x) = ui.children(bar).last() {
		ui.set_text(x, why);
	}
}

/// Wires the diff's gap bars: a tap opens its run, reading the file first.
fn gap_handlers(rc: &Weak<RefCell<State>>, parts: &Rc<RefCell<Parts>>, ui: &mut Document) {
	let bars: Vec<(usize, NodeId)> = parts
		.borrow()
		.gaps
		.iter()
		.enumerate()
		.filter_map(|(i, g)| g.el.map(|el| (i, el)))
		.collect();
	for (i, bar) in bars {
		let (parts, rc, out) = (Rc::clone(parts), rc.clone(), sender(rc));
		ui.on_event(bar, EventKind::Click, move |ui, ev| {
			ev.stop();
			let mut p = parts.borrow_mut();
			if p.lines.is_some() {
				if expand(ui, &mut p, i) {
					out(ui, Output::Haptic(Haptic::Light));
				}
				return;
			}
			if let Some(gap) = p.gaps.get_mut(i) {
				gap.waiting = true;
			}
			gap_note(ui, bar, &tr!("page.reading"));
			ui.remove_class(bar, "off");
			if std::mem::replace(&mut p.asked, true) {
				return;
			}
			let Some(file) = p.file.clone() else {
				return;
			};
			drop(p);
			let Some(rc) = rc.upgrade() else {
				return;
			};
			let Ok(mut st) = rc.try_borrow_mut() else {
				return;
			};
			let id = st.read_file(&file, None);
			if let Some(page) = st.chrome.page.as_mut() {
				page.read = Some(id);
			}
			st.dirty = true;
			let now = ui.now;
			ui.wake_at(now);
		});
	}
}

/// Find: the bar gives way to the find field, focused (the keyboard comes
/// up for it).
fn open_find(
	ui: &mut Document,
	parts: &Rc<RefCell<Parts>>,
	out: &(impl Fn(&mut Document, Output) + Clone + 'static),
) {
	let mut p = parts.borrow_mut();
	if p.find.is_some() {
		return;
	}
	ui.add_class(p.bar, "sf-off");
	let root = p.root;
	let f = el(ui, root, Tag::Div, "sf-page-find");
	ui.set_attr(f, "role", "search".to_owned());
	let input = el(ui, f, Tag::Input, "sf-page-q");
	ui.set_attr(input, "type", "search");
	ui.set_attr(input, "placeholder", tr!("page.find_in_page"));
	ui.set_attr(input, "aria-label", tr!("page.find_in_page"));
	ui.set_attr(input, "spellcheck", "false");
	ui.set_attr(input, "autocapitalize", "off");
	let count = el(ui, f, Tag::Span, "sf-page-count");
	let up = el(ui, f, Tag::Button, "sf-page-step");
	ui.set_attr(up, "aria-label", tr!("page.previous_match"));
	chips::append_icon(ui, up, Icon::ChevUp);
	let down = el(ui, f, Tag::Button, "sf-page-step");
	ui.set_attr(down, "aria-label", tr!("page.next_match"));
	chips::append_icon(ui, down, Icon::Chev);
	let done = el(ui, f, Tag::Button, "sf-page-done");
	ui.append_text(done, &tr!("page.done"));
	for b in [up, down, done] {
		ui.add_class(b, "tp-press");
	}
	p.find = Some(Find { el: f, count, hits: Vec::new(), at: 0 });
	drop(p);
	let typed = Rc::clone(parts);
	ui.on_event(input, EventKind::Input, move |ui, _| {
		let query = ui.input_value(input).to_owned();
		search(ui, &mut typed.borrow_mut(), &query);
	});
	for (b, delta) in [(up, -1), (down, 1)] {
		ui.set_attr(b, "data-preserve-focus", true);
		let (parts, out) = (Rc::clone(parts), out.clone());
		ui.on_event(b, EventKind::Click, move |ui, ev| {
			ev.stop();
			if step(ui, &mut parts.borrow_mut(), delta) {
				out(ui, Output::Haptic(Haptic::Selection));
			}
		});
	}
	let (keyed, out) = (Rc::clone(parts), out.clone());
	ui.on_event(input, EventKind::KeyDown, move |ui, ev| match ev.key {
		Some(Key::Enter) => {
			ev.prevent();
			ev.stop();
			if step(ui, &mut keyed.borrow_mut(), 1) {
				out(ui, Output::Haptic(Haptic::Selection));
			}
		},
		Some(Key::Escape) => {
			ev.stop();
			close_find(ui, &mut keyed.borrow_mut());
		},
		_ => {},
	});
	let closing = Rc::clone(parts);
	ui.on_event(done, EventKind::Click, move |ui, ev| {
		ev.stop();
		close_find(ui, &mut closing.borrow_mut());
	});
	ui.focus(input);
}

/// Marks the rows holding `query` (any case) and makes the first current.
fn search(ui: &mut Document, p: &mut Parts, query: &str) {
	let Some(find) = p.find.as_mut() else {
		return;
	};
	for &row in &find.hits {
		ui.remove_class(row, "hit");
		ui.remove_class(row, "cur");
	}
	let query = query.trim().to_lowercase();
	find.hits = if query.is_empty() {
		Vec::new()
	} else {
		ui.children(p.body)
			.iter()
			.copied()
			.filter(|row| {
				p.texts
					.get(row)
					.is_some_and(|t| t.to_lowercase().contains(&query))
			})
			.collect()
	};
	find.at = 0;
	for &row in &find.hits {
		ui.add_class(row, "hit");
	}
	let label = match find.hits.len() {
		0 if query.is_empty() => String::new(),
		0 => tr!("page.no_matches").into_owned(),
		n => tr!("page.find_first", total = n),
	};
	ui.set_text(find.count, &label);
	if let Some(&row) = find.hits.first() {
		ui.add_class(row, "cur");
		ui.scroll_into_view(row, ScrollBlock::Center);
	}
}

/// Moves the current match by `delta`, wrapping; whether there is one.
fn step(ui: &mut Document, p: &mut Parts, delta: isize) -> bool {
	let Some(find) = p.find.as_mut() else {
		return false;
	};
	let n = find.hits.len();
	if n == 0 {
		return false;
	}
	ui.remove_class(find.hits[find.at], "cur");
	find.at = (find.at.cast_signed() + delta)
		.rem_euclid(n.cast_signed())
		.cast_unsigned();
	let row = find.hits[find.at];
	ui.add_class(row, "cur");
	ui.scroll_into_view(row, ScrollBlock::Center);
	ui.set_text(find.count, &tr!("page.find_counter", number = find.at + 1, total = n));
	true
}

/// Done: the find field goes, its marks with it, and the bar comes back.
fn close_find(ui: &mut Document, p: &mut Parts) {
	let Some(find) = p.find.take() else {
		return;
	};
	for row in find.hits {
		ui.remove_class(row, "hit");
		ui.remove_class(row, "cur");
	}
	if ui.contains(find.el) {
		ui.remove(find.el);
	}
	ui.remove_class(p.bar, "sf-off");
}

/// Queues an output from a page control's handler (the page is drawn outside
/// a sync) and wakes a frame, whose draw hands it to the host.
fn sender(rc: &Weak<RefCell<State>>) -> impl Fn(&mut Document, Output) + Clone + 'static {
	let rc = rc.clone();
	move |ui: &mut Document, out: Output| {
		let Some(rc) = rc.upgrade() else {
			return;
		};
		let Ok(mut st) = rc.try_borrow_mut() else {
			return;
		};
		st.out.push(out);
		st.dirty = true;
		let now = ui.now;
		ui.wake_at(now);
	}
}

/// Closes the page; whether one was open.
pub fn close(st: &mut State, ui: &mut Document) -> bool {
	let Some(page) = st.chrome.page.take() else {
		return false;
	};
	ui.remove(page.root);
	st.out.push(Output::Paged);
	st.dirty = true;
	true
}

fn lines_label(n: usize) -> String {
	tr!("page.lines", count = n)
}

fn el(ui: &mut Document, parent: NodeId, tag: Tag, class: &str) -> NodeId {
	let e = ui.create(tag);
	ui.add_class(e, class);
	ui.append(parent, e);
	e
}

fn button(ui: &mut Document, bar: NodeId, icon: Icon, label: &str) -> NodeId {
	let b = el(ui, bar, Tag::Button, "sf-page-btn");
	ui.add_class(b, "tp-press");
	ui.add_class(b, "tp-btn");
	chips::append_icon(ui, b, icon);
	let text = ui.create(Tag::Span);
	ui.append_text(text, label);
	ui.append(b, text);
	b
}

/// A path as the title: dim directory, strong name.
fn path_title(ui: &mut Document, el_: NodeId, path: &str) {
	match path.rfind('/') {
		Some(at) => {
			let d = el(ui, el_, Tag::Span, "dim");
			ui.append_text(d, &path[..=at]);
			ui.append_text(el_, &path[at + 1..]);
		},
		None => {
			ui.append_text(el_, path);
		},
	}
}

/// One numbered line, before `before` (else last); Find searches its text.
fn line_row(
	ui: &mut Document,
	p: &mut Parts,
	before: Option<NodeId>,
	class: Option<&str>,
	gutter: &str,
	marker: &str,
	text: &str,
) {
	let row = ui.create(Tag::Div);
	ui.add_class(row, "sf-pl");
	ui.insert_before(p.body, row, before);
	if let Some(class) = class {
		ui.add_class(row, class);
	}
	let g = el(ui, row, Tag::Span, "sf-pl-g");
	ui.append_text(g, gutter);
	let m = el(ui, row, Tag::Span, "sf-pl-m");
	ui.append_text(m, marker);
	let t = el(ui, row, Tag::Span, "sf-pl-t");
	ui.append_text(t, text);
	p.texts.insert(row, text.to_owned());
}

/// Draws `hunks` unified, a bar for each unchanged run before a hunk (one
/// that opens when the diff names its file); the lines added and removed.
fn diff_rows(ui: &mut Document, p: &mut Parts, hunks: &[Hunk]) -> (usize, usize) {
	let (mut add, mut del) = (0, 0);
	let (mut next_old, mut next_new) = (1, 1);
	for hunk in hunks {
		let (mut old, mut new) = (hunk.old_start, hunk.new_start);
		let gap = old.saturating_sub(next_old);
		if gap > 0 {
			let bar = ui.create(Tag::Button);
			ui.add_class(bar, "sf-pl");
			ui.add_class(bar, "gap");
			ui.append(p.body, bar);
			let mut label = tr!("page.diff_gap", count = gap);
			if !hunk.head.is_empty() {
				label.push_str(" · ");
				label.push_str(&hunk.head);
			}
			let l = el(ui, bar, Tag::Span, "sf-pl-l");
			ui.append_text(l, &label);
			if p.file.is_some() {
				ui.add_class(bar, "tp-press");
				let x = el(ui, bar, Tag::Span, "sf-pl-x");
				ui.append_text(x, &tr!("page.expand"));
				p.gaps.push(Gap {
					el:      Some(bar),
					from:    next_new,
					n:       gap.min(new.saturating_sub(next_new)),
					waiting: false,
				});
			} else {
				ui.set_attr(bar, "disabled", "true");
			}
		}
		for (op, text) in &hunk.lines {
			match op {
				Op::Ctx => {
					line_row(ui, p, None, None, &new.to_string(), " ", text);
					p.known.push((new, text.clone()));
					old = old.saturating_add(1);
					new = new.saturating_add(1);
				},
				Op::Add => {
					line_row(ui, p, None, Some("add"), &new.to_string(), "+", text);
					p.known.push((new, text.clone()));
					new = new.saturating_add(1);
					add += 1;
				},
				Op::Del => {
					line_row(ui, p, None, Some("del"), &old.to_string(), "−", text);
					old = old.saturating_add(1);
					del += 1;
				},
			}
		}
		next_old = old;
		next_new = new;
	}
	(add, del)
}

/// `hunks` as a unified diff's text, for Copy.
fn unified(hunks: &[Hunk]) -> String {
	let mut out = String::new();
	for hunk in hunks {
		let (olds, news) = hunk.lines.iter().fold((0, 0), |(o, n), (op, _)| match op {
			Op::Ctx => (o + 1, n + 1),
			Op::Add => (o, n + 1),
			Op::Del => (o + 1, n),
		});
		let old = hunk.old_start.saturating_sub(usize::from(olds == 0));
		let new = hunk.new_start.saturating_sub(usize::from(news == 0));
		let _ = writeln!(out, "@@ -{old},{olds} +{new},{news} @@");
		for (op, text) in &hunk.lines {
			out.push(match op {
				Op::Ctx => ' ',
				Op::Add => '+',
				Op::Del => '-',
			});
			out.push_str(text);
			out.push('\n');
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_diff_copies_back_as_its_unified_text() {
		let hunks = vec![Hunk {
			old_start: 2,
			new_start: 2,
			head:      String::new(),
			lines:     vec![
				(Op::Ctx, "a".to_owned()),
				(Op::Del, "b".to_owned()),
				(Op::Add, "c".to_owned()),
			],
		}];
		assert_eq!(unified(&hunks), "@@ -2,2 +2,2 @@\n a\n-b\n+c\n");
	}

	#[test]
	fn expanding_after_a_deletion_starts_at_the_first_surviving_line() {
		let mut ui = Document::new();
		let body = ui.create(Tag::Div);
		let mut p = Parts {
			root: body,
			body,
			bar: body,
			texts: HashMap::default(),
			file: Some("file.txt".to_owned()),
			known: Vec::new(),
			gaps: Vec::new(),
			lines: None,
			asked: false,
			find: None,
		};
		let patch = crate::kinds::diff::parse(
			"@@ -1 +0,0 @@\n-old\n@@ -4,0 +4 @@\n+insert\n@@ -7 +7 @@\n-before\n+after\n",
		);
		diff_rows(&mut ui, &mut p, &patch.hunks);
		p.lines = Some(still_holds(&p.known, "one\ntwo\nthree\ninsert\nfive\nsix\nafter\n"));
		assert!(expand(&mut ui, &mut p, 0));
		assert!(expand(&mut ui, &mut p, 1));
		let rows: Vec<_> = ui
			.children(body)
			.iter()
			.filter_map(|id| p.texts.get(id).map(String::as_str))
			.collect();
		assert_eq!(rows, ["old", "one", "two", "three", "insert", "five", "six", "before", "after"]);
	}

	#[test]
	fn unchanged_lines_open_only_from_a_file_that_still_holds_the_diff() {
		let known = vec![(2, "fn a() {}".to_owned()), (3, "fn b() {}".to_owned())];
		assert_eq!(
			still_holds(&known, "use x;\r\nfn a() {}\nfn b() {}\n"),
			Ok(vec!["use x;".to_owned(), "fn a() {}".to_owned(), "fn b() {}".to_owned()])
		);
		assert!(still_holds(&known, "use x;\nfn a() {}\nfn c() {}\n").is_err());
		assert!(still_holds(&known, "use x;\n").is_err());
	}
}
