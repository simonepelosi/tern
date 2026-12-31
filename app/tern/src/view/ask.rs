//! Requests that need a yes, confirmed in native message boxes.
//!
//! Closing what [`super::guard`] asks about is confirmed in a dialog Tern
//! draws instead ([`close`]): it names programs by their labels, whose Nerd
//! Font icons the system's message box font lacks. So is pairing with a host
//! ([`pair`]): Android has no message box, and a tablet's wide layout asks
//! there too.
//!
//! A clipboard write under [`Settings::clipboard_write`] Ask, an OSC 8
//! hyperlink under [`Settings::hyperlinks`] Ask, a paste [`crate::paste`]
//! holds back, quitting processes from a task-manager block
//! ([`super::procs`]), quitting what [`super::guard`] asks about,
//! restarting a tab's programs under new resource limits ([`limit`]),
//! releasing a cloud machine or stopping a send to cloud ([`super::cloud`]),
//! a discovery's sign-ins and machine ([`discover_sign_ins`],
//! [`discard_discovery`]), erasing browser blocks' website data
//! ([`clear_web_data`], [`delete_profile`]), and resuming an omp session a
//! `tern://` link from outside Tern asks for ([`resume_session`]).
//! Each message box's answer runs `answer` with what it asked.
//!
//! Every message box Tern shows goes through [`message_box_then`]: a Linux
//! window, and any window whose system has none to show (Android), draws it
//! as an alert over the panel instead. What a close or quit asks goes through
//! [`message_box_once`], so asking to close again opens no second question.
//! Only [`super::hangs`] asks the system first everywhere
//! ([`system_box_then`]).
//!
//! [`Settings::clipboard_write`]: crate::settings::Settings::clipboard_write
//! [`Settings::hyperlinks`]: crate::settings::Settings::hyperlinks

use std::{
	borrow::Cow,
	cell::{Cell, RefCell},
	rc::Rc,
};

use stencil_i18n::tr;
use stencil_kit::{CheckAction, Checkbox, Dialog, DialogHandle, Side};
use stencil_term::ClipboardTarget;
use stencil_ui::{Document, EventKind, Key, NodeId, ui};
use stencil_webview::{WebDocument as _, WebProfile};
use stencil_window::system::{DialogResult, MessageBox, MessageKind};
use tern_icons::Icon;

use super::{
	Tern, guard,
	reactive::{self, Change, Phase, Reaction},
};
use crate::{
	limits::Limits,
	paste::{self, Paste, Target},
	session::{
		Clip, Pane,
		hosts::{self, CloseFate, HostId},
	},
	settings::Permission,
};

/// The installer the shell calls once, after the mounts and before the
/// first frame: the questions the window asks in native message boxes and
/// in a dialog over the panel.
pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.regions.panel;
	reactive::install::<AskView>(&mut app.ui, owner, ());
}

/// The panel's render-phase view ([`sync`]): the questions show over the
/// panel ([`close`]'s dialog), so the reaction hangs off it.
struct AskView;

impl Reaction for AskView {
	type Props = ();

	const PHASE: Phase = Phase::Dialogs;

	fn react(app: &mut Tern, _owner: NodeId, _props: &(), _change: Change) {
		sync(app);
	}
}

/// What a question lies over: the panel, or the whole screen on a phone,
/// whose open drawer slides the panel away with the window card.
const fn over(app: &Tern) -> NodeId {
	if super::phone::on(app) {
		app.ui.body()
	} else {
		app.regions.panel
	}
}

/// Characters of copied text a confirmation shows.
const PREVIEW: usize = 300;

/// The questions waiting for an answer.
#[derive(Default)]
pub struct Asks {
	/// The panes with a copy question open.
	copying: Vec<u64>,
	/// The questions [`message_box_once`] has open.
	once:    Vec<Once>,
	/// The close question on screen ([`close`]).
	closing: Option<DialogHandle>,
	/// The pairing question on screen ([`pair`]).
	#[cfg(native)]
	pairing: Option<DialogHandle>,
}

/// What a message box's answer runs.
type Then = Box<dyn FnOnce(&mut Tern, DialogResult)>;

/// A question open until it is answered ([`message_box_once`]).
struct Once {
	/// The blocks it is about, sorted (none: the window).
	blocks: Vec<u64>,
	/// Its title: what it asks about them.
	title:  Option<String>,
	/// What its answer runs: what the newest request asked for.
	then:   Then,
}

/// What a message box asks.
enum Ask {
	/// Pane `pane`'s program would put `clip` on the clipboard or its text
	/// on the primary selection (`target`).
	Copy {
		/// The pane.
		pane:   u64,
		/// Where it goes.
		target: ClipboardTarget,
		/// What it copied.
		clip:   Clip,
	},
	/// A hyperlink to `url` opens with `open` (button 0) or copies (1).
	Link {
		/// The link.
		url:  String,
		/// Opens it.
		open: Box<dyn FnOnce(&mut Tern)>,
	},
	/// A paste into the focused pane and, while it broadcasts, the other
	/// terminals of its tab ([`paste_all`]).
	Paste {
		/// Each pane with its paste as [`paste::prepare`] left it, the
		/// focused pane first.
		pastes:  Vec<(u64, Paste)>,
		/// The clipboard's other flavors ([`Tern::paste_into`]).
		flavors: Vec<(String, Vec<u8>)>,
	},
	/// The caption of files pasted into pane `pane` ([`caption`]): button 0
	/// pastes `text`, its control codes already made harmless.
	#[cfg(native)]
	Caption {
		/// The pane.
		pane: u64,
		/// The caption.
		text: String,
	},
	/// Ending processes: button 0 quits them (button 1 force quits them
	/// where the box offers both), expanded only once confirmed.
	Quit {
		/// The machine they run on.
		host:    HostId,
		/// The processes.
		targets: super::procs::Targets,
		/// Button 0 force quits (the box asked about forcing).
		force:   bool,
	},
	/// Giving tab `tab` limits `limits`, which restarts its programs:
	/// button 0 does.
	Limit {
		/// The tab.
		tab:    u64,
		/// Its new limits.
		limits: Limits,
	},
	/// Quitting Tern: button 0 quits.
	QuitTern,
	/// Erasing the website data `profile` names: button 0 erases it.
	ClearWebData(WebProfile),
	/// Deleting the website data profile the user made named this, with
	/// its data: button 0 deletes it.
	DeleteProfile(String),
	/// Disconnecting from cloud host `host` discards machine `machine`:
	/// button 0 discards it.
	#[cfg(desktop)]
	Discard {
		/// The host.
		host:    HostId,
		/// The machine's id at cloud.stencil.so.
		machine: String,
	},
	/// Stopping the running send to cloud: button 0 stops it.
	#[cfg(desktop)]
	StopCloud,
	/// Sending tab `tab` stops its programs here: button 0 sends it.
	#[cfg(desktop)]
	SendPrograms {
		/// The tab.
		tab: u64,
	},
	/// Returning the cloud tab: discard (0), keep paused (1), cancel (2).
	#[cfg(desktop)]
	BringBack { tab: u64 },
	/// The cloud job's omp panes are mid-turn.
	#[cfg(desktop)]
	CloudBusy,
	/// A discovery of checkout `root`'s environment needs the model
	/// sign-ins: button 0 sends them this time and starts it.
	#[cfg(desktop)]
	DiscoverSignIns {
		/// The checkout.
		root: std::path::PathBuf,
		/// The discovery fixes a failed build.
		fix:  bool,
	},
	/// The sheet saved a discovery's draft: button 0 discards its machine
	/// `sandbox`, button 1 keeps it.
	#[cfg(desktop)]
	DiscardDiscovery {
		/// The machine's sandbox.
		sandbox: String,
	},
	/// A `tern://omp` link resumes omp session file `file` in a new tab on
	/// host `host`: button 0 does.
	#[cfg(desktop)]
	Resume {
		/// The host.
		host: HostId,
		/// The session file.
		file: String,
	},
}

/// Asks about the clipboard writes programs made under Ask
/// ([`crate::session::Outbox::take_copy_asks`]). A pane with a question open
/// has its later writes dropped, so what is confirmed is what was shown.
pub fn sync(app: &mut Tern) {
	for (pane, target, clip) in app.session.out.take_copy_asks() {
		if app.asks.copying.contains(&pane) {
			continue;
		}
		let name = app.session.pane(pane).map_or_default(Pane::label);
		let what = match target {
			ClipboardTarget::Clipboard => tr!("stage.ask.clipboard"),
			ClipboardTarget::PrimarySelection => tr!("stage.ask.primary_selection"),
		};
		let question = MessageBox {
			kind:     MessageKind::Warning,
			title:    Some(tr!("stage.ask.allow_copy").into_owned()),
			message:  tr!(
				"stage.ask.wants_to_replace_the",
				name = AsRef::<str>::as_ref(&name),
				what = AsRef::<str>::as_ref(&what),
			),
			detail:   Some(preview(&clip.text)),
			buttons:  vec![
				tr!("stage.ask.copy").into_owned(),
				tr!("stage.ask.don_t_copy").into_owned(),
			],
			default:  1,
			cancel:   Some(1),
			checkbox: None,
		};
		app.asks.copying.push(pane);
		ask(app, question, Ask::Copy { pane, target, clip });
	}
}

/// Opens the OSC 8 hyperlink `url` with `open` as
/// [`Settings::hyperlinks`](crate::settings::Settings::hyperlinks) says:
/// at once, after confirming its URL (which can copy it instead), or never.
pub fn hyperlink(app: &mut Tern, url: &str, open: impl FnOnce(&mut Tern) + 'static) {
	match app.session.settings.hyperlinks {
		Permission::Allow => open(app),
		Permission::Deny => {},
		Permission::Ask => {
			let question = MessageBox {
				kind:     MessageKind::Question,
				title:    Some(tr!("stage.ask.hyperlink_activated").into_owned()),
				message:  tr!("stage.ask.open_this_link").into_owned(),
				detail:   Some(paste::replace_controls(url)),
				buttons:  vec![
					tr!("stage.ask.open").into_owned(),
					tr!("stage.ask.copy_link").into_owned(),
					tr!("stage.ask.cancel").into_owned(),
				],
				default:  0,
				cancel:   Some(2),
				checkbox: None,
			};
			ask(app, question, Ask::Link { url: url.to_owned(), open: Box::new(open) });
		},
	}
}

/// Pastes the clipboard's `text` (and its other `flavors`,
/// [`Tern::paste_into`]) into pane `pane` through
/// [`Settings::paste`](crate::settings::Settings::paste), confirming what
/// [`paste::prepare`] holds back. While the tab broadcasts input, the text
/// goes to its other shown terminals too, each prepared for its own
/// program; one question covers them all, asking what the riskiest asks.
pub fn paste(app: &mut Tern, pane: u64, text: &str, flavors: Vec<(String, Vec<u8>)>) {
	let panes = std::iter::once(pane).chain(super::broadcast::peers(app, pane));
	let pastes = prepare_pastes(app, panes, text);
	confirm_pastes(app, pastes, flavors);
}

/// A share goes only to the chat chosen for it, even in a broadcasting tab.
#[cfg(native)]
pub(super) fn shared_text(app: &mut Tern, pane: u64, text: &str) {
	let pastes = prepare_pastes(app, std::iter::once(pane), text);
	confirm_pastes(app, pastes, Vec::new());
}

fn prepare_pastes(app: &Tern, panes: impl Iterator<Item = u64>, text: &str) -> Vec<(u64, Paste)> {
	let actions = &app.session.settings.paste;
	panes
		.filter_map(|id| {
			let screen = app.session.pane(id)?.term.as_ref()?.screen();
			let target = Target { at_prompt: screen.at_prompt(), bracketed: screen.bracketed_paste() };
			Some((id, paste::prepare(text, actions, target)))
		})
		.collect()
}

fn confirm_pastes(app: &mut Tern, pastes: Vec<(u64, Paste)>, flavors: Vec<(String, Vec<u8>)>) {
	let question = if pastes
		.iter()
		.any(|(_, p)| matches!(p, Paste::Dangerous { .. }))
	{
		dangerous_paste(&[tr!("stage.ask.sanitize_and_paste"), tr!("stage.ask.paste_anyway")])
	} else if pastes.iter().any(|(_, p)| matches!(p, Paste::Large(_))) {
		large_paste()
	} else {
		paste_all(app, pastes, flavors, 0);
		return;
	};
	ask(app, question, Ask::Paste { pastes, flavors });
}

/// Pastes `text`, the caption of files just pasted into pane `pane`, into
/// that pane alone ([`Tern::paste_caption`]) through the paste settings, as
/// [`paste`] does. Where it goes in as input, its control codes only ever go
/// sanitized: the question about them offers no Paste anyway.
#[cfg(native)]
pub fn caption(app: &mut Tern, pane: u64, text: &str) {
	let Some(screen) = app
		.session
		.pane(pane)
		.and_then(|p| p.term.as_ref())
		.map(stencil_term::Terminal::screen)
	else {
		return;
	};
	if !Pane::brackets_caption(screen) {
		shared_text(app, pane, text);
		return;
	}
	let target = Target { at_prompt: screen.at_prompt(), bracketed: true };
	let (question, text) = match paste::prepare(text, &app.session.settings.paste, target) {
		Paste::Ready(text) => {
			app.paste_caption(pane, &text);
			return;
		},
		Paste::Dangerous { sanitized, .. } => {
			(dangerous_paste(&[tr!("stage.ask.sanitize_and_paste")]), sanitized)
		},
		Paste::Large(text) => (large_paste(), text),
	};
	ask(app, question, Ask::Caption { pane, text });
}

/// Asks about a paste that holds control codes, offering `choices` and
/// Cancel.
fn dangerous_paste(choices: &[Cow<'static, str>]) -> MessageBox {
	paste_question(
		&tr!("stage.ask.the_text_to_paste_holds_control_codes"),
		&tr!("stage.ask.a_program_that_does_not_expect_them"),
		choices,
	)
}

/// Asks about a paste longer than [`paste::LARGE`]: Paste or Cancel.
fn large_paste() -> MessageBox {
	paste_question(
		&tr!("stage.ask.the_text_to_paste_is_very_large"),
		&tr!("stage.ask.pasting_this_much_into_a_shell_can"),
		&[tr!("stage.ask.paste")],
	)
}

/// Asks whether to allow a paste, for the reason `message` and `detail` give,
/// offering `choices` and Cancel.
fn paste_question(message: &str, detail: &str, choices: &[Cow<'static, str>]) -> MessageBox {
	MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.ask.allow_paste").into_owned()),
		message:  message.to_owned(),
		detail:   Some(detail.to_owned()),
		buttons:  choices
			.iter()
			.cloned()
			.chain([tr!("stage.ask.cancel")])
			.map(String::from)
			.collect(),
		default:  0,
		cancel:   Some(choices.len()),
		checkbox: None,
	}
}

/// The buttons before Cancel that a paste question about `pastes` shows
/// ([`paste`]): Sanitize and Paste anyway, or Paste.
fn paste_choices(pastes: &[(u64, Paste)]) -> usize {
	if pastes
		.iter()
		.any(|(_, p)| matches!(p, Paste::Dangerous { .. }))
	{
		2
	} else {
		1
	}
}

/// Pastes each of `pastes` into its pane, `button` choosing a dangerous
/// one's sanitized text (0) or its text as it is. The focused pane, first,
/// alone takes the clipboard's other `flavors`; a pane left with nothing
/// to paste gets nothing.
fn paste_all(
	app: &mut Tern,
	pastes: Vec<(u64, Paste)>,
	flavors: Vec<(String, Vec<u8>)>,
	button: usize,
) {
	let mut flavors = Some(flavors);
	for (id, prepared) in pastes {
		let text = match prepared {
			Paste::Ready(text) | Paste::Large(text) => text,
			Paste::Dangerous { sanitized, .. } if button == 0 => sanitized,
			Paste::Dangerous { text, .. } => text,
		};
		let rest = flavors.take();
		if text.is_empty() && rest.is_none() {
			continue;
		}
		app.paste_into(id, &text, rest.unwrap_or_default());
	}
}

/// Asks whether to quit `targets` (id, name) on host `host`, or with
/// `force` to force quit them: Quit (SIGTERM), Force Quit (SIGKILL) or
/// Cancel; a force question offers only Force Quit and Cancel.
pub fn quit(app: &mut Tern, host: HostId, targets: super::procs::Targets, force: bool) {
	let verb = if force {
		tr!("stage.ask.force_quit")
	} else {
		tr!("stage.ask.quit")
	};
	// A remote host's processes are named with it: the same id here is
	// another process.
	let on = app
		.session
		.host(host)
		.filter(|h| !h.is_local())
		.map_or_default(|h| tr!("stage.ask.on", h_name = AsRef::<str>::as_ref(&h.name)));
	let message = match targets.one() {
		Some((pid, name)) => format!("{verb} “{name}” ({pid}){on}?"),
		None => tr!(
			"stage.ask.quit_processes",
			verb = AsRef::<str>::as_ref(&verb),
			many_len = targets.count(),
			on = AsRef::<str>::as_ref(&on),
		),
	};
	let own = hosts::on_this_machine(host).then(std::process::id);
	let detail = if own.is_some_and(|own| targets.holds(own)) {
		tr!("stage.ask.this_is_tern_itself_this_window_closes")
	} else if force {
		tr!("stage.ask.they_end_at_once_without_saving_anything")
	} else {
		tr!("stage.ask.they_are_asked_to_quit_and_may")
	};
	let buttons = if force {
		vec![tr!("stage.ask.force_quit_2").into_owned(), tr!("stage.ask.cancel").into_owned()]
	} else {
		vec![
			tr!("stage.ask.quit").into_owned(),
			tr!("stage.ask.force_quit_2").into_owned(),
			tr!("stage.ask.cancel").into_owned(),
		]
	};
	let cancel = buttons.len() - 1;
	let question = MessageBox {
		kind: MessageKind::Warning,
		title: Some(if force {
			tr!("stage.ask.force_quit_question").into_owned()
		} else {
			tr!("stage.ask.quit_question").into_owned()
		}),
		message,
		detail: Some(detail.into_owned()),
		buttons,
		default: 0,
		cancel: Some(cancel),
		checkbox: None,
	};
	ask(app, question, Ask::Quit { host, targets, force });
}

/// What closing `target` does to the window's programs, host by host:
/// nothing to say of anything but a window that closes for good.
fn fate_of(app: &Tern, target: guard::Target) -> CloseFate {
	if target == guard::Target::Window && super::windows::close_ends_sessions(app) {
		app.session.close_fate()
	} else {
		CloseFate::default()
	}
}

/// `names` of other viewers ([`CloseFate`]) in a row, a window without one
/// as another window.
fn viewers(names: &[String]) -> String {
	let names: Vec<String> = names
		.iter()
		.map(|name| {
			if name.is_empty() {
				tr!("stage.ask.another_window").into_owned()
			} else {
				name.clone()
			}
		})
		.collect();
	names.join(", ")
}

/// Asks whether to close `targets` (one, or the tabs picked together),
/// whose `running` programs (labels) would end, in an alert over the
/// panel: Close (⏎) closes them all, Cancel (Esc) none. A question still
/// open gives way to this one.
///
/// A window others view says whether its programs run on for them or end
/// under them ([`fate_of`]). Once more ends than it said as the answer
/// comes (who kept the programs left), it asks again.
pub fn close(app: &mut Tern, targets: Vec<guard::Target>, running: &[String]) {
	let Some(&target) = targets.first() else {
		return;
	};
	let what = match (target, targets.len()) {
		(guard::Target::Pane(_) | guard::Target::PaneThenWindow(_), 1) => String::from("block"),
		(guard::Target::Tab(_), 1) => String::from("tab"),
		(guard::Target::Space(_), 1) => String::from("session"),
		(guard::Target::Window, _) => String::from("window"),
		(guard::Target::Pane(_) | guard::Target::PaneThenWindow(_), n) => format!("{n} blocks"),
		(guard::Target::Tab(_), n) => format!("{n} tabs"),
		(guard::Target::Space(_), n) => format!("{n} sessions"),
	};
	let message = match running {
		[] => None,
		[one] => Some(tr!("stage.ask.is_running", one = AsRef::<str>::as_ref(&one))),
		many => Some(tr!("stage.ask.programs_running", many_len = many.len())),
	};
	// The last window leaves programs in the daemon, if one is attached.
	let window = target == guard::Target::Window;
	let quitting = window && !super::windows::close_ends_sessions(app);
	let keeps = quitting && app.session.attached();
	let fate = fate_of(app, target);
	let ends = if window && !quitting {
		guard::blocks(app, target)
			.into_iter()
			.filter(|&id| fate.ends.contains(&hosts::host_of(id)))
			.filter_map(|id| app.session.pane(id))
			.any(Pane::runs_program)
	} else {
		!keeps && !running.is_empty()
	};
	let mut details: Vec<String> = Vec::new();
	if keeps {
		details.push(tr!("stage.ask.keeps_programs").into_owned());
	} else if fate.stays.is_empty() || !fate.ends.is_empty() {
		let end = if ends {
			tr!("stage.ask.programs_end")
		} else {
			tr!("stage.ask.shells_end")
		};
		details.push(end.into_owned());
	}
	if !fate.stays.is_empty() {
		details.push(if fate.ends.is_empty() && !fate.keeping.is_empty() {
			let who = viewers(&fate.keeping);
			tr!("stage.ask.viewed_keeps", who = &who)
		} else {
			let names: Vec<&str> = fate
				.stays
				.iter()
				.filter_map(|&id| app.session.host(id))
				.map(|host| host.name.as_str())
				.collect();
			let host = names.join(", ");
			tr!("stage.ask.host_keeps", host = &host)
		});
	}
	if !fate.losing.is_empty() {
		let who = viewers(&fate.losing);
		details.push(tr!("stage.ask.viewed_ends", who = &who));
	}
	let detail = details.join(" ");
	if let Some(open) = app.asks.closing.take() {
		open.close(&mut app.ui);
	}
	let scope = over(app);
	let opt_out = (cfg!(desktop) && keeps).then(|| Rc::new(Cell::new(false)));
	let checked = opt_out.clone();
	let handle = Dialog::new(tr!("stage.ask.close", what = AsRef::<str>::as_ref(&what)))
		.alert()
		.icon(if ends { Icon::Warn } else { Icon::Info })
		.danger(ends)
		.primary(tr!("stage.ask.close_action"), move |doc| {
			let (targets, fate) = (targets.clone(), fate.clone());
			let skip = checked.as_ref().is_some_and(|on| on.get());
			crate::view::defer(doc, move |app| {
				if let Some(open) = app.asks.closing.take() {
					open.close(&mut app.ui);
				}
				if fate_of(app, target).exceeds(&fate) {
					let running = guard::running(app, target);
					close(app, targets, &running);
					app.render();
					return;
				}
				for target in targets {
					guard::perform(app, target);
				}
				if skip {
					super::windows::quit::opt_out(app);
				}
				app.render();
			});
		})
		.on_close(|doc| crate::view::defer(doc, |app| app.asks.closing = None))
		.body(move |ui, body| {
			ui!(retain ui, body =>
				<div class="tn-ask">
					if let Some(message) = message { <p class="tn-ask-msg">{message}</p> }
					<p class="fm-help">{detail}</p>
				</div>
			);
		})
		.open(&mut app.ui, scope);
	if let Some(on) = opt_out {
		draw_checkbox(&mut app.ui, handle, quit_checkbox(), move |checked| on.set(checked));
	}
	app.asks.closing = Some(handle);
}

/// Asks whether to give tab `tab` resource limits `limits`, which restarts
/// its `running` programs (labels, at least one): Restart or Cancel.
pub fn limit(app: &mut Tern, tab: u64, limits: Limits, running: &[String]) {
	let goal = if limits.is_none() {
		tr!("stage.ask.remove_the_limits")
	} else {
		tr!("stage.ask.apply_the_limits")
	};
	let (message, ends) = match running {
		[one] => (
			tr!(
				"stage.ask.restart_to",
				one = AsRef::<str>::as_ref(&one),
				goal = AsRef::<str>::as_ref(&goal),
			),
			tr!("stage.ask.it_ends"),
		),
		many => (
			tr!(
				"stage.ask.restart_programs_count",
				many_len = many.len(),
				goal = AsRef::<str>::as_ref(&goal),
			),
			tr!("stage.ask.they_end"),
		),
	};
	let list = if running.len() > 1 {
		format!("{}\n\n", running.join("\n"))
	} else {
		String::new()
	};
	let question = MessageBox {
		kind: MessageKind::Warning,
		title: Some(tr!("stage.ask.restart_programs").into_owned()),
		message,
		detail: Some(tr!("stage.ask.restart_detail", list = &list, ends = &ends)),
		buttons: vec![tr!("stage.ask.restart").into_owned(), tr!("stage.ask.cancel").into_owned()],
		default: 0,
		cancel: Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::Limit { tab, limits });
}

/// Only offered on a daemon-backed desktop quit, including a last-window close.
fn quit_checkbox() -> (String, bool) {
	(tr!("stage.ask.don_t_ask_again").into_owned(), false)
}

/// Asks whether to quit Tern while the window's `running` programs (labels)
/// are busy ([`guard::quit`]): Quit or Cancel. Programs on this machine
/// keep running in its daemon, unless it runs them itself.
pub fn quit_tern(app: &mut Tern, running: &[String]) {
	let message = match running {
		[] => tr!("stage.ask.quit_tern").into_owned(),
		[one] => tr!("stage.ask.quit_tern_is_running", one = AsRef::<str>::as_ref(&one)),
		many => tr!("stage.ask.quit_with_programs", many_len = many.len()),
	};
	let keeps = app.session.attached();
	let detail = if keeps {
		tr!("stage.ask.programs_keep_running_in_the_background_reopening")
	} else {
		tr!("stage.ask.programs_on_this_machine_end_at_once")
	};
	let question = MessageBox {
		kind: MessageKind::Warning,
		title: Some(tr!("stage.ask.quit_tern").into_owned()),
		message,
		detail: Some(detail.into_owned()),
		buttons: vec![tr!("stage.ask.quit").into_owned(), tr!("stage.ask.cancel").into_owned()],
		default: 0,
		cancel: Some(1),
		checkbox: (cfg!(desktop) && keeps).then(quit_checkbox),
	};
	message_box_once(app, &[], question, |app, result| answer(app, Ask::QuitTern, &result));
}

/// Asks whether to disconnect from cloud host `host`, which discards
/// machine `machine` (called `name`): Discard or Cancel.
#[cfg(desktop)]
pub fn discard(app: &mut Tern, host: HostId, machine: String, name: &str) {
	let question = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.ask.discard_machine").into_owned()),
		message:  format!(
			"Disconnecting discards {name}: the machine and everything on it that isn't pushed is \
			 deleted."
		),
		detail:   None,
		buttons:  vec![
			tr!("stage.ask.discard_machine_2").into_owned(),
			tr!("stage.ask.cancel").into_owned(),
		],
		default:  1,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::Discard { host, machine });
}

/// Asks whether to stop sending to cloud `name`: Stop or Keep Going.
#[cfg(desktop)]
pub fn stop_cloud(app: &mut Tern, name: &str) {
	let question = MessageBox {
		kind:     MessageKind::Question,
		title:    Some(tr!("stage.ask.stop_sending_to_cloud").into_owned()),
		message:  tr!(
			"stage.ask.stop_sending_to_cloud_its_cloud_machine",
			name = AsRef::<str>::as_ref(&name),
		),
		detail:   None,
		buttons:  vec![tr!("stage.ask.stop").into_owned(), tr!("stage.ask.keep_going").into_owned()],
		default:  1,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::StopCloud);
}

/// Asks whether to send tab `tab`, whose `programs` stop here and start
/// fresh on the machine: Send or Cancel.
#[cfg(desktop)]
pub fn send_programs(app: &mut Tern, tab: u64, programs: &[String]) {
	let question = MessageBox {
		kind:     MessageKind::Question,
		title:    Some(tr!("stage.ask.send_to_cloud").into_owned()),
		message:  tr!("stage.ask.these_stop_here_and_start_fresh_on").into_owned(),
		detail:   Some(programs.join("\n")),
		buttons:  vec![tr!("stage.ask.send").into_owned(), tr!("stage.ask.cancel").into_owned()],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::SendPrograms { tab });
}

/// Asks once how to retain the machine after its tab comes home.
#[cfg(desktop)]
pub fn bring_back(app: &mut Tern, tab: u64, name: &str) {
	let question = MessageBox {
		kind:     MessageKind::Question,
		title:    Some(tr!("stage.ask.bring_back_from_cloud").into_owned()),
		message:  tr!("stage.ask.bring_back", name = AsRef::<str>::as_ref(&name)),
		detail:   None,
		buttons:  vec![
			tr!("stage.ask.bring_back_and_discard_the_machine").into_owned(),
			tr!("stage.ask.bring_back_and_keep_it_paused").into_owned(),
			tr!("stage.ask.cancel").into_owned(),
		],
		default:  0,
		cancel:   Some(2),
		checkbox: None,
	};
	ask(app, question, Ask::BringBack { tab });
}

/// Asks whether to send now while `count` omp sessions are mid-turn, or
/// wait until they finish: Send Now or Wait.
#[cfg(desktop)]
pub fn cloud_busy(app: &mut Tern, count: usize) {
	let message = if count == 1 {
		tr!("stage.ask.omp_is_still_working_send_now_or").into_owned()
	} else {
		tr!("stage.ask.busy_omp_sessions", count = count)
	};
	let question = MessageBox {
		kind: MessageKind::Question,
		title: Some(tr!("stage.ask.send_to_cloud_2").into_owned()),
		message,
		detail: Some(tr!("stage.ask.sending_now_ends_the_turn_where_it").into_owned()),
		buttons: vec![tr!("stage.ask.send_now").into_owned(), tr!("stage.ask.wait").into_owned()],
		default: 1,
		cancel: Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::CloudBusy);
}

/// Asks whether to send the model sign-ins to the machine that discovers
/// checkout `root`'s environment (`fix`: its last build failed), since they
/// don't go by default: Send sign-ins or Cancel.
#[cfg(desktop)]
pub fn discover_sign_ins(app: &mut Tern, root: std::path::PathBuf, fix: bool) {
	let question = MessageBox {
		kind:     MessageKind::Question,
		title:    Some(tr!("stage.ask.set_up_cloud_environment").into_owned()),
		message:  tr!("stage.ask.discover_consent").into_owned(),
		detail:   None,
		buttons:  vec![
			tr!("stage.ask.send_sign_ins").into_owned(),
			tr!("stage.ask.cancel").into_owned(),
		],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::DiscoverSignIns { root, fix });
}

/// Asks whether to discard discovery machine `sandbox` (called `name`)
/// now that its draft is saved: Discard or Keep.
#[cfg(desktop)]
pub fn discard_discovery(app: &mut Tern, sandbox: String, name: &str) {
	let question = MessageBox {
		kind:     MessageKind::Question,
		title:    Some(tr!("stage.ask.discard_the_discovery_machine").into_owned()),
		message:  tr!("stage.ask.discard_discovery_detail", name = name),
		detail:   None,
		buttons:  vec![tr!("stage.ask.discard").into_owned(), tr!("stage.ask.keep").into_owned()],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::DiscardDiscovery { sandbox });
}

/// Asks whether to erase the cookies, storage and caches of the website
/// data store `profile` names (`label`, as the profile chip calls it):
/// Clear or Cancel.
pub fn clear_web_data(app: &mut Tern, profile: WebProfile, label: &str) {
	let question = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.ask.clear_website_data").into_owned()),
		message:  tr!(
			"stage.ask.clear_the_cookies_storage_and_caches_of",
			label = AsRef::<str>::as_ref(&label),
		),
		detail:   Some(tr!("stage.ask.clear_data_detail").into_owned()),
		buttons:  vec![tr!("stage.ask.clear").into_owned(), tr!("stage.ask.cancel").into_owned()],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::ClearWebData(profile));
}

/// Asks whether to delete the website data profile the user made named
/// `name`, with its data ([`super::webdata::delete_profile`]): Delete or
/// Cancel.
pub fn delete_profile(app: &mut Tern, name: &str) {
	let question = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.ask.delete_profile").into_owned()),
		message:  tr!(
			"stage.ask.delete_the_profile_and_its_cookies_storage",
			name = AsRef::<str>::as_ref(&name),
		),
		detail:   Some(tr!("stage.ask.delete_profile_detail").into_owned()),
		buttons:  vec![tr!("stage.ask.delete").into_owned(), tr!("stage.ask.cancel").into_owned()],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::DeleteProfile(name.to_owned()));
}

/// Asks whether to resume omp session file `file` in a new tab on host
/// `host` (named `on`): Resume or Cancel, Cancel the default.
///
/// A `tern://omp` link from outside Tern asks for it
/// ([`super::session_link`]) with a file on another host or outside omp's
/// sessions folder.
#[cfg(desktop)]
pub fn resume_session(app: &mut Tern, host: HostId, file: String, on: &str) {
	let question = MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.ask.resume_omp_session").into_owned()),
		message:  tr!("stage.ask.resume_this_omp_session_in_a_new", on = AsRef::<str>::as_ref(&on)),
		detail:   Some(tr!("stage.ask.resume_link_detail", file = paste::replace_controls(&file))),
		buttons:  vec![tr!("stage.ask.resume").into_owned(), tr!("stage.ask.cancel").into_owned()],
		default:  1,
		cancel:   Some(1),
		checkbox: None,
	};
	ask(app, question, Ask::Resume { host, file });
}

/// Asks whether to pair with the host pairing link `link` names, in an
/// alert over the panel: Pair (⏎) or Cancel (Esc). A question still open
/// gives way to this one.
///
/// The link reached Tern from outside it (the system opened it, the desktop
/// scanner read it); the question shows its name, address and host key.
/// Pairing trusts the key, saves the host and connects with this device's
/// keys ([`super::pair::pair`]).
#[cfg(native)]
pub fn pair(app: &mut Tern, link: crate::daemon::remote::pair::Link) {
	let name = paste::replace_controls(&link.name);
	let mut facts =
		vec![tr!("stage.ask.address", link_spec = stencil_i18n::Arg::display(&(link.spec())),)];
	if !link.addrs.is_empty() {
		let addrs: Vec<String> = link.addrs.iter().map(ToString::to_string).collect();
		facts.push(tr!(
			"stage.ask.network",
			addrs_join = stencil_i18n::Arg::display(&(addrs.join(", "))),
		));
	}
	facts.push(tr!(
		"stage.ask.host_key",
		link_fingerprint = stencil_i18n::Arg::display(&link.fingerprint),
	));
	let detail = tr!(
		"stage.ask.pairing_detail",
		facts = facts.join("\n"),
		name = &name,
		user = paste::replace_controls(&link.user)
	);
	if let Some(open) = app.asks.pairing.take() {
		open.close(&mut app.ui);
	}
	let scope = over(app);
	let handle = Dialog::new(tr!("stage.ask.pair_with", name = AsRef::<str>::as_ref(&name)))
		.alert()
		.icon(Icon::Smartphone)
		.primary(tr!("stage.ask.pair"), move |doc| {
			let link = link.clone();
			crate::view::defer(doc, move |app| {
				if let Some(open) = app.asks.pairing.take() {
					open.close(&mut app.ui);
				}
				super::pair::pair(app, &link);
				app.render();
			});
		})
		.on_close(|doc| crate::view::defer(doc, |app| app.asks.pairing = None))
		.body(move |ui, body| {
			ui!(retain ui, body =>
				<div class="tn-ask">
					<p class="fm-help tn-ask-detail">{detail}</p>
				</div>
			);
		})
		.open(&mut app.ui, scope);
	app.asks.pairing = Some(handle);
}

/// Shows `question`, whose answer runs [`answer`] with `ask`.
fn ask(app: &mut Tern, question: MessageBox, ask: Ask) {
	message_box_then(app, question, move |app, result| answer(app, ask, &result));
}

/// A message box to ask with. The default button of a warning is taken to
/// lose something (Quit, Delete), and is red where Tern draws it, unless the
/// question is [`Question::safe`].
pub struct Question {
	message: MessageBox,
	/// The default button keeps the user's work.
	safe:    bool,
}

impl Question {
	/// A warning whose default button is the way to lose nothing: Save, before
	/// closing.
	pub const fn safe(message: MessageBox) -> Self {
		Self { message, safe: true }
	}
}

impl From<MessageBox> for Question {
	fn from(message: MessageBox) -> Self {
		Self { message, safe: false }
	}
}

/// Whether a question of [`message_box_once`] is open in window `app`.
pub fn any_open(app: &Tern) -> bool {
	!app.asks.once.is_empty()
}

/// Asks `question` about `blocks` (none: about the window) unless the same
/// one about them is open. Returns whether it opened one.
///
/// An open question goes on as the newest request says: closing a block and
/// then its tab asks once, and the answer closes the tab.
pub fn message_box_once(
	app: &mut Tern,
	blocks: &[u64],
	question: impl Into<Question>,
	then: impl FnOnce(&mut Tern, DialogResult) + 'static,
) -> bool {
	let question = question.into();
	let mut blocks = blocks.to_vec();
	blocks.sort_unstable();
	let title = question.message.title.clone();
	let then: Then = Box::new(then);
	if let Some(open) = app
		.asks
		.once
		.iter_mut()
		.find(|open| open.blocks == blocks && open.title == title)
	{
		open.then = then;
		return false;
	}
	app.asks
		.once
		.push(Once { blocks: blocks.clone(), title: title.clone(), then });
	message_box_then(app, question, move |app: &mut Tern, result| {
		let open = &mut app.asks.once;
		if let Some(at) = open
			.iter()
			.position(|open| open.blocks == blocks && open.title == title)
		{
			let asked = open.swap_remove(at);
			(asked.then)(app, result);
		}
	});
	true
}

/// Shows `question` in the system's message box; its answer runs `then`.
///
/// A Linux window asks in an alert Tern draws instead ([`drawn`]): a
/// `zenity` or `kdialog` box is a window of its own (`zenity` 4 takes no
/// parent, a Wayland window has none to give), which can open behind Tern's.
/// So does any other window whose system has no box to show, Android's
/// included ([`system_box_then`]).
pub fn message_box_then(
	app: &mut Tern,
	question: impl Into<Question>,
	then: impl FnOnce(&mut Tern, DialogResult) + 'static,
) {
	if cfg!(target_os = "linux") && app.system.attached() {
		drawn(app, question.into(), then);
	} else {
		system_box_then(app, question, then);
	}
}

/// [`message_box_then`] for a window that may not draw any more: a Linux one
/// asks in the system's message box too. Without one Tern draws the question,
/// so `then` never sees [`DialogResult::Unshown`].
pub fn system_box_then(
	app: &mut Tern,
	question: impl Into<Question>,
	then: impl FnOnce(&mut Tern, DialogResult) + 'static,
) {
	let question = question.into();
	app.system
		.message_box_then(question.message.clone(), move |app: &mut Tern, result| {
			if matches!(result, DialogResult::Unshown) {
				drawn(app, question, then);
			} else {
				then(app, result);
			}
		});
}

/// A message box Tern draws ([`drawn`]) until it is answered.
struct Drawn {
	/// The alert, once open.
	handle:  Cell<Option<DialogHandle>>,
	/// The checkbox's state (false without one).
	checked: Cell<bool>,
	/// What runs with the answer; the first answer takes it.
	then:    RefCell<Option<Then>>,
}

impl Drawn {
	/// Closes the alert (already closed when dismissed) and answers
	/// `button`.
	fn answer(&self, doc: &mut Document, button: usize) {
		if let Some(handle) = self.handle.take() {
			handle.close(doc);
		}
		let Some(then) = self.then.borrow_mut().take() else {
			return;
		};
		let checked = self.checked.get();
		crate::view::defer(doc, move |app| {
			then(app, DialogResult::Message { button, checked });
			app.render();
		});
	}
}

/// Asks `question` in an alert over the panel, as the system's message box
/// would: its default button is the primary action (⏎), its cancel button
/// answers Esc (the default does without one), the other buttons line up
/// before them, and a title heads the message where it has one.
fn drawn(app: &mut Tern, question: Question, then: impl FnOnce(&mut Tern, DialogResult) + 'static) {
	let Question { message, safe } = question;
	let MessageBox { kind, title, message, detail, buttons, default, cancel, checkbox } = message;
	// `&` marks a Windows access key.
	let mut labels: Vec<String> = buttons
		.into_iter()
		.map(|b| {
			if b.contains('&') {
				b.replace('&', "")
			} else {
				b
			}
		})
		.collect();
	if labels.is_empty() {
		labels.push(tr!("stage.ask.ok").into_owned());
	}
	let default = default.min(labels.len() - 1);
	let cancel = cancel.filter(|&c| c < labels.len());
	let then: Then = Box::new(then);
	let state = Rc::new(Drawn {
		handle:  Cell::new(None),
		checked: Cell::new(checkbox.as_ref().is_some_and(|(_, on)| *on)),
		then:    RefCell::new(Some(then)),
	});
	let (heading, text) = match title {
		Some(title) if title != message => (title, Some(message)),
		_ => (message, None),
	};
	let warns = matches!(kind, MessageKind::Warning | MessageKind::Error);
	let primary = Rc::clone(&state);
	let dismissed = Rc::clone(&state);
	let mut dialog = Dialog::new(heading)
		.alert()
		.icon(match kind {
			MessageKind::Warning | MessageKind::Error => Icon::Warn,
			MessageKind::Question => Icon::Help,
			MessageKind::Info | MessageKind::None => Icon::Info,
		})
		.danger(warns && !safe && cancel != Some(default))
		.primary(labels[default].clone(), move |doc| primary.answer(doc, default))
		.on_close(move |doc| dismissed.answer(doc, cancel.unwrap_or(default)));
	dialog = match cancel.filter(|&c| c != default) {
		Some(c) => dialog.cancel(labels[c].clone()),
		None => dialog.no_cancel(),
	};
	for (index, label) in labels.into_iter().enumerate() {
		if index != default && Some(index) != cancel {
			let chosen = Rc::clone(&state);
			dialog = dialog.button(label, Side::Trail, move |doc| chosen.answer(doc, index));
		}
	}
	let dialog = dialog.body(move |ui, body| {
		ui!(retain ui, body =>
			<div class="tn-ask">
				if let Some(text) = text { <p class="tn-ask-msg">{text}</p> }
				if let Some(detail) = detail { <p class="fm-help tn-ask-detail">{detail}</p> }
			</div>
		);
	});
	let scope = over(app);
	let handle = dialog.open(&mut app.ui, scope);
	state.handle.set(Some(handle));
	if let Some(checkbox) = checkbox {
		draw_checkbox(&mut app.ui, handle, checkbox, move |on| state.checked.set(on));
	}
}

/// Mount after opening so the alert's default button keeps initial focus.
/// Space toggles the box; Return still answers the question.
fn draw_checkbox(
	ui: &mut Document,
	dialog: DialogHandle,
	(label, on): (String, bool),
	changed: impl Fn(bool) + 'static,
) {
	let check = Checkbox::<()>::default()
		.label(label)
		.checked(on)
		.render(ui, dialog.body);
	ui.add_class(check.root, "tn-ask-check");
	ui.on_event(check.root, EventKind::KeyDown, move |doc, ev| {
		if ev.key == Some(Key::Enter)
			&& !ev.mods.primary
			&& !ev.mods.secondary
			&& !ev.mods.alt
			&& let Some(button) = dialog.primary
		{
			ev.prevent();
			ev.stop();
			doc.click(button);
		}
	});
	ui.on_action::<CheckAction>(check.root, move |_, &CheckAction::Changed(on)| {
		changed(on);
		true
	});
}

/// The message box asking `ask` answered `result`.
fn answer(app: &mut Tern, ask: Ask, result: &DialogResult) {
	if let Ask::Copy { pane, .. } = ask {
		app.asks.copying.retain(|p| *p != pane);
	}
	let DialogResult::Message { button, checked } = *result else {
		return;
	};
	match ask {
		Ask::Copy { target: ClipboardTarget::Clipboard, clip, .. } if button == 0 => {
			super::copy(app, clip);
		},
		Ask::Copy { target: ClipboardTarget::PrimarySelection, clip, .. } if button == 0 => {
			app.ui.set_primary_selection(clip.text);
		},
		Ask::Link { open, .. } if button == 0 => open(app),
		Ask::Link { url, .. } if button == 1 => app.ui.copy(url),
		Ask::Paste { pastes, flavors } if button < paste_choices(&pastes) => {
			paste_all(app, pastes, flavors, button);
		},
		#[cfg(native)]
		Ask::Caption { pane, text } if button == 0 => app.paste_caption(pane, &text),
		Ask::Quit { host, targets, force } => {
			let signal = match (force, button) {
				(false, 0) => stencil_os::process::Signal::Terminate,
				(false, 1) | (true, 0) => stencil_os::process::Signal::Kill,
				_ => return,
			};
			super::procs::confirmed(app, host, targets, signal);
		},
		Ask::Limit { tab, limits } if button == 0 => app.session.limit_tab(tab, limits),
		Ask::QuitTern if button == 0 => super::windows::quit::confirmed(app, checked),
		Ask::ClearWebData(profile) if button == 0 => app.ui.clear_web_data(&profile),
		Ask::DeleteProfile(name) if button == 0 => super::webdata::delete_profile(app, &name),
		#[cfg(desktop)]
		Ask::Discard { host, machine } if button == 0 => {
			super::cloud::discarded(app, host, &machine);
		},
		#[cfg(desktop)]
		Ask::StopCloud if button == 0 => super::cloud::stop(app),
		#[cfg(desktop)]
		Ask::SendPrograms { tab } if button == 0 => super::cloud::send(app, tab),
		#[cfg(desktop)]
		Ask::BringBack { tab } if button < 2 => super::cloud::return_tab(app, tab, button == 0),
		#[cfg(desktop)]
		Ask::CloudBusy => super::cloud::busy_answered(app, button == 0),
		#[cfg(desktop)]
		Ask::DiscoverSignIns { root, fix } if button == 0 => {
			super::cloud::start_discovery(app, root, fix);
		},
		#[cfg(desktop)]
		Ask::Resume { host, file } if button == 0 => {
			super::session_link::resume_confirmed(app, host, &file);
		},
		#[cfg(desktop)]
		Ask::DiscardDiscovery { sandbox } => {
			if button == 0 {
				super::cloud::discard_discovery(app, &sandbox);
			} else {
				super::cloud::keep_discovery(app);
			}
		},
		_ => return,
	}
	app.render();
}

/// The start of copied `text` as a confirmation shows it, its control codes
/// visible, and how long it is.
fn preview(text: &str) -> String {
	let count = text.chars().count();
	let shown = paste::replace_controls(&text.chars().take(PREVIEW).collect::<String>());
	if count > PREVIEW {
		tr!("stage.ask.truncated_preview", shown = AsRef::<str>::as_ref(&shown), count = count)
	} else {
		shown
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		session::{Running, Session},
		settings::{ConfirmClose, Settings},
		view::commands::Command,
	};

	/// A window under `policy` whose focused pane runs `sleep 300`.
	fn sleeping(policy: ConfirmClose) -> Tern {
		let settings =
			Settings { shell: String::from("/bin/sh"), confirm_close: policy, ..Default::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let pane = app.session.focus_id().expect("a pane");
		let pane = app.session.pane_mut(pane).expect("the pane");
		pane.commands.running =
			Some(Running { line: String::from("sleep 300"), started: web_time::Instant::now() });
		assert!(pane.runs_program());
		app
	}

	#[cfg(desktop)]
	#[test]
	fn a_phone_warning_keeps_its_destructive_action_legible_in_light_mode() {
		use stencil_ui::{color::Rgba, css::Property};

		use crate::settings::ThemePref;

		let mut app = sleeping(ConfirmClose::RunningPrograms);
		app.session.settings.theme = ThemePref::Light;
		app.apply_theme(false);
		app.ui.set_viewport(390.0, 844.0, 3.0);
		super::super::phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone shell");
		Command::ClosePane.run(&mut app);
		app.render();
		app.ui.update(0.0);
		let [button] = app
			.ui
			.query_all(".mdl-alert .mdl-go.bad")
			.expect("a selector")[..]
		else {
			panic!("one destructive action");
		};
		let computed = &app.ui.node(button).style().computed;
		let ink = computed.color(Property::Color);
		let tint = computed.color(Property::BackgroundColor);
		// The phone button's translucent tint over a white sheet.
		let bg = Rgba::WHITE
			.premultiply()
			.lerp(tint.with_alpha(1.0).premultiply(), tint.a());
		let contrast = ink
			.to_rgba8()
			.rgb()
			.contrast(bg.unpremultiply().to_rgba8().rgb());
		assert!(contrast >= 4.5, "warning button contrast {contrast:.2}:1 < 4.5:1");
	}

	#[test]
	#[cfg(native)]
	fn closing_another_tab_with_the_phone_drawer_open_keeps_the_alert_on_screen() {
		let mut app = sleeping(ConfirmClose::RunningPrograms);
		let target = app.session.tab().expect("busy tab").id;
		let other = app.session.new_space(Some(String::from("Other")));
		app.ui.set_viewport(390.0, 844.0, 3.0);
		super::super::phone::Script::Phone(None)
			.run(&mut app)
			.expect("the phone client");
		super::super::phone::open(&mut app);
		for now in [0.0, 1000.0] {
			stencil_window::update(&mut app, now);
		}
		assert!(app.ui.rect_now(app.regions.panel).raw().x > 0.0, "the drawer shifted the panel");
		assert_eq!(guard::close(&mut app, guard::Target::Tab(target)), guard::Closing::Asking);
		for now in [1100.0, 2000.0] {
			stencil_window::update(&mut app, now);
		}

		let alert = app.asks.closing.expect("close confirmation");
		let viewport = app.ui.viewport;
		for node in [alert.card, alert.primary.expect("Close button")] {
			let rect = app.ui.rect_now(node).raw();
			assert!(
				rect.w > 0.0
					&& rect.h > 0.0
					&& rect.x >= 0.0
					&& rect.y >= 0.0
					&& rect.x + rect.w <= viewport.w
					&& rect.y + rect.h <= viewport.h,
				"close confirmation must fit in the phone viewport: {rect:?}"
			);
		}
		let cancel = app.ui.query_all(".mdl-cancel").expect("Cancel selector")[0];
		assert!(app.ui.click(cancel));
		app.drain_deferred();
		assert!(app.asks.closing.is_none());
		assert!(app.session.tab_by_id(target).is_some(), "Cancel keeps the busy tab");
		assert_eq!(app.session.space, other, "Cancel stays in the current session");
	}

	/// Closing a busy block asks in a dialog Tern draws, never the system's
	/// message box: a repeated request leaves one question on screen that
	/// keeps the keys while the window renders (the program printing), Esc
	/// keeps the block running, ↓/↑ move between Cancel and Close, ⏎ (focus
	/// starts on Close) ends it.
	#[test]
	fn closing_a_busy_block_asks_in_a_dialog_tern_draws() {
		let mut app = sleeping(ConfirmClose::RunningPrograms);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		let pane = app.session.focus_id().expect("a pane");
		// A dialog still drawn for its exit (`--leave-modal`) asks nothing.
		let questions = |app: &Tern| {
			let layers = app.ui.query_all(".mdl-layer").expect("selector");
			layers
				.into_iter()
				.filter(|&l| !app.ui.is_exiting(l))
				.count()
		};
		let press = |app: &mut Tern, key, primary| {
			let mods = stencil_ui::Modifiers { primary, ..Default::default() };
			let event = stencil_ui::InputEvent::KeyDown {
				key,
				mods,
				repeat: false,
				physical: Default::default(),
			};
			app.ui.handle_input(event);
			app.drain_deferred();
		};
		let focused = |app: &Tern| app.ui.focused().map(|f| app.ui.text_content(f));
		for _ in 0..2 {
			Command::ClosePane.run(&mut app);
		}
		assert_eq!((questions(&app), app.system.dialogs().count()), (1, 0));
		assert!(app.ui.query_all(".tn-ask-check").unwrap().is_empty());
		app.render();
		assert_eq!(focused(&app).as_deref(), Some("Close"), "a render leaves focus on Close");

		press(&mut app, stencil_ui::Key::Escape, false);
		assert_eq!(questions(&app), 0);
		assert!(app.session.pane(pane).is_some_and(Pane::runs_program), "Esc keeps it");
		assert!(!app.close_window, "Esc keeps the window too");

		Command::ClosePane.run(&mut app);
		app.render();
		press(&mut app, stencil_ui::Key::Left, false);
		assert_eq!(focused(&app).as_deref(), Some("Cancel"), "← goes to Cancel, beside it");
		press(&mut app, stencil_ui::Key::Left, false);
		assert_eq!(focused(&app).as_deref(), Some("Cancel"), "← stops at the first button");
		press(&mut app, stencil_ui::Key::Right, false);
		assert_eq!(focused(&app).as_deref(), Some("Close"), "→ goes back to Close");
		press(&mut app, stencil_ui::Key::Enter, false);
		assert_eq!(questions(&app), 0);
		assert!(app.session.pane(pane).is_none(), "Close ends it");
		assert_eq!(app.close_window, cfg!(desktop), "one confirmation covers the entire close");
	}

	#[cfg(desktop)]
	fn attached_sleeping(policy: ConfirmClose) -> (Tern, crate::daemon::client::Client) {
		use stencil_thread::Wake;

		use crate::daemon::{
			client::{self, Welcome},
			identity::Identity,
			wire,
		};

		let mut app = sleeping(policy);
		let (client, _sent) = client::recording(wire::VERSION, None);
		app.session.attach(client.clone(), Welcome {
			ids:      1,
			layout:   None,
			identity: Identity::local(),
			conn:     1,
			build:    None,
			version:  wire::VERSION,
			plugins:  None,
			window:   Some(String::new()),
		});
		app.session.set_wake(Wake::Noop);
		let pane = app.session.focus_id().expect("a pane");
		app.session
			.pane_mut(pane)
			.expect("the pane")
			.commands
			.running =
			Some(Running { line: String::from("sleep 300"), started: web_time::Instant::now() });
		(app, client)
	}

	#[cfg(desktop)]
	#[test]
	fn only_confirming_a_checked_quit_opts_out() {
		for (button, checked) in [(1, true), (0, false), (0, true)] {
			let (mut app, _client) = attached_sleeping(ConfirmClose::Always);
			Command::Quit.run(&mut app);
			let id = app.system.dialogs().next().expect("Quit question");
			let result = DialogResult::Message { button, checked };
			stencil_window::system::answer_dialog(&mut app, id, result);
			assert_eq!(app.quit, button == 0);
			assert_eq!(app.session.settings.confirm_quit, !(button == 0 && checked));
			assert_eq!(app.session.settings.confirm_close, ConfirmClose::Always);
		}
	}

	#[cfg(desktop)]
	#[test]
	fn the_window_checkbox_only_takes_effect_on_close() {
		for confirm in [false, true] {
			let (mut app, _client) = attached_sleeping(ConfirmClose::RunningPrograms);
			app.ui.set_viewport(960.0, 640.0, 1.0);
			app.render();
			assert_eq!(guard::close(&mut app, guard::Target::Window), guard::Closing::Asking);
			let dialog = app.asks.closing.expect("window question");
			assert_eq!(app.ui.focused(), dialog.primary);
			let check = app.ui.query_all(".tn-ask-check").unwrap()[0];
			assert!(app.ui.click(check));
			app.drain_deferred();
			assert!(app.session.settings.confirm_quit);
			let copy_on_select = !app.session.settings.copy_on_select;
			if confirm {
				// A save from another window may arrive after the dialog
				// opens, before this window gets another sync.
				let mut other = sleeping(ConfirmClose::RunningPrograms);
				other.session.settings.copy_on_select = copy_on_select;
				crate::settings::publish(&other.session.settings);
				assert!(app.ui.click(dialog.primary.expect("Close")));
			} else {
				app.ui.handle_input(stencil_ui::InputEvent::KeyDown {
					key:      Key::Escape,
					mods:     Default::default(),
					repeat:   false,
					physical: Default::default(),
				});
			}
			app.drain_deferred();
			assert!(app.asks.closing.is_none());
			assert_eq!(app.close_window, confirm);
			assert_eq!(app.session.settings.confirm_quit, !confirm);
			if confirm {
				assert_eq!(app.session.settings.copy_on_select, copy_on_select);
			}
			assert_eq!(app.session.settings.confirm_close, ConfirmClose::RunningPrograms);
		}
	}

	#[cfg(desktop)]
	#[test]
	fn the_drawn_quit_question_only_offers_to_skip_when_programs_survive() {
		for attached in [false, true] {
			let mut app = if attached {
				attached_sleeping(ConfirmClose::RunningPrograms).0
			} else {
				sleeping(ConfirmClose::RunningPrograms)
			};
			app.ui.set_viewport(960.0, 640.0, 1.0);
			app.render();
			Command::Quit.run(&mut app);
			let id = app.system.dialogs().next().expect("Quit question");
			stencil_window::system::answer_dialog(&mut app, id, DialogResult::Unshown);
			let checks = app.ui.query_all(".tn-ask-check").unwrap();
			assert_eq!(checks.len(), usize::from(attached));
			if attached {
				app.ui.focus(checks[0]);
				for key in [Key::Space, Key::Enter] {
					app.ui.handle_input(stencil_ui::InputEvent::KeyDown {
						key,
						mods: Default::default(),
						repeat: false,
						physical: Default::default(),
					});
					app.ui.handle_input(stencil_ui::InputEvent::KeyUp {
						key,
						mods: Default::default(),
						physical: Default::default(),
					});
					app.drain_deferred();
				}
				assert!(app.quit);
				assert!(!app.session.settings.confirm_quit);
			}
		}
	}

	#[cfg(desktop)]
	#[test]
	fn canceling_in_another_window_discards_the_quit_opt_out() {
		use crate::view::{notebook::tests::draft, windows};

		const CANCEL: usize = 2;
		const DONT_SAVE: usize = 1;

		let (mut app, _client) = attached_sleeping(ConfirmClose::Always);
		let mut other = sleeping(ConfirmClose::Always);
		for window in [&mut app, &mut other] {
			windows::attach(window, stencil_thread::Wake::Noop);
			window.ui.set_viewport(960.0, 640.0, 1.0);
			window.render();
		}
		draft(&mut other);
		for button in [CANCEL, DONT_SAVE] {
			Command::Quit.run(&mut app);
			let id = app.system.dialogs().next().expect("Quit question");
			let result = DialogResult::Message { button: 0, checked: true };
			stencil_window::system::answer_dialog(&mut app, id, result);
			windows::quit::turn(&mut other);
			let id = other.system.dialogs().next().expect("unsaved notebook");
			let result = DialogResult::Message { button, checked: false };
			stencil_window::system::answer_dialog(&mut other, id, result);
			windows::quit::turn(&mut other);
			assert_eq!(other.quit, button == DONT_SAVE);
			if button == CANCEL {
				assert!(app.session.settings.confirm_quit && other.session.settings.confirm_quit);
			} else {
				assert!(!other.session.settings.confirm_quit);
			}
		}
	}

	#[cfg(desktop)]
	#[test]
	fn daemon_quit_and_last_window_follow_the_close_policy_unless_opted_out() {
		for (policy, opt_out, asks) in [
			(ConfirmClose::Never, false, false),
			(ConfirmClose::RunningPrograms, false, true),
			(ConfirmClose::Always, false, true),
			(ConfirmClose::RunningPrograms, true, false),
			(ConfirmClose::Always, true, false),
		] {
			let (mut app, _) = attached_sleeping(policy);
			let (mut last, _) = attached_sleeping(policy);
			if opt_out {
				app.session.settings.confirm_quit = false;
				last.session.settings.confirm_quit = false;
			}
			Command::Quit.run(&mut app);
			assert_eq!((app.quit, app.system.dialogs().count()), (!asks, usize::from(asks)));

			let outcome = guard::close(&mut last, guard::Target::Window);
			let expected = if asks {
				guard::Closing::Asking
			} else {
				guard::Closing::Closed
			};
			assert_eq!(outcome, expected);
			assert_eq!(last.close_window, !asks);
		}
	}

	#[cfg(desktop)]
	#[test]
	fn opting_out_of_quit_prompts_cannot_silence_a_destructive_close() {
		let (mut app, _) = attached_sleeping(ConfirmClose::RunningPrograms);
		app.session.settings.confirm_quit = false;
		let pane = app.session.focus_id().expect("a pane");
		assert_eq!(guard::close(&mut app, guard::Target::Pane(pane)), guard::Closing::Asking);
		assert!(app.session.pane(pane).is_some_and(Pane::runs_program));

		let mut standalone = sleeping(ConfirmClose::RunningPrograms);
		standalone.session.settings.confirm_quit = false;
		Command::Quit.run(&mut standalone);
		assert!(!standalone.quit && standalone.system.dialogs().count() == 1);
	}

	#[cfg(desktop)]
	#[test]
	fn quiet_quit_still_asks_before_closing_nonfinal_windows_even_when_mirrored() {
		use stencil_thread::Wake;

		use crate::daemon::wire::{Reply, Viewers};

		let (mut app, _) = attached_sleeping(ConfirmClose::RunningPrograms);
		let (mut shared, client) = attached_sleeping(ConfirmClose::RunningPrograms);
		for window in [&mut app, &mut shared] {
			window.session.settings.confirm_quit = false;
			crate::view::windows::attach(window, Wake::Noop);
		}
		client.hear(Reply::Viewers(Viewers {
			keeping: vec![String::from("can@laptop")],
			losing:  Vec::new(),
		}));
		assert_eq!(guard::close(&mut app, guard::Target::Window), guard::Closing::Asking);
		assert!(!app.close_window);
		assert_eq!(guard::close(&mut shared, guard::Target::Window), guard::Closing::Asking);
		assert!(!shared.close_window);
		assert!(shared.ui.query_all(".tn-ask-check").unwrap().is_empty());
	}

	/// Closing one of several windows says that its programs run on while
	/// somebody views them elsewhere, and who; once that viewer left, the
	/// answer to it closes nothing and the question says they end.
	#[cfg(desktop)]
	#[test]
	fn a_window_viewed_elsewhere_asks_again_once_its_programs_would_end() {
		use stencil_thread::Wake;

		use crate::daemon::wire::{Reply, Viewers};

		let (mut app, client) = attached_sleeping(ConfirmClose::Always);
		let mut beside = sleeping(ConfirmClose::Never);
		for window in [&mut app, &mut beside] {
			crate::view::windows::attach(window, Wake::Noop);
		}
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		let asked = |app: &Tern| {
			let layers = app.ui.query_all(".mdl-layer").expect("selector");
			let open: Vec<String> = layers
				.into_iter()
				.filter(|&l| !app.ui.is_exiting(l))
				.map(|l| app.ui.text_content(l))
				.collect();
			assert!(open.len() <= 1, "{open:?}");
			open.into_iter().next()
		};
		let confirm = |app: &mut Tern| {
			app.render();
			app.ui.handle_input(stencil_ui::InputEvent::KeyDown {
				key:      stencil_ui::Key::Enter,
				mods:     Default::default(),
				repeat:   false,
				physical: Default::default(),
			});
			app.drain_deferred();
		};
		let keeps = tr!("stage.ask.viewed_keeps", who = "can@laptop");
		let ends = tr!("stage.ask.programs_end");

		client.hear(Reply::Viewers(Viewers {
			keeping: vec![String::from("can@laptop")],
			losing:  Vec::new(),
		}));
		assert_eq!(guard::close(&mut app, guard::Target::Window), guard::Closing::Asking);
		let text = asked(&app).expect("a question");
		assert!(text.contains(&keeps[..]) && !text.contains(&ends[..]), "{text}");
		assert!(app.ui.query_all(".tn-ask-check").unwrap().is_empty());

		client.hear(Reply::Viewers(Viewers::default()));
		confirm(&mut app);
		assert!(!app.close_window, "nobody was told the programs end");
		let text = asked(&app).expect("another question");
		assert!(text.contains(&ends[..]) && !text.contains(&keeps[..]), "{text}");
		assert!(app.session.settings.confirm_quit);
		confirm(&mut app);
		assert!(app.close_window);
		assert!(app.session.settings.confirm_quit);
	}

	/// A question the system couldn't show (Linux without `zenity` or
	/// `kdialog`) is drawn instead: Esc answers its cancel button, leaving the
	/// link closed, and ⏎ its default one, opening it.
	#[test]
	fn a_question_the_system_cannot_show_is_drawn() {
		let mut app = sleeping(ConfirmClose::Never);
		app.session.settings.hyperlinks = Permission::Ask;
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		let opened = Rc::new(Cell::new(false));
		let ask_unshown = |app: &mut Tern| {
			let flag = Rc::clone(&opened);
			hyperlink(app, "https://example.com", move |_| flag.set(true));
			let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
				panic!("one link question is open");
			};
			stencil_window::system::answer_dialog(app, id, DialogResult::Unshown);
			app.render();
		};
		let drawn = |app: &Tern| {
			let layers = app.ui.query_all(".mdl-layer").expect("selector");
			layers
				.into_iter()
				.filter(|&l| !app.ui.is_exiting(l))
				.count()
		};
		let press = |app: &mut Tern, key| {
			let event = stencil_ui::InputEvent::KeyDown {
				key,
				mods: stencil_ui::Modifiers::default(),
				repeat: false,
				physical: Default::default(),
			};
			app.ui.handle_input(event);
			app.drain_deferred();
		};

		ask_unshown(&mut app);
		assert_eq!(drawn(&app), 1);
		let focused = app.ui.focused().map(|f| app.ui.text_content(f));
		assert_eq!(focused.as_deref(), Some("Open"), "focus starts on the default button");
		press(&mut app, stencil_ui::Key::Escape);
		assert_eq!(drawn(&app), 0);
		assert!(!opened.get(), "Esc cancels");

		ask_unshown(&mut app);
		press(&mut app, stencil_ui::Key::Enter);
		assert_eq!(drawn(&app), 0);
		assert!(opened.get(), "⏎ opens the link");

		// Only a default that loses something is red.
		let warning = || MessageBox {
			kind:     MessageKind::Warning,
			title:    None,
			message:  String::from("Close?"),
			detail:   None,
			buttons:  vec![String::from("Go on"), String::from("Cancel")],
			default:  0,
			cancel:   Some(1),
			checkbox: None,
		};
		for (question, red) in [(warning().into(), true), (Question::safe(warning()), false)] {
			super::drawn(&mut app, question, |_, _| {});
			app.render();
			let button = app.ui.focused().expect("the default button");
			assert_eq!(app.ui.text_content(button), "Go on");
			assert_eq!(app.ui.has_class(button, "bad"), red);
			press(&mut app, stencil_ui::Key::Escape);
		}
	}

	/// Without a daemon, quitting ends the program. The default policy
	/// asks once, even on repeated requests, and Cancel keeps it running.
	#[test]
	fn quitting_asks_first_while_a_program_is_busy() {
		let mut app = sleeping(ConfirmClose::RunningPrograms);
		for (button, quits) in [(1, false), (0, true)] {
			for _ in 0..3 {
				Command::Quit.run(&mut app);
			}
			assert!(!app.quit, "nothing quits before the answer");
			let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
				panic!("one quit question is open");
			};
			let result = DialogResult::Message { button, checked: false };
			stencil_window::system::answer_dialog(&mut app, id, result);
			assert_eq!(app.quit, quits, "button {button}");
			assert_eq!(app.system.dialogs().count(), 0);
		}
		let mut never = sleeping(ConfirmClose::Never);
		Command::Quit.run(&mut never);
		assert!(never.quit && never.system.dialogs().count() == 0, "Never quits at once");
		// An idle shell quits at once unless the policy is Always.
		for (policy, asks) in [(ConfirmClose::RunningPrograms, false), (ConfirmClose::Always, true)] {
			let mut idle = sleeping(policy);
			let pane = idle.session.focus_id().expect("a pane");
			idle
				.session
				.pane_mut(pane)
				.expect("the pane")
				.commands
				.running = None;
			Command::Quit.run(&mut idle);
			let open = idle.system.dialogs().count();
			assert_eq!((idle.quit, open), (!asks, usize::from(asks)), "{policy:?}");
		}
	}
}
