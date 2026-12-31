//! A keyed tab button, shared by the horizontal strip and vertical list.
//! Events carry a tab id: neither a reorder nor a move to another session
//! invalidates the listeners on a retained button.

use std::{borrow::Borrow, rc::Rc};

use stencil_i18n::tr;
use stencil_kit::Kbd;
use stencil_term::status::{Blocker, Records, State};
use stencil_ui::{Document, Event, EventKind, Key, Modifiers, NodeId, PointerButton, Tag, ui};
use tern_icons::Icon;

use super::{
	deck::{self, Card, Deck, Mark},
	keymap, panedrag, tabbar, tabcard,
	tabdrag::{self, List},
};
use crate::{
	attention::{one_line, read_first, record_text},
	inbox::Kind,
	limits::Limits,
	session::{Alert, Pane, Session, TabColor},
};

/// A tab's second line ([`Settings::tab_activity`](crate::settings::Settings)):
/// what a program in it says, else its state in words.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Line {
	/// What it reads.
	pub text: String,
	/// `text` is the program's own.
	pub own:  bool,
	/// The state it tells of.
	mark:     Mark,
}

/// The pane that speaks for its tab, before any text is read from it.
struct Source<'a> {
	/// Its card's mark.
	mark:   Mark,
	pane:   &'a Pane,
	/// The notification it waits by, its program having reported no status.
	notice: Option<&'a str>,
}

impl Line {
	/// The line of the most pressing of `deck`'s cards that has one, the
	/// focused pane's among equals.
	pub fn of(s: &Session, deck: &Deck) -> Option<Self> {
		let source = Source::of(s, deck)?;
		let said = source.said();
		let own = said.is_some();
		let text = said.unwrap_or_else(|| source.state());
		Some(Self { text, own, mark: source.mark })
	}

	/// [`Self::of`]'s text while it is the program's own.
	pub fn said(s: &Session, deck: &Deck) -> Option<String> {
		Source::of(s, deck)?.said()
	}
}

impl<'a> Source<'a> {
	/// The most pressing of `deck`'s cards with a line, the first among
	/// equals.
	fn of(s: &'a Session, deck: &Deck) -> Option<Self> {
		if !s.settings.tab_activity {
			return None;
		}
		let mut first: Option<Self> = None;
		for card in &deck.cards {
			// Reading a card's records takes its screen from its parser: not
			// for one that could not come first.
			if let Some(mark) = card
				.mark
				.filter(|&mark| first.as_ref().is_none_or(|first| mark < first.mark))
				&& let Some(source) = Self::of_card(s, card, mark)
			{
				first = Some(source);
			}
		}
		first
	}

	/// `card`, which wears `mark`; `None` when that is a plain command's or a
	/// bell's.
	fn of_card(s: &'a Session, card: &Card, mark: Mark) -> Option<Self> {
		let pane = s.pane(card.pane)?;
		let in_state = |state| {
			pane
				.statuses()
				.filter(|r| r.iter().any(|r| r.state == state))
		};
		let unseen = |kind| {
			let mut entries = s.inbox.entries().iter();
			entries.find(|e| e.pane == card.pane && e.kind() == kind)
		};
		let mut notice = None;
		let speaks = match mark {
			Mark::Waiting => {
				let blocked = in_state(State::Blocked);
				blocked.is_some_and(Records::reported) || {
					// A program that reports no status waits by its
					// notification, or as it asks for a password. Progress (OSC
					// 9;4) that only paused asks nothing of you.
					notice = unseen(Kind::Waiting)
						.or_else(|| unseen(Kind::PasswordWait))
						.map(|e| e.detail.as_str());
					notice.is_some() || blocked.is_none()
				}
			},
			// The command's end puts its own alert over the program's, whose
			// inbox entry stays.
			Mark::Failed => {
				pane.signals.said_failed && s.failed_unseen(card.pane)
					|| in_state(State::Error).is_some_and(Records::reported)
			},
			Mark::Working => !card.still,
			Mark::Done => {
				pane.signals.alert == Some(Alert::Finished) || unseen(Kind::Finished).is_some()
			},
			Mark::Bell => false,
		};
		speaks.then_some(Self { mark, pane, notice })
	}

	/// What its program says in its own words.
	fn said(&self) -> Option<String> {
		if let Some(notice) = self.notice {
			return Some(one_line(notice)).filter(|text| !text.is_empty());
		}
		let state = match self.mark {
			Mark::Waiting => State::Blocked,
			Mark::Failed => State::Error,
			Mark::Working => {
				// The step stands in for the agent's own text, before its jobs'.
				if let Some(step) = self.pane.step() {
					return Some(step);
				}
				State::Working
			},
			Mark::Done => State::Done,
			Mark::Bell => return None,
		};
		read_first(self.pane.statuses()?, state, record_text).map(str::to_owned)
	}

	/// Its state in words.
	fn state(&self) -> String {
		let blocker = if self.mark == Mark::Waiting {
			self
				.pane
				.statuses()
				.and_then(|records| read_first(records, State::Blocked, |r| r.blocker))
		} else {
			None
		};
		match blocker {
			Some(Blocker::Permission) => tr!("stage.deck.needs_approval").into_owned(),
			Some(Blocker::Question) => tr!("stage.deck.has_a_question").into_owned(),
			Some(Blocker::Auth) => tr!("stage.deck.needs_sign_in").into_owned(),
			None => self.mark.sentence(),
		}
	}
}

/// How a row's label speaks its second line.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Speaks {
	/// Not at all: it is where the tab works.
	#[default]
	Never,
	/// After the state its icons show.
	After,
	/// In place of that state, which it words.
	Instead,
}

/// Inputs small enough to compare and replace together. The keymap and
/// locale can change shortcuts and accessible text without a session edit.
#[derive(Default, PartialEq, Eq)]
struct Props {
	tab:    u64,
	nth:    Option<usize>,
	named:  bool,
	color:  Option<TabColor>,
	limits: Limits,
	muted:  bool,
	on:     bool,
	picked: bool,
	bar:    bool,
	post:   bool,
	peer:   u32,
	headed: bool,
	locale: u64,
	speaks: Speaks,
}

/// The last projection on this particular button, not its position in the
/// list. Keep the buffers across patches, including moves between groups.
#[derive(Default)]
struct Target {
	props:  Props,
	keymap: Option<Rc<keymap::Keymap>>,
	title:  String,
	labels: Vec<String>,
	deck:   Deck,
	faces:  Vec<Card>,
	sub:    String,
	from:   String,
	hits:   Vec<usize>,
}

fn remember<T: PartialEq + ToOwned + ?Sized>(stored: &mut T::Owned, value: &T) -> bool {
	let old: &T = (*stored).borrow();
	if old == value {
		return false;
	}
	value.clone_into(stored);
	true
}

pub(super) fn id(doc: &Document, root: NodeId) -> Option<u64> {
	doc.state::<Target>(root).map(|target| target.props.tab)
}

pub(super) fn number(doc: &Document, root: NodeId) -> Option<usize> {
	doc.state::<Target>(root)?.props.nth
}

/// What bar tab `root` was last painted to say ([`Line::said`]).
pub(super) fn said(doc: &Document, root: NodeId) -> Option<&str> {
	let last = doc.state::<Target>(root)?;
	(last.props.speaks == Speaks::After).then_some(last.sub.as_str())
}

pub(super) fn keys(doc: &Document, root: NodeId) -> String {
	number(doc, root).map_or_default(tabbar::hint)
}

enum Action {
	Click(u64, Modifiers, u32),
	Activate(u64),
	Close(u64),
}

pub(super) fn listen(doc: &mut Document, owner: NodeId) {
	doc.on_action::<Action>(owner, |doc, action| {
		match *action {
			Action::Click(tab, mods, clicks) => super::defer(doc, move |app| {
				if let Some(index) = app.session.tab_index(tab) {
					tabbar::click(app, index, mods, clicks);
				}
			}),
			Action::Activate(tab) => super::defer(doc, move |app| {
				if let Some(index) = app.session.tab_index(tab) {
					app.session.select_tab(index);
					app.render();
					super::stage::focus_grid(app);
				}
			}),
			Action::Close(tab) => super::defer(doc, move |app| tabbar::close_tab(app, tab)),
		}
		true
	});
}

fn press(doc: &mut Document, ev: &mut Event, tab: u64, list: List) {
	if ev.button == PointerButton::Auxiliary {
		ev.prevent();
		ev.stop();
	} else if ev.button == PointerButton::Secondary
		|| (cfg!(target_os = "macos") && ev.mods.secondary)
	{
		ev.stop();
	}
	let mut event = ev.clone();
	super::defer(doc, move |app| {
		if let Some(index) = app.session.tab_index(tab) {
			tabbar::tab_press(app, index, &mut event);
			if list == List::Vertical {
				tabdrag::arm(app, list, tab, &event);
			}
		}
	});
}

pub(super) fn mount(doc: &mut Document, parent: NodeId, tab: u64, list: List) -> NodeId {
	let root = doc.create(Tag::Button);
	doc.append(parent, root);
	doc.set_state(root, Target { props: Props { tab, ..Props::default() }, ..Target::default() });
	if list == List::Vertical {
		doc.on_event(root, EventKind::KeyDown, move |doc, ev| {
			let m = ev.mods;
			if matches!(ev.key, Some(Key::Enter | Key::Space)) && !(m.primary || m.secondary || m.alt)
			{
				ev.prevent();
				ev.stop();
				doc.emit(root, Action::Activate(tab));
			}
		});
	}
	doc.on_event(root, EventKind::PointerDown, move |doc, ev| {
		if list == List::Bar
			&& ev.button == PointerButton::Primary
			&& !(cfg!(target_os = "macos") && ev.mods.secondary)
		{
			// The strip selects on click, unless the press becomes a drag.
			let event = ev.clone();
			super::defer(doc, move |app| tabdrag::arm(app, list, tab, &event));
		} else if !doc.direct(ev.pointer) || ev.button != PointerButton::Primary {
			// A finger on the vertical list may be starting a pan.
			press(doc, ev, tab, list);
		}
	});
	doc.on_event(root, EventKind::Click, move |doc, ev| {
		if list == List::Bar {
			doc.emit(root, Action::Click(tab, ev.mods, ev.clicks));
		} else if doc.direct(ev.pointer) {
			press(doc, ev, tab, list);
		}
	});
	tabcard::watch(doc, root, tab, list);
	panedrag::attach_tab(doc, root, tab);
	root
}

pub(super) enum Content<'a> {
	/// `headed`: its panes' headers name them ([`tabbar::TabRow::headed`]),
	/// so the title shows only to the screen reader. `said`: `sub` is what
	/// its program says ([`tabbar::TabRow::said`]).
	Bar {
		faces:  &'a [Card],
		sub:    &'a str,
		said:   bool,
		post:   bool,
		peer:   u32,
		headed: bool,
	},
	/// `line`: its second line, under the title. `from`: its session, where
	/// its group doesn't name it, for the tooltip and the screen reader.
	Vertical { hits: &'a [usize], line: Option<&'a Line>, from: &'a str },
}

pub(super) struct Row<'a> {
	pub tab:     u64,
	pub title:   &'a str,
	pub named:   bool,
	pub labels:  &'a [String],
	pub color:   Option<TabColor>,
	pub limits:  &'a Limits,
	pub muted:   bool,
	pub deck:    &'a Deck,
	pub on:      bool,
	pub picked:  bool,
	pub nth:     Option<usize>,
	pub content: Content<'a>,
}

/// Updates a mounted button, returning whether its projection changed.
pub(super) fn patch(doc: &mut Document, root: NodeId, row: Row<'_>) -> bool {
	let (tab, nth) = (row.tab, row.nth);
	let (bar, faces, sub, speaks, post, peer, headed, hits, from) = match row.content {
		Content::Bar { faces, sub, said, post, peer, headed } => {
			let speaks = if said { Speaks::After } else { Speaks::Never };
			(true, faces, sub, speaks, post, peer, headed, &[][..], "")
		},
		Content::Vertical { hits, line, from } => {
			let speaks = match line {
				None => Speaks::Never,
				Some(line) if !line.own && row.deck.mark() == Some(line.mark) => Speaks::Instead,
				Some(_) => Speaks::After,
			};
			(false, &[][..], line.map_or("", |l| &l.text), speaks, false, 0, false, hits, from)
		},
	};
	let props = Props {
		tab,
		nth,
		named: row.named,
		color: row.color,
		limits: *row.limits,
		muted: row.muted,
		on: row.on,
		picked: row.picked,
		bar,
		post,
		peer,
		headed,
		locale: stencil_i18n::revision(),
		speaks,
	};
	let map = keymap::current();
	let last = doc.state_mut::<Target>(root).expect("mounted tab");
	let faces_changed = remember(&mut last.faces, faces);
	let mut changed = faces_changed || last.props != props;
	changed |= remember(&mut last.title, row.title);
	changed |= remember(&mut last.labels, row.labels);
	changed |= remember(&mut last.deck, row.deck);
	changed |= remember(&mut last.sub, sub);
	changed |= remember(&mut last.from, from);
	changed |= remember(&mut last.hits, hits);
	if !changed
		&& last
			.keymap
			.as_ref()
			.is_some_and(|old| Rc::ptr_eq(old, &map))
	{
		return false;
	}
	last.props = props;
	last.keymap = Some(map);

	let keys = keys(doc, root);
	let limited = tabbar::limits_text(row.limits);
	let mut title =
		tabbar::tooltip(row.named.then_some(row.title), &keys, row.labels, row.deck.mark());
	if !from.is_empty() {
		title.push('\n');
		title.push_str(from);
	}
	let cards = if faces.is_empty() {
		&row.deck.cards[..]
	} else {
		faces
	};
	// The label replaces the row's text for a screen reader, so it carries the
	// second line, without wording one state twice.
	let state = if speaks == Speaks::Instead {
		tr!("stage.deck.mark_suffix", mark = sub)
	} else {
		deck::spoken(cards)
	};
	let mut spoken = format!("{}{state}{}", row.title, tabbar::spoken_limits(limited.as_deref()));
	if row.muted {
		spoken.push_str(", ");
		spoken.push_str(&tr!("core.tabbar.alerts_off"));
	}
	if speaks == Speaks::After {
		spoken.push_str(", ");
		spoken.push_str(sub);
	}
	if !from.is_empty() {
		spoken.push_str(", ");
		spoken.push_str(from);
	}
	let mut fc = None;
	let numbered = nth.filter(|&n| n < 9);
	ui!(patch doc, root =>
		<button class={if bar { "tt kit-tab" } else { "nav-row" }} class:on={row.on}
			class:picked={row.picked} class:working={row.deck.working()} class:post={post}
			class:headed={headed} class:act-on={!bar && !sub.is_empty()}
			class:tn-pc={peer > 0} class:odd={peer % 2 == 1} class:numbered={numbered.is_some()}
			data-tc={row.color.map(TabColor::key)}
			role={bar.then_some("tab")} aria-current={(!bar && row.on).then_some("page")}
			aria-selected={bar.then_some(if row.on { "true" } else { "false" })}
			title={title} aria-label={spoken}>
			<span class="tn-tab-icon" class:flat={!faces.is_empty()} aria-hidden="true">
				if faces.is_empty() {
					{deck::IconStack(row.deck)}
				} else {
					<span ref={&mut fc} class="fc"/>
				}
				if let Some(n) = numbered {
					<Kbd props={Kbd::default().key((n + 1).to_string())} class="tn-num"/>
				}
			</span>
			if bar {
				<span class="tx"><span class="nm">{row.title}</span><span class="sub">{sub}</span></span>
			} else {
				<span class="vtx">
					<span class="lbl">
						if hits.is_empty() {
							{row.title}
						} else {
							for (start, run, hit) in runs(row.title, hits), key = start {
								<span>if hit { <mark>{run}</mark> } else { {run} }</span>
							}
						}
					</span>
					if !sub.is_empty() {
						<span class="act">{sub}</span>
					}
				</span>
			}
			if bar || limited.is_some() {
				<span class="tn-lim" aria-hidden="true" hidden={limited.is_none().then_some(true)}
					title={limited.as_deref().map(tabbar::gauge_title)}><i:gauge/></span>
			}
			if row.muted {
				<span class="tn-muted" aria-hidden="true" title={tr!("core.tabbar.alerts_off")}><i:bell-off/></span>
			}
			<span class={if bar { "mk" } else { "meta" }} class:keys={!keys.is_empty()}>
				if !keys.is_empty() { <span class="hint">{&keys}</span> }
			</span>
			<span class="tn-tc" aria-hidden="true"/>
			<button class="tn-tx" tabindex="-1" title={stencil_i18n::tr!("core.tabbar.close_tab")}
				aria-label={stencil_i18n::tr!("core.tabbar.close_tab")} on:pointerdown={|_, ev| ev.stop()}
				on:click={move |doc, ev| { ev.stop(); doc.emit(root, Action::Close(tab)); }}><i:x/></button>
		</button>
	);
	if faces_changed && let Some(fc) = fc {
		doc.reconcile_children(
			fc,
			faces
				.iter()
				.enumerate()
				.map(|(i, card)| (fc, card.pane, (card, faces.len() - i - 1))),
			|doc, parent, _, &(card, ahead)| {
				let node = deck::face(doc, parent, card);
				wave(doc, node, ahead);
				node
			},
			|doc, node, _, &(card, ahead)| {
				deck::paint_face(doc, node, card, false);
				wave(doc, node, ahead);
			},
		);
	}
	true
}

fn wave(doc: &mut Document, node: NodeId, ahead: usize) {
	doc.toggle_class(node, "lead", ahead == 0);
	if ahead == 0 {
		doc.style(node).clear_var("--ahead");
	} else {
		doc.style(node).var("--ahead", ahead);
	}
}

/// The filter returns character indices, while Rust slices use byte offsets.
fn runs<'a>(title: &'a str, hits: &'a [usize]) -> impl Iterator<Item = (usize, &'a str, bool)> {
	let mut chars = title.char_indices().enumerate().peekable();
	std::iter::from_fn(move || {
		let (i, (start, _)) = chars.next()?;
		let hit = hits.contains(&i);
		while chars.next_if(|(i, _)| hits.contains(i) == hit).is_some() {}
		let end = chars.peek().map_or(title.len(), |(_, (byte, _))| *byte);
		Some((start, &title[start..end], hit))
	})
}

#[cfg(all(test, native))]
mod tests {
	use std::path::PathBuf;

	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::*;
	use crate::{
		program::Program,
		session::{Running, tests::Played},
		settings::Settings,
	};

	/// An OSC 7501 report of `keys`, with `msg` when not empty.
	fn report(keys: &str, msg: &str) -> String {
		format!("\x1b]7501;{keys}:msg={}\x07", STANDARD.encode(msg))
	}

	/// A session with the setting on whose one pane's program wrote `output`.
	fn session(output: &str) -> (Session, u64) {
		let settings = Settings { tab_activity: true, ..Settings::default() };
		let mut s = Session::new(settings, PathBuf::from("/tmp"), true);
		let id = s.focus_id().expect("a pane");
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(output.as_bytes());
		let inbox = stencil_term::Inbox::new();
		s.pane_mut(id).expect("the pane").term =
			Some(stencil_term::Terminal::remote(screen, Played, &inbox));
		(s, id)
	}

	/// The first tab's line and whether it is the program's own text.
	fn line(s: &Session) -> Option<(String, bool)> {
		Line::of(s, &Deck::of(s, &s.tabs[0])).map(|l| (l.text, l.own))
	}

	fn own(text: &str) -> (String, bool) {
		(text.to_owned(), true)
	}

	fn words(text: &str) -> (String, bool) {
		(text.to_owned(), false)
	}

	#[test]
	fn a_line_is_what_the_program_says_else_its_state_in_words() {
		for (keys, fallback) in [
			("state=blocked:kind=permission", "Needs approval"),
			("state=blocked:kind=question", "Has a question"),
			("state=blocked:kind=auth", "Needs sign-in"),
			("state=blocked", "Waiting for you"),
			("state=error", "Failed"),
			("state=working", "Working"),
		] {
			assert_eq!(line(&session(&report(keys, " On it ")).0), Some(own("On it")), "{keys}");
			assert_eq!(line(&session(&report(keys, "")).0), Some(words(fallback)), "{keys}");
		}
		for keys in ["state=idle", "state=done"] {
			assert_eq!(line(&session(&report(keys, "On it")).0), None, "{keys}");
		}
		assert_eq!(line(&session("\x1b]9;4;3\x07").0), Some(words("Working")), "OSC 9;4 progress");
	}

	/// A program that reports no status waits by its notification.
	#[test]
	fn an_unseen_notification_is_the_line() {
		let (mut s, id) = session("");
		s.record(id, Alert::Waiting, String::from("Build ready: Check the output"));
		s.record(id, Alert::Bell, String::from("zsh"));
		s.record(id, Alert::Waiting, String::from("Build ready: Check it"));
		assert_eq!(line(&s), Some(own("Build ready: Check it")));
		s.record(id, Alert::Waiting, String::from("Allow\r\n\t \u{202e}edit?\u{200b} \u{2066}\n"));
		assert_eq!(line(&s), Some(own("Allow edit?")), "one line, nothing disguised");
		s.record(id, Alert::Waiting, String::from(" \n\u{202e}"));
		assert_eq!(line(&s), Some(words("Waiting for you")));
		s.clear_alert(id);
		assert_eq!(line(&s), None, "seen");
	}

	/// A shell in the one pane of a session with the setting on, out of sight
	/// and polled as its output arrives.
	struct Shell {
		s:    Session,
		pane: u64,
		feed: stencil_term::Inbox,
	}

	impl Shell {
		fn new() -> Self {
			let (mut s, pane) = session("");
			s.set_window_focused(false);
			let feed = stencil_term::Inbox::new();
			s.pane_mut(pane).expect("the pane").term =
				Some(stencil_term::Terminal::remote(stencil_term::Screen::new(80, 24), Played, &feed));
			Self { s, pane, feed }
		}

		/// Its program wrote `output`.
		fn play(&mut self, output: &str) {
			self.feed.push(output.as_bytes());
			self.s.poll();
		}

		/// A command printed `output` and exited with `status`, all in one
		/// read (`at_once`) or each step in its own.
		fn run(&mut self, output: &str, status: i32, at_once: bool) {
			let steps = [
				"\x1b]133;A\x07$ \x1b]133;C;cmdline=run\x07",
				output,
				&format!("\x1b]133;D;{status}\x07"),
				"\x1b]133;A\x07$ ",
			];
			if at_once {
				self.play(&steps.concat());
			} else {
				for step in steps {
					self.play(step);
				}
			}
		}

		/// [`Self::run`] for a command long enough to alert as it ends.
		fn run_long(&mut self, output: &str, status: i32) {
			self.play("\x1b]133;A\x07$ \x1b]133;C;cmdline=run\x07");
			let pane = self.s.pane_mut(self.pane).expect("the pane");
			pane.commands.running.as_mut().expect("a command").started -=
				std::time::Duration::from_secs(60);
			self.play(output);
			self.play(&format!("\x1b]133;D;{status}\x07"));
			self.play("\x1b]133;A\x07$ ");
			assert_eq!(self.alert(), Some(Alert::Done(status)));
		}

		fn alert(&self) -> Option<Alert> {
			self.s.pane(self.pane).and_then(|p| p.signals.alert)
		}

		/// The pane's mark on its tab.
		fn mark(&self) -> Option<Mark> {
			Deck::of(&self.s, &self.s.tabs[0]).mark()
		}

		fn line(&self) -> Option<(String, bool)> {
			line(&self.s)
		}
	}

	/// An agent's failure outlives its command until it is seen, long enough
	/// a command to alert itself or not. A plain command's says nothing.
	#[test]
	fn an_agents_unseen_failure_outlives_its_command() {
		for (msg, said) in [("Rate limited", own("Rate limited")), ("", words("Failed"))] {
			let output = report("state=error", msg);
			let mut shell = Shell::new();
			shell.run_long(&output, 1);
			assert_eq!((shell.mark(), shell.line()), (Some(Mark::Failed), Some(said.clone())));
			shell.s.clear_alert(shell.pane);
			assert_eq!((shell.mark(), shell.line()), (None, None), "seen");
			shell.run_long("", 1);
			assert_eq!((shell.mark(), shell.line()), (Some(Mark::Failed), None), "a plain one");
			for at_once in [false, true] {
				let mut shell = Shell::new();
				shell.run(&output, 1, at_once);
				assert_eq!((shell.mark(), shell.line()), (Some(Mark::Failed), Some(said.clone())));
			}
		}
		let mut shell = Shell::new();
		shell.run_long("\x1b]9;4;1;50\x07\x1b]9;4;2;50\x07", 1);
		assert_eq!((shell.mark(), shell.line()), (Some(Mark::Failed), None));
	}

	/// Progress (OSC 9;4) failing or pausing marks and alerts as before, but
	/// is no agent's word.
	#[test]
	fn progress_alone_leaves_no_line() {
		for (output, alert) in [
			("\x1b]9;4;2;50\x07", Some(Alert::Failed)),
			("\x1b]9;4;2;50\x07\x1b]9;4;0\x07", Some(Alert::Failed)),
			("\x1b]9;4;4;50\x07", None),
			("\x1b]9;4;4;50\x07\x1b]9;4;0\x07", None),
			("\x1b]9;4;1;50\x07\x1b]9;4;0\x07", None),
		] {
			for at_once in [false, true] {
				let mut shell = Shell::new();
				shell.run(output, 1, at_once);
				assert_eq!((shell.alert(), shell.line()), (alert, None), "{output:?} {at_once}");
			}
		}
		let mut shell = Shell::new();
		shell.play("\x1b]133;A\x07$ \x1b]133;C;cmdline=run\x07\x1b]9;4;2\x07");
		assert_eq!((shell.mark(), shell.line()), (Some(Mark::Failed), None), "still running");
		let mut paused = Shell::new();
		paused.play("\x1b]133;A\x07$ \x1b]133;C;cmdline=run\x07\x1b]9;4;4;50\x07");
		assert_eq!((paused.mark(), paused.line()), (Some(Mark::Waiting), None), "paused");
		paused.play("\x1b]9;Allow edit?\x07");
		assert_eq!(paused.line(), Some(own("Allow edit?")), "its notification asks");
		// The program says so itself after all.
		shell.play(&report("state=error", ""));
		shell.play("\x1b]133;D;1\x07\x1b]133;A\x07$ ");
		assert_eq!(shell.line(), Some(words("Failed")));
		let mut shell = Shell::new();
		shell.run(&("\x1b]9;4;2\x07".to_owned() + &report("state=error", "")), 1, true);
		assert_eq!(shell.line(), Some(words("Failed")), "in one read");
	}

	/// An unseen failure the agent moved on from still reads as one, its text
	/// gone with its record; progress failing after it changes nothing.
	#[test]
	fn an_unseen_failure_outlives_its_record() {
		let mut shell = Shell::new();
		shell.play(&report("state=error", "Rate limited"));
		shell.play(&report("state=working", "Trying again"));
		assert_eq!((shell.mark(), shell.line()), (Some(Mark::Failed), Some(words("Failed"))));
		shell.play("\x1b]133;A\x07$ ");
		shell.run("\x1b]9;4;2\x07", 1, false);
		assert_eq!(shell.line(), Some(words("Failed")));
		shell.s.clear_alert(shell.pane);
		shell.run("\x1b]9;4;2\x07", 1, false);
		assert_eq!((shell.alert(), shell.line()), (Some(Alert::Failed), None));
	}

	/// A failed job of an earlier command, already seen, does not come back
	/// when the next command reports.
	#[test]
	fn a_seen_failure_stays_gone_when_the_next_command_reports() {
		let job = report("state=working", "Old") + &report("state=error:id=jobs/1", "Old failure");
		let next = "\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;C;cmdline=omp\x07".to_owned()
			+ &report("state=working", "New work");
		let mut shell = Shell::new();
		shell.s.set_window_focused(true);
		shell.play("\x1b]133;A\x07$ \x1b]133;C;cmdline=omp\x07");
		shell.play(&job);
		assert_eq!((shell.alert(), shell.line()), (None, Some(own("Old failure"))));
		shell.play(&next);
		assert_eq!((shell.mark(), shell.line()), (Some(Mark::Working), Some(own("New work"))));
	}

	/// An agent's finish outlives its command, and a bell after it, until it
	/// is seen. A plain command's says nothing.
	#[test]
	fn an_agents_unseen_finish_outlives_its_command() {
		let finished = |output: &str| {
			let mut shell = Shell::new();
			shell.run_long(output, 0);
			let first = shell.line();
			assert_eq!(shell.mark(), Some(Mark::Done), "{output:?}");
			shell.play("\x07");
			assert_eq!((shell.mark(), shell.line()), (Some(Mark::Done), first.clone()), "a bell");
			shell.s.clear_alert(shell.pane);
			assert_eq!((shell.mark(), shell.line()), (None, None), "seen");
			shell.run_long("", 0);
			assert_eq!(shell.mark(), Some(Mark::Done), "a plain one");
			[first, shell.line()]
		};
		assert_eq!(finished(&report("state=done", "4 files")), [Some(own("4 files")), None]);
		assert_eq!(finished(&report("state=done", "")), [Some(words("Finished")), None]);
		assert_eq!(finished("done"), [None, None]);
		assert_eq!(finished("\x1b]9;4;1;50\x07\x1b]9;4;0\x07"), [None, None]);
	}

	/// Only the alert tells an agent's finish from its command's while the
	/// agent's record still stands.
	#[test]
	fn an_unseen_finish_is_the_agents_or_its_commands() {
		let finished = |msg: &str, alert| {
			let (mut s, id) = session(&report("state=done", msg));
			s.record(id, alert, String::from("detail"));
			line(&s)
		};
		assert_eq!(finished("4 files changed", Alert::Finished), Some(own("4 files changed")));
		assert_eq!(finished("", Alert::Finished), Some(words("Finished")));
		assert_eq!(finished("4 files changed", Alert::Done(0)), None);
	}

	#[test]
	fn a_plain_command_has_no_line() {
		let (mut s, id) = session("");
		s.pane_mut(id).expect("the pane").commands.running =
			Some(Running { line: "vim".into(), started: stencil_time::clock::instant() });
		assert_eq!(Deck::of(&s, &s.tabs[0]).mark(), Some(Mark::Working));
		assert_eq!(line(&s), None, "running");
		s.pane_mut(id).expect("the pane").commands.running = None;
		for (alert, mark) in [
			(Alert::Done(1), Mark::Failed),
			(Alert::Exited(130), Mark::Failed),
			(Alert::Bell, Mark::Bell),
		] {
			s.record(id, alert, String::from("detail"));
			assert_eq!(Deck::of(&s, &s.tabs[0]).mark(), Some(mark));
			assert_eq!(line(&s), None, "{alert:?}");
			s.clear_alert(id);
		}
	}

	/// The program's own record speaks before its jobs', a job's fills in for
	/// one that says nothing, and only records in the shown state speak.
	#[test]
	fn the_root_record_speaks_first_then_the_newest_job_in_the_same_state() {
		let root = report("state=working", "Refactoring");
		let old = report("state=working:id=jobs/1", "Building");
		let new = report("state=working:id=jobs/2", "Testing");
		let mute = report("state=working:id=jobs/3", "");
		let said = |reports: &[&str]| line(&session(&reports.concat()).0);
		assert_eq!(said(&[&root, &old, &new]), Some(own("Refactoring")));
		let silent = report("state=working", "");
		assert_eq!(said(&[&old, &new, &mute, &silent]), Some(own("Testing")));

		let blocked = report("state=blocked:kind=permission", "");
		assert_eq!(said(&[&blocked, &new]), Some(words("Needs approval")), "a working job's text");
		let asks = report("state=blocked:id=jobs/1:kind=question", "");
		assert_eq!(said(&[&blocked, &asks]), Some(words("Needs approval")));
		assert_eq!(said(&[&root, &asks]), Some(words("Has a question")));
	}

	#[test]
	fn retained_icons_and_spoken_state_follow_independent_marks() {
		let mut doc = Document::new();
		let body = doc.body();
		let root = mount(&mut doc, body, 1, List::Bar);
		let card = Card {
			pane:    2,
			program: Program::Shell,
			icon:    None,
			glyph:   None,
			mark:    None,
			still:   false,
		};
		let mut deck = Deck { cards: vec![card], ..Deck::default() };
		let mut faces = [card];
		let paint = |doc: &mut Document, deck: &Deck, faces: &[Card]| {
			patch(doc, root, Row {
				tab: 1,
				title: "build",
				named: true,
				labels: &[],
				color: None,
				limits: &Limits::NONE,
				muted: false,
				deck,
				on: true,
				picked: false,
				nth: Some(0),
				content: Content::Bar {
					faces,
					sub: "",
					said: false,
					post: false,
					peer: 0,
					headed: false,
				},
			})
		};
		assert!(paint(&mut doc, &deck, &[]));
		let tile = doc.query_all_in(root, ".tn-dk-c").unwrap()[0];
		assert!(!paint(&mut doc, &deck, &[]));

		deck.cards[0].mark = Some(deck::Mark::Working);
		paint(&mut doc, &deck, &[]);
		assert!(doc.has_class(root, "working"));
		assert!(doc.matches(tile, r#"[data-st="working"]"#));
		assert!(doc.attr(tile, "data-still").is_none());

		// A command its program says nothing about (an editor, a server)
		// keeps the working mark but nothing on the tab moves.
		deck.cards[0].still = true;
		paint(&mut doc, &deck, &[]);
		assert!(!doc.has_class(root, "working"));
		assert!(doc.matches(tile, r#"[data-st="working"][data-still]"#));
		deck.cards[0].still = false;
		paint(&mut doc, &deck, &[]);
		assert!(doc.has_class(root, "working"));
		assert!(doc.attr(tile, "data-still").is_none());

		paint(&mut doc, &deck, &faces);
		let face = doc.query_all_in(root, ".tn-face").unwrap()[0];
		assert!(doc.attr(face, "data-st").is_none());
		faces[0].mark = Some(deck::Mark::Waiting);
		paint(&mut doc, &deck, &faces);
		assert!(doc.matches(face, r#"[data-st="waiting"]"#));
		let spoken = format!("build{}", deck::spoken(&faces));
		assert!(doc.attr(root, "aria-label").unwrap().text().unwrap() == spoken.as_str());
		faces[0].mark = None;
		paint(&mut doc, &deck, &faces);
		assert!(doc.attr(face, "data-st").is_none());
		assert!(doc.matches(root, r#"[aria-label="build"]"#));
	}
}
