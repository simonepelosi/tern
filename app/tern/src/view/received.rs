//! Pictures, links and text another app shared with Tern: Tern in the share
//! sheet of Photos, a browser or Files (iOS's share extension, Android's
//! `ACTION_SEND`).
//!
//! The system hands over the text and copies of the files
//! ([`SystemEvent::Received`](stencil_window::system::SystemEvent::Received)) and
//! Tern asks which chat they go to ([`received`]): a new one, then every pane
//! whose program accepts what was shared, by session,
//! the chat on screen first and ticked. The phone shell asks in a
//! [`phone_sheet`] of switcher rows; a wider window (an iPad) in a dialog over
//! the same list, ↑ ↓ and ↵ choosing. Choosing shows that chat and puts the
//! share in its prompt: files as + › Photo Library would
//! ([`super::attach::shared`]), text as a paste. Nothing is sent: what another
//! app shared is the user's to read first.
//!
//! A new chat is an agent block in a tab of its own, running the agent command
//! where a new block would start. Both new and existing chats hold the share
//! until a composer takes the draft or the user explicitly pastes it.
//!
//! Tern launched for the share lists nothing until its hosts connect: the
//! list fills in as their sessions arrive, saying meanwhile
//! which host it waits for. Cancel drops the share; the copies of its files
//! stay where the system put them, which a share a day later clears. Another
//! share while the chooser shows joins the one waiting.
//!
//! On iOS the share extension brings Tern forward by opening
//! [`SHARE_URL`], which asks for nothing more ([`open_url`]): what it shares
//! arrives as its own event.

use stencil_i18n::tr;
use stencil_kit::{
	DialogHandle, Listbox, ListboxAction, ListboxHandle, ListboxQuery, ListboxReveal, ListboxRow,
};
use stencil_platform::ShareData;
use stencil_ui::{Document, EventKind, NodeId, ui};

use super::{
	Tern,
	deck::{self, Card, Deck},
	phone,
	phone_sheet::{self, Detent, Dismiss, Spec},
	phone_switch,
	reactive::{self, Change, Phase, Reaction},
};
use crate::{
	plugins::ops::agents::{self, Draft, DraftTarget},
	program::Program,
	session::{
		Pane, Session,
		hosts::{self, host_of},
		place::Place,
	},
	settings::AgentPlacement,
};

const RECEIVED: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/received.css");

pub(in crate::view) fn install(app: &mut Tern) {
	reactive::install::<Received>(&mut app.ui, app.stage.root(), ());
}

impl Reaction for Received {
	type Props = ();

	const PHASE: Phase = Phase::Effects;
	const SCREENS: bool = true;

	fn react(app: &mut Tern, _: NodeId, _: &(), _: Change) {
		if app
			.received
			.held
			.iter_mut()
			.any(|held| held.due(&app.session))
		{
			super::defer(&mut app.ui, hand_over);
		}
		let Some(chooser) = &app.received.chooser else {
			return;
		};
		let new = NewChat::of(app);
		let chats = chats(&app.session, &app.received.share);
		let waiting = (new.is_none() && chats.is_empty()).then(|| match app.session.arriving() {
			Some(host) => tr!("stage.received.connecting_to", host = &host.name),
			None => tr!("stage.received.no_chats").into_owned(),
		});
		let headed = chats.iter().any(|c| c.space != chats[0].space);
		match chooser {
			Chooser::Sheet(page) => {
				sheet(&mut app.ui, *page, new.as_ref(), &chats, headed, waiting.as_deref());
			},
			Chooser::Dialog(dialog, list) => {
				dialog_rows(&mut app.ui, dialog.body, *list, new, chats, headed, waiting.as_deref());
			},
		}
	}
}

/// What Tern's iOS share extension opens to bring Tern forward once it
/// saved a share for it.
pub const SHARE_URL: &str = "tern://share";

/// A share waiting for a chat, and the chooser asking for one (a field of
/// the app).
#[derive(Default)]
pub struct Received {
	/// What was shared, in the order it was.
	share:   ShareData,
	/// The chooser on screen.
	chooser: Option<Chooser>,
	/// Choosers opened so far: a chooser's close drops the share only
	/// while it is the latest (another share reopens it).
	opened:  u64,
	/// Shares waiting for their chosen chat's composer.
	held:    Vec<Held>,
}

struct Held {
	id:       u64,
	pane:     u64,
	target:   DraftTarget,
	share:    ShareData,
	notified: bool,
}

impl Held {
	fn state(&mut self, s: &Session) -> Draft {
		let Some(pane) = s.pane(self.pane) else {
			return Draft::Gone;
		};
		if !connected(s, host_of(self.pane)) {
			return Draft::Gone;
		}
		let state = self.target.state(pane);
		// One that never reads pastes would hold the share for good: the user
		// may still paste it as text and paths.
		if state == Draft::Composer && !accepts(pane, &self.share) {
			return Draft::Manual;
		}
		state
	}

	fn due(&mut self, s: &Session) -> bool {
		match self.state(s) {
			Draft::Wait => false,
			Draft::Manual => !self.notified && s.focus_id() == Some(self.pane),
			Draft::Composer | Draft::Gone => true,
		}
	}
}

fn connected(s: &Session, host: hosts::HostId) -> bool {
	if host == hosts::LOCAL {
		cfg!(hosts)
	} else {
		s.host(host).is_some_and(|h| h.link.client().is_some())
	}
}

/// A bracketed terminal agent can take text alone. A shell with bracketed
/// paste on isn't a chat, and a picture needs paste events.
fn accepts(pane: &Pane, share: &ShareData) -> bool {
	!agents::exited(pane)
		&& (super::surface::attaches(pane)
			|| (share.files.is_empty()
				&& pane.is_agent()
				&& pane
					.term
					.as_ref()
					.is_some_and(|term| term.screen().bracketed_paste())))
}

/// Where a share goes.
#[derive(Clone, Copy)]
enum To {
	/// A new chat.
	New,
	/// The chat in this pane.
	Chat(u64),
}

/// The chooser's row for a new chat.
struct NewChat {
	/// The agent's icon.
	card:  Card,
	/// The same compact directory label as an open chat.
	place: String,
}

impl NewChat {
	/// `None` where no agent can start: without an agent command, or on a
	/// phone no host is connected to.
	fn of(app: &Tern) -> Option<Self> {
		let session = &app.session;
		let command = session.settings.agent_command.trim();
		let host = session.current_host();
		if command.is_empty() || phone::greets(app) || !connected(session, host) {
			return None;
		}
		let dir = session.start_dir();
		let place = match session.focused().filter(|p| p.dir.path == dir) {
			Some(pane) => session.place(pane),
			None => Place::of(&dir, &Session::shell_home(host), None),
		};
		Some(Self {
			card:  Card {
				pane:    0,
				program: Program::of_line(command),
				icon:    None,
				glyph:   None,
				mark:    None,
				still:   true,
			},
			place: place.label,
		})
	}
}

/// The chooser's native surface. The listbox owns its selection and rows.
enum Chooser {
	/// The phone sheet's page.
	Sheet(NodeId),
	/// The dialog and its keyboard-navigable list.
	Dialog(DialogHandle, ListboxHandle),
}

/// A chat the share can go to.
struct Chat {
	/// The session's stable identity, independent of its heading.
	space:   u64,
	/// Its pane.
	pane:    u64,
	/// Its program's icon.
	card:    Card,
	/// What it is called.
	title:   String,
	/// Where it works.
	place:   String,
	/// Its session's name (and host's, while several hosts have sessions).
	session: String,
	/// It is on screen.
	on:      bool,
}

/// Another app shared `share` with Tern: asks which chat it goes to.
pub fn received(app: &mut Tern, share: &ShareData) {
	if share.is_empty() {
		return;
	}
	tracing::info!(files = share.files.len(), text = share.text.is_some(), "shared with Tern");
	join(&mut app.received.share, share);
	// A phone client takes the shell its width calls for first, which no
	// render may have applied yet (Tern launched for the share).
	if phone::client(app) {
		phone::apply(app);
	}
	app.received.opened += 1;
	let opened = app.received.opened;
	dismiss(app);
	let title = tr!("stage.received.attach_to_a_chat").into_owned();
	let sub = subject(&app.received.share);
	if phone::on(app) {
		let spec = Spec::new(title)
			.sub(sub)
			.dismiss(Dismiss::Cancel)
			.at(Detent::Medium)
			.class("rc-sheet")
			.on_close(move |app| dropped(app, opened));
		phone_sheet::open(app, spec, |app, parts| {
			app.ui
				.on_action(parts.page, move |doc, &Choose(to): &Choose| {
					super::defer(doc, move |app| choose(app, opened, to));
					true
				});
			app.received.chooser = Some(Chooser::Sheet(parts.page));
		});
	} else {
		let body = app.ui.body();
		let dialog = stencil_kit::Dialog::new(title)
			.subtitle(sub)
			.dismiss_on_backdrop()
			.on_close(move |doc| crate::view::defer(doc, move |app| dropped(app, opened)))
			.open(&mut app.ui, body);
		app.ui.add_class(dialog.card, "rc-dialog");
		app.ui
			.attach_component_sheets(dialog.body, "tn-received", &[RECEIVED]);
		let list = Listbox::new(Vec::new())
			.class("rc-list")
			.initial_selection(true)
			.virtual_rows(false)
			.mount(&mut app.ui, dialog.body);
		app.ui
			.attach_component_sheets(list.root, "tn-received-list", &[
				stencil_kit::LISTBOX_SHEET,
				RECEIVED,
			]);
		app.ui.on(dialog.card, EventKind::KeyDown, move |doc, ev| {
			if doc.attr(list.root, "hidden").is_none() && list.key(doc, ev, ListboxQuery::Empty) {
				ev.prevent();
			}
		});
		app.ui
			.on_action(list.root, move |doc, action: &ListboxAction| {
				if let ListboxAction::Activate(i, _) = *action
					&& let Some(&to) = doc
						.state::<Destinations>(list.root)
						.and_then(|d| d.0.get(i))
				{
					super::defer(doc, move |app| choose(app, opened, to));
				}
				true
			});
		app.received.chooser = Some(Chooser::Dialog(dialog, list));
	}
	app.render();
}

/// Adds `share` to the one `waiting`: its files, and its text on lines of
/// their own.
fn join(waiting: &mut ShareData, share: &ShareData) {
	waiting.files.extend_from_slice(&share.files);
	if let Some(text) = &share.text {
		match &mut waiting.text {
			Some(before) => {
				before.push('\n');
				before.push_str(text);
			},
			none => *none = Some(text.clone()),
		}
	}
}

/// Whether `url` is [`SHARE_URL`]: the share it stands for arrives as
/// [`received`]'s event, so it asks for nothing.
pub fn open_url(url: &str) -> bool {
	url == SHARE_URL
}

/// What `share` is called: its file's name, or how many there are; without
/// files, its text's first line.
fn subject(share: &ShareData) -> String {
	match share.files.as_slice() {
		[] => {
			let text = share.text.as_deref().unwrap_or_default();
			text.lines().next().unwrap_or_default().to_owned()
		},
		[one] => super::upload::name_of(one),
		files => tr!("stage.received.pictures", count = files.len()),
	}
}

/// Every chat that takes the share, by session (the one on screen first,
/// then the switcher's order), each session's in its tabs' order with the
/// chat on screen leading.
fn chats(s: &Session, share: &ShareData) -> Vec<Chat> {
	let focus = s.focus_id();
	let front = focus.and_then(|id| s.pane_tab(id)).map(|t| t.space);
	let mut spaces: Vec<_> = s.spaces.iter().collect();
	spaces.sort_by_key(|space| Some(space.id) != front);
	let hosts = spaces
		.first()
		.is_some_and(|first| spaces.iter().any(|sp| host_of(sp.id) != host_of(first.id)));
	let mut chats = Vec::new();
	for space in spaces {
		if !connected(s, host_of(space.id)) {
			continue;
		}
		let session = match s.host(host_of(space.id)).filter(|_| hosts) {
			Some(host) => {
				tr!("stage.received.session_on_host", session = &space.name, host = &host.name)
			},
			None => space.name.clone(),
		};
		for tab in s.tabs.iter().filter(|t| t.space == space.id) {
			for id in tab.root.leaves() {
				let Some(p) = s.pane(id).filter(|p| accepts(p, share)) else {
					continue;
				};
				chats.push(Chat {
					space:   space.id,
					pane:    id,
					card:    Card { mark: None, ..Card::of(s, p) },
					title:   p.label(),
					place:   s.place(p).label,
					session: session.clone(),
					on:      focus == Some(id),
				});
			}
		}
	}
	// Its session is first: leading the list, the chat on screen leads it.
	if let Some(at) = chats.iter().position(|c| c.on) {
		let on = chats.remove(at);
		chats.insert(0, on);
	}
	chats
}

struct Choose(To);

fn sheet(
	ui: &mut Document,
	page: NodeId,
	new: Option<&NewChat>,
	chats: &[Chat],
	headed: bool,
	waiting: Option<&str>,
) {
	let groups = chats.chunk_by(|a, b| a.space == b.space);
	ui!(retain ui, page =>
		<div>
			if let Some(text) = waiting { <p class="pw-none">{text}</p> }
			if let Some(new) = new { {|doc, parent| new_group(doc, parent, new)} }
			for group in groups, key = group[0].space {
				<div>
					if headed { <h3 class="ps-section">{&group[0].session}</h3> }
					{|doc, parent| chat_group(doc, parent, group)}
				</div>
			}
		</div>
	);
}

fn new_group(ui: &mut Document, parent: NodeId, new: &NewChat) -> NodeId {
	let title = tr!("stage.received.new_chat");
	let group = ui!(retain ui, parent =>
		<div class="ps-group" role="group" aria-label={title.as_ref()}/>
	);
	let deck = Deck { cards: vec![new.card], ..Deck::default() };
	ui.reconcile_children(
		group,
		std::iter::once((group, 0_u64, ())),
		|doc, parent, _, ()| {
			let row = phone_switch::item(doc, parent, &deck, &title, &new.place, false, false);
			doc.on(row, EventKind::Click, |doc, ev| {
				doc.emit(ev.current, Choose(To::New));
			});
			row
		},
		|doc, row, _, ()| {
			phone_switch::patch_item(doc, row, &deck, &title, &new.place, false, false);
		},
	);
	group
}

fn chat_group(ui: &mut Document, parent: NodeId, chats: &[Chat]) -> NodeId {
	let group = ui!(retain ui, parent =>
		<div class="ps-group" role="group" aria-label={chats[0].session.as_str()}/>
	);
	ui.reconcile_children(
		group,
		chats.iter().map(|c| (group, c.pane, c)),
		|doc, parent, &pane, chat| {
			let deck = Deck { cards: vec![chat.card], ..Deck::default() };
			let row = phone_switch::item(doc, parent, &deck, &chat.title, &chat.place, chat.on, false);
			doc.on(row, EventKind::Click, move |doc, ev| {
				doc.emit(ev.current, Choose(To::Chat(pane)));
			});
			row
		},
		|doc, row, _, chat| {
			let deck = Deck { cards: vec![chat.card], ..Deck::default() };
			phone_switch::patch_item(doc, row, &deck, &chat.title, &chat.place, chat.on, false);
		},
	);
	group
}

/// The listbox activates a source index, not a row's position on screen.
struct Destinations(Vec<To>);

fn dialog_rows(
	ui: &mut Document,
	body: NodeId,
	list: ListboxHandle,
	new: Option<NewChat>,
	chats: Vec<Chat>,
	headed: bool,
	waiting: Option<&str>,
) {
	ui!(retain ui, body => <p class="rc-none" hidden={waiting.is_none()}>{waiting}</p>);
	ui.set_attr(list.root, "hidden", waiting.is_some());
	let mut destinations = ui
		.state_mut::<Destinations>(list.root)
		.map(|d| std::mem::take(&mut d.0))
		.unwrap_or_default();
	let listed = destinations.iter().any(|to| matches!(to, To::Chat(_)));
	destinations.clear();
	// ↵ goes to the chat on screen, not to the new one above it.
	let on = chats
		.iter()
		.position(|c| c.on)
		.filter(|_| !listed)
		.map(|at| at + usize::from(new.is_some()));
	let mut cards = Vec::with_capacity(chats.len() + 1);
	let mut rows = Vec::with_capacity(chats.len() + 1);
	if let Some(new) = new {
		destinations.push(To::New);
		cards.push(new.card);
		rows.push(ListboxRow {
			label: tr!("stage.received.new_chat").into_owned(),
			detail: new.place,
			key: Some(0),
			..ListboxRow::default()
		});
	}
	for chat in chats {
		destinations.push(To::Chat(chat.pane));
		cards.push(chat.card);
		rows.push(ListboxRow {
			group: if headed { chat.session } else { String::new() },
			label: chat.title,
			detail: chat.place,
			selected: chat.on,
			key: Some(chat.pane),
			..ListboxRow::default()
		});
	}
	list.set_rows(ui, rows, "");
	if let Some(on) = on {
		list.select_source(ui, on, ListboxReveal::Nearest);
	}
	for (index, row) in list.shown_nodes(ui) {
		if let Some(lead) = ui.children(row).first().copied() {
			ui.remove_attr(lead, "hidden");
			let deck = Deck { cards: vec![cards[index]], ..Deck::default() };
			ui!(patch ui, lead => <span class="ck-ic">{deck::IconStack(&deck)}</span>);
		}
	}
	ui.set_state(list.root, Destinations(destinations));
}

/// Shows the chat `to` names, started when it is a new one, and puts the
/// share in its prompt.
fn choose(app: &mut Tern, opened: u64, to: To) {
	if opened != app.received.opened || app.received.chooser.is_none() {
		return;
	}
	let pane = match to {
		To::New => {
			if NewChat::of(app).is_none() {
				return;
			}
			let command = app.session.settings.agent_command.clone();
			let cwd = app.session.start_dir();
			app.session
				.new_agent(cwd, command, Some(AgentPlacement::NewTab))
		},
		To::Chat(id) => {
			if !connected(&app.session, host_of(id))
				|| !app
					.session
					.pane(id)
					.is_some_and(|p| accepts(p, &app.received.share))
			{
				return;
			}
			app.session.focus(id);
			id
		},
	};
	let Some(recipient) = app.session.pane(pane) else {
		return;
	};
	if agents::exited(recipient) {
		let reason = recipient
			.error
			.clone()
			.unwrap_or_else(|| tr!("cli.plugins_ops_agents.agent_has_exited").into_owned());
		super::attach::failed(app, &subject(&app.received.share), &reason);
		return;
	}
	let share = std::mem::take(&mut app.received.share);
	dismiss(app);
	hold(app, pane, share);
}

/// Puts `text` in agent block `pane`'s prompt as a draft, unsent, as soon as
/// its composer takes one: a new block's program may still be starting.
pub(super) fn draft(app: &mut Tern, pane: u64, text: String) {
	app.received.opened += 1;
	hold(app, pane, ShareData { text: Some(text), ..ShareData::default() });
	hand_over(app);
}

/// Holds `share` for `pane`'s composer ([`hand_over`]).
fn hold(app: &mut Tern, pane: u64, share: ShareData) {
	let Some(recipient) = app.session.pane(pane) else {
		return;
	};
	let target = DraftTarget::capture(recipient);
	// A chat reads one paste event at a time: two shares go to it as one.
	if let Some(held) = app.received.held.iter_mut().find(|h| h.pane == pane) {
		join(&mut held.share, &share);
		held.notified = false;
	} else {
		app.received.held.push(Held {
			id: app.received.opened,
			pane,
			target,
			share,
			notified: false,
		});
	}
	app.session.wake_pane(pane);
	app.render();
}

/// Check again on the deferred turn: a dialog may have opened or the pane
/// may have changed since the screen reaction.
fn hand_over(app: &mut Tern) {
	let mut index = 0;
	while index < app.received.held.len() {
		let held = &mut app.received.held[index];
		match held.state(&app.session) {
			Draft::Composer => deliver(app, index),
			Draft::Gone => {
				let held = app.received.held.remove(index);
				received(app, &held.share);
				let host = host_of(held.pane);
				let why = if connected(&app.session, host) {
					tr!("cli.plugins_ops_agents.agent_has_exited")
				} else {
					tr!("cli.session_hosts.the_host_is_not_connected")
				};
				super::attach::failed(app, &subject(&held.share), &why);
			},
			Draft::Manual if !held.notified && app.session.focus_id() == Some(held.pane) => {
				held.notified = true;
				let id = held.id;
				stencil_kit::toast_action(
					&mut app.ui,
					stencil_kit::ToastLevel::Info,
					&tr!("stage.received.paste_when_ready"),
					"",
					&tr!("stage.ask.paste"),
					"",
					move |doc| super::defer(doc, move |app| paste_shared(app, id)),
				);
				index += 1;
			},
			_ => index += 1,
		}
	}
}

/// A terminal with no composer signal keeps its action after the toast
/// expires. Bind the action to this share, not to whatever arrives next.
pub(super) fn manual(app: &Tern, pane: u64) -> Option<u64> {
	app.received
		.held
		.iter()
		.find(|h| h.pane == pane && h.notified)
		.map(|h| h.id)
}

pub(super) fn paste_shared(app: &mut Tern, id: u64) {
	let Some(index) = app.received.held.iter().position(|h| h.id == id) else {
		return;
	};
	let held = &mut app.received.held[index];
	if app.session.focus_id() == Some(held.pane) && held.state(&app.session) == Draft::Manual {
		deliver(app, index);
	}
}

/// Puts one share into its chosen prompt, unsent.
fn deliver(app: &mut Tern, index: usize) {
	let Held { pane, share, .. } = app.received.held.remove(index);
	if !share.files.is_empty() {
		if app.session.pane(pane).is_some_and(super::surface::attaches) {
			return super::attach::shared(app, pane, &share.files, share.text.as_deref());
		}
		// Files go to another machine first and their paths come later: the
		// text goes ahead of them, apart from the first.
		if let Some(text) = &share.text {
			super::ask::shared_text(app, pane, &format!("{text} "));
		}
		super::window::paste_files(app, pane, share.files);
		return;
	}
	if let Some(text) = &share.text {
		super::ask::shared_text(app, pane, text);
	}
}

/// Closes the chooser on screen, if any.
fn dismiss(app: &mut Tern) {
	match app.received.chooser.take() {
		Some(Chooser::Sheet(_)) => phone_sheet::close(app),
		Some(Chooser::Dialog(dialog, _)) => dialog.close(&mut app.ui),
		None => {},
	}
}

/// Chooser `opened` was dismissed (Cancel, Esc, the scrim): the share goes
/// with it, unless a later one reopened it.
fn dropped(app: &mut Tern, opened: u64) {
	if app.received.opened == opened {
		app.received.share = ShareData::default();
		app.received.chooser = None;
	}
}

#[cfg(all(test, hosts))]
mod tests {
	use super::*;
	use crate::{
		plugins::cx::agents::tests::{attach, feed, fixture},
		settings::Settings,
	};

	fn app() -> Tern {
		let settings = Settings {
			agent_command: "env PRIVATE=hidden agent --flag".into(),
			..Settings::default()
		};
		Tern::new(Session::new(settings, std::env::temp_dir(), true))
	}

	fn link() -> ShareData {
		ShareData { text: Some("https://example.org".into()), ..ShareData::default() }
	}

	fn select(app: &mut Tern, to: To) {
		choose(app, app.received.opened, to);
	}

	#[test]
	fn a_login_question_never_takes_the_share_automatically() {
		let mut app = app();
		received(&mut app, &link());
		let destination = NewChat::of(&app).expect("new chat");
		assert_eq!(destination.place, app.session.place(app.session.focused().unwrap()).label);
		select(&mut app, To::New);
		let id = app.session.focus_id().unwrap();
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(b"\x1b[?2004hSign in: ");
		let input = attach(&mut app.session, id, screen);
		hand_over(&mut app);
		assert!(input.lock().is_empty());
		let share = manual(&app, id).expect("the terminal offers Paste");
		feed(&mut app.session, id, b"\r\n> ");
		hand_over(&mut app);
		assert!(input.lock().is_empty());
		paste_shared(&mut app, share);
		paste_shared(&mut app, share);
		assert_eq!(&*input.lock(), b"https://example.org");
		assert!(manual(&app, id).is_none());
	}

	#[test]
	fn an_existing_chat_takes_the_draft_once_after_its_dialog_closes() {
		let mut app = app();
		let id = app
			.session
			.new_agent(std::env::temp_dir(), "omp".into(), None);
		let input = fixture(&mut app.session, id);
		feed(&mut app.session, id, b"\x1b[?5522h\x1b_tsp;f;{\"sf\":\"s:1\",\"s\":100,\"ops\":[[\"add\",\"login\",\"layer\",null,{\"id\":\"login\",\"k\":\"col\"}]]}\x1b\\");
		received(&mut app, &link());
		select(&mut app, To::Chat(id));
		hand_over(&mut app);
		assert!(input.lock().is_empty());
		assert!(manual(&app, id).is_none());
		feed(&mut app.session, id, b"\x1b_tsp;f;{\"sf\":\"s:1\",\"s\":101,\"ops\":[[\"del\",\"login\"],[\"focus\",\"k.line/input\"]]}\x1b\\");
		hand_over(&mut app);
		hand_over(&mut app);
		assert_eq!(&*input.lock(), b"https://example.org");
	}

	#[test]
	fn a_text_only_agent_is_offered_and_rechecked_for_text_only() {
		let mut app = app();
		let id = app
			.session
			.new_agent(std::env::temp_dir(), "agent".into(), None);
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(b"\x1b[?2004h");
		attach(&mut app.session, id, screen);
		let picture = ShareData { files: vec!["one.png".into()], ..link() };
		assert!(chats(&app.session, &picture).is_empty());
		assert_eq!(chats(&app.session, &link()).len(), 1);
		received(&mut app, &picture);
		select(&mut app, To::Chat(id));
		assert_eq!(app.received.share, picture);
		assert!(app.received.chooser.is_some());
	}

	#[test]
	fn a_failed_launch_returns_the_selection_to_the_chooser() {
		let mut app = app();
		received(&mut app, &link());
		select(&mut app, To::New);
		let id = app.session.focus_id().unwrap();
		app.session.pane_mut(id).unwrap().error = Some("launch failed".into());
		hand_over(&mut app);
		assert_eq!(app.received.share, link());
		assert!(app.received.chooser.is_some());
		assert!(app.received.held.is_empty());
	}

	#[test]
	fn a_disconnected_destination_cannot_take_the_share() {
		let mut app = app();
		received(&mut app, &link());
		let host = app.session.stage_host("me@example.com").expect("a host");
		app.session.new_space_on(host, None);
		assert_eq!(app.session.current_host(), host);
		assert!(NewChat::of(&app).is_none());
		select(&mut app, To::New);
		assert_eq!(app.received.share, link());
		assert!(app.received.chooser.is_some());
	}
}
