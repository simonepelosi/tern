//! What the tray shows, as a function of the daemon's [`Summary`], the
//! settings its rows check ([`Shown`]) and the system ([`Platform`]): the
//! icon, the text beside and under it and the menu ([`tray`]); the ids its
//! rows report back ([`Choice`]); and what Stop Sessions… says: its
//! question ([`stop_question`]) and why nothing stopped ([`refusal`],
//! [`unreachable`]); and Restart Session Daemon's question once the daemon
//! could not become the new build in place ([`restart_question`]).

use stencil_platform::{Action, DialogResult, Menu, MessageBox, MessageKind, Tray};

use super::{has_window, icon::Icons};
use crate::{
	attention::{AttentionState, notice_line},
	daemon::{
		QUICK_WINDOW,
		wire::{ClientKind, PaneSummary, Summary},
	},
};

/// The app's name: what the tooltip leads with and Stop Sessions…'s boxes
/// are titled.
pub(super) const NAME: &str = "Tern";

/// The most waiting panes the menu lists: the ones that began to wait last.
const MAX_WAITING: usize = 8;

/// The longest a waiting pane's row gets, in characters: about what a menu
/// shows without growing wider than its other rows make it look.
const ROW_WIDTH: usize = 64;

/// The index of Stop among [`stop_question`]'s buttons.
pub(super) const STOP_BUTTON: usize = 0;

/// The index of Cancel among [`stop_question`]'s and [`restart_question`]'s
/// buttons: the default one, so that the Return that chose the menu row
/// cannot also end the programs.
const CANCEL_BUTTON: usize = 1;

/// The index of Restart among [`restart_question`]'s buttons.
const RESTART_BUTTON: usize = 0;

/// The system whose tray shows the icon: they differ in what stands beside
/// it ([`title`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Platform {
	/// macOS: a status item in the menu bar, with text beside its icon.
	Mac,
	/// Windows: a notification-area icon, without text.
	Windows,
	/// Linux: a status notifier item, whose title is the name hosts list it
	/// by, never text beside the icon.
	Linux,
}

impl Platform {
	/// The system this build runs on.
	pub(super) const HERE: Self = if cfg!(target_os = "macos") {
		Self::Mac
	} else if cfg!(windows) {
		Self::Windows
	} else {
		Self::Linux
	};
}

/// Whether the system starts the daemon at login, as it answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Login {
	/// It does.
	On,
	/// It does not.
	Off,
	/// It cannot be asked to here (a Tern that is no installed app, or
	/// whose background items the user turned off): the row is disabled.
	Unavailable,
}

/// The settings whose state the menu's check marks show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shown {
	/// [`crate::settings::Settings::share_sessions`].
	pub share_sessions: bool,
	/// Start at Login, read from the system.
	pub login:          Login,
}

/// A row of the menu the user can choose.
///
/// Its [`id`](Self::id) is what the row's [`Action`] carries and
/// [`stencil_platform::Event::Menu`] reports back, [`parse`](Self::parse)d
/// into the choice again: the pane or window key a row stands for travels
/// in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Choice {
	/// A waiting pane: bring Tern to the front on it.
	Pane(u64),
	/// Open Tern.
	Open,
	/// New Window.
	NewWindow,
	/// Reopen Window ▸ the kept window of this key.
	Window(String),
	/// Connect from Mobile….
	Pairing,
	/// Share Sessions.
	ShareSessions,
	/// Start at Login.
	StartAtLogin,
	/// Restart to Update.
	Update,
	/// Settings….
	Settings,
	/// Restart Session Daemon.
	RestartDaemon,
	/// Stop Sessions….
	Stop,
}

/// What a [`Choice::Pane`]'s id starts with; the pane's id follows.
const PANE: &str = "pane:";

/// What a [`Choice::Window`]'s id starts with; the window key follows as it
/// is, to the id's end.
const WINDOW: &str = "window:";

impl Choice {
	/// The id of the choice's row.
	pub(super) fn id(&self) -> String {
		let fixed = match self {
			Self::Pane(pane) => return format!("{PANE}{pane}"),
			Self::Window(key) => return format!("{WINDOW}{key}"),
			Self::Open => "open",
			Self::NewWindow => "new-window",
			Self::Pairing => "pairing",
			Self::ShareSessions => "share-sessions",
			Self::StartAtLogin => "start-at-login",
			Self::Update => "update",
			Self::Settings => "settings",
			Self::RestartDaemon => "restart-daemon",
			Self::Stop => "stop",
		};
		fixed.to_owned()
	}

	/// The choice whose row has `id`; `None` for an id no row of the menu
	/// has.
	pub(super) fn parse(id: &str) -> Option<Self> {
		if let Some(pane) = id.strip_prefix(PANE) {
			return pane.parse().ok().map(Self::Pane);
		}
		if let Some(key) = id.strip_prefix(WINDOW) {
			return Some(Self::Window(key.to_owned()));
		}
		Some(match id {
			"open" => Self::Open,
			"new-window" => Self::NewWindow,
			"pairing" => Self::Pairing,
			"share-sessions" => Self::ShareSessions,
			"start-at-login" => Self::StartAtLogin,
			"update" => Self::Update,
			"settings" => Self::Settings,
			"restart-daemon" => Self::RestartDaemon,
			"stop" => Self::Stop,
			_ => return None,
		})
	}

	/// The choice's row, labelled `label`.
	fn action(&self, label: impl Into<String>) -> Action {
		Action::new(self.id(), label)
	}
}

/// The tray for `summary`: the mark (with its dot while a pane waits), the
/// waiting count beside it where the system shows text there, what the
/// panes do as its tooltip (on macOS its `VoiceOver` name), and the menu.
pub(super) fn tray(summary: &Summary, shown: Shown, platform: Platform, icons: &Icons) -> Tray {
	let icon = if summary.waiting > 0 {
		&icons.waiting
	} else {
		&icons.plain
	};
	Tray {
		icon:    Some(icon.clone()),
		title:   title(summary, platform),
		tooltip: Some(tooltip(summary)),
		menu:    Some(menu(summary, shown)),
	}
}

/// The tray's title: on macOS, how many panes wait, beside the icon, and
/// nothing while none does. The other systems get none: Windows shows no
/// text there, and a Linux host would take the count for the item's name
/// (untitled, it is named after the app).
fn title(summary: &Summary, platform: Platform) -> Option<String> {
	match platform {
		Platform::Mac => (summary.waiting > 0).then(|| summary.waiting.to_string()),
		Platform::Windows | Platform::Linux => None,
	}
}

/// What the panes do, as the phrases the header and the tooltip join:
/// how many work and how many wait on their user, else how many programs
/// run; empty when none does.
fn status(summary: &Summary) -> Vec<String> {
	let mut parts = Vec::new();
	if summary.working > 0 {
		parts.push(stencil_i18n::tr!("core.tray.value1_working", value1 = summary.working));
	}
	if summary.waiting > 0 {
		parts.push(stencil_i18n::tr!("core.tray.waiting", count = summary.waiting));
	}
	if parts.is_empty() && summary.running > 0 {
		parts.push(stencil_i18n::tr!("core.tray.value1_running", value1 = summary.running));
	}
	parts
}

/// The menu's first line: `2 working · 1 needs you`, `3 running`,
/// `Nothing running`.
fn header(summary: &Summary) -> String {
	let parts = status(summary);
	if parts.is_empty() {
		stencil_i18n::tr!("core.tray.nothing_running").into_owned()
	} else {
		parts.join(" · ")
	}
}

/// The icon's hover text, on macOS its `VoiceOver` name: `Tern: 2 working,
/// 1 needs you`.
fn tooltip(summary: &Summary) -> String {
	let parts = status(summary);
	if parts.is_empty() {
		stencil_i18n::tr!("core.tray.name_nothing_running", NAME = NAME)
	} else {
		stencil_i18n::tr!(
			"core.tray.name_value2",
			NAME = NAME,
			value2 = stencil_i18n::Arg::display(&(parts.join(", ")))
		)
	}
}

/// The panes that wait on their user, the one that began last first, at
/// most [`MAX_WAITING`].
fn waiting(summary: &Summary) -> Vec<&PaneSummary> {
	let mut panes: Vec<&PaneSummary> = summary
		.panes
		.iter()
		.filter(|pane| pane.state == AttentionState::Waiting)
		.collect();
	panes.sort_by_key(|pane| (pane.state_ms, pane.pane));
	panes.truncate(MAX_WAITING);
	panes
}

/// A waiting pane's row: its label and what it waits with (`label:
/// message`) on one line of at most [`ROW_WIDTH`] characters.
fn line(pane: &PaneSummary) -> String {
	let (label, message) = (pane.label.trim(), pane.message.trim());
	let text = if label.is_empty() {
		message.to_owned()
	} else {
		notice_line(label, message)
	};
	let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
	if text.is_empty() {
		return stencil_i18n::tr!("core.tray.pane_value1", value1 = pane.pane);
	}
	shorten(&text, ROW_WIDTH)
}

/// `text` in at most `width` characters: cut, when longer, with an ellipsis
/// as the last of them.
fn shorten(text: &str, width: usize) -> String {
	if text.chars().nth(width).is_none() {
		return text.to_owned();
	}
	let end = text
		.char_indices()
		.nth(width.saturating_sub(1))
		.map_or(text.len(), |(at, _)| at);
	format!("{}…", text[..end].trim_end())
}

/// `text` as a menu label that shows it as it is: a label's `&` marks an
/// access key, `&&` is the character.
fn literal(text: &str) -> String {
	text.replace('&', "&&")
}

/// A kept window's row under Reopen Window: its number (the first window
/// has the empty key, the others are numbered from 2; any other key shows
/// as it is) and how many panes it holds.
fn window(key: &str, summary: &Summary) -> String {
	let name = if key.is_empty() { "1" } else { key };
	let panes = summary
		.panes
		.iter()
		.filter(|pane| pane.window == key)
		.count();
	if panes == 0 {
		stencil_i18n::tr!("core.tray.window_name", name = name)
	} else {
		stencil_i18n::tr!("core.tray.window_with_programs", count = panes, name = name)
	}
}

/// The tray's menu: what the panes do, the panes that wait, Tern's windows,
/// the settings the daemon's machine keeps, and the daemon itself.
pub(super) fn menu(summary: &Summary, shown: Shown) -> Menu {
	let mut menu = Menu::new().header(header(summary));
	for pane in waiting(summary) {
		menu = menu.item(Choice::Pane(pane.pane).action(literal(&line(pane))));
	}
	menu = menu
		.separator()
		.item(Choice::Open.action(stencil_i18n::tr!("core.tray.open_tern")))
		.item(Choice::NewWindow.action(stencil_i18n::tr!("core.tray.new_window")));
	// With no local window Open Tern brings the kept windows back. A
	// window shown only on another device is attached, but can reopen here.
	let kept = if has_window(summary) {
		summary.kept.as_slice()
	} else {
		&[]
	};
	let remote = summary.attached.iter().filter(|key| {
		*key != QUICK_WINDOW
			&& !summary
				.clients
				.iter()
				.any(|c| c.kind == ClientKind::Window && c.window == **key)
	});
	let mut keys = kept.iter().chain(remote).peekable();
	if keys.peek().is_some() {
		let windows = keys.fold(Menu::new(), |windows, key| {
			windows.item(Choice::Window(key.clone()).action(literal(&window(key, summary))))
		});
		menu = menu.submenu(stencil_i18n::tr!("core.tray.reopen_window"), windows);
	}
	menu = menu
		.item(Choice::Pairing.action(stencil_i18n::tr!("core.tray.connect_from_mobile")))
		.separator()
		.item(
			Choice::ShareSessions
				.action(stencil_i18n::tr!("core.tray.share_sessions"))
				.checked(shown.share_sessions),
		)
		.item(
			Choice::StartAtLogin
				.action(stencil_i18n::tr!("core.tray.start_at_login"))
				.checked(shown.login == Login::On)
				.enabled(shown.login != Login::Unavailable),
		)
		.separator();
	if summary.outdated {
		menu = menu.item(Choice::Update.action(stencil_i18n::tr!("core.tray.restart_to_update")));
	}
	menu
		.item(Choice::Settings.action(stencil_i18n::tr!("core.tray.settings")))
		.separator()
		.item(Choice::RestartDaemon.action(stencil_i18n::tr!("core.tray.restart_session_daemon")))
		.item(Choice::Stop.action(stencil_i18n::tr!("core.tray.stop_sessions")))
}

/// The question Stop Sessions… asks before programs end, from what the
/// daemon says a stop ends: `programs` that run, `working` of them agents
/// mid-turn; and that the sessions come back.
pub(super) fn stop_question(programs: u32, working: u32) -> MessageBox {
	let detail = stencil_i18n::tr!("core.tray.stop_detail", count = working);
	MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(String::from(NAME)),
		message:  stencil_i18n::tr!("core.tray.stop_programs", count = programs),
		detail:   Some(detail),
		buttons:  vec![
			stencil_i18n::tr!("core.tray.stop").into_owned(),
			stencil_i18n::tr!("core.tray.cancel").into_owned(),
		],
		default:  CANCEL_BUTTON,
		cancel:   Some(CANCEL_BUTTON),
		checkbox: None,
	}
}

/// The question Restart Session Daemon asks when the daemon could not
/// become the new build in place (`why`) and runs on unchanged: whether to
/// restart it ending its programs.
pub(super) fn restart_question(why: &str) -> MessageBox {
	MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(String::from(NAME)),
		message:  stencil_i18n::tr!("core.tray.restart_the_session_daemon_and_end_its_programs")
			.into_owned(),
		detail:   Some(stencil_i18n::tr!(
			"core.tray.it_couldn_t_become_this_build_in_place_why",
			why = why
		)),
		buttons:  vec![
			stencil_i18n::tr!("core.tray.restart").into_owned(),
			stencil_i18n::tr!("core.tray.cancel").into_owned(),
		],
		default:  CANCEL_BUTTON,
		cancel:   Some(CANCEL_BUTTON),
		checkbox: None,
	}
}

/// Whether [`restart_question`] closed with `result` by its Restart button.
pub(super) const fn restart_confirmed(result: &DialogResult) -> bool {
	matches!(result, DialogResult::Message { button, .. } if *button == RESTART_BUTTON)
}

/// A box saying `headline` and `detail` under it, with OK alone: why Stop
/// Sessions… stopped nothing.
fn notice(headline: &str, detail: &str) -> MessageBox {
	MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(String::from(NAME)),
		message:  headline.to_owned(),
		detail:   Some(detail.to_owned()),
		buttons:  vec![stencil_i18n::tr!("core.tray.ok").into_owned()],
		default:  0,
		cancel:   Some(0),
		checkbox: None,
	}
}

/// What Stop Sessions… says when the daemon will not stop: `reason`, its
/// own words for why and what to do about it.
pub(super) fn refusal(reason: &str) -> MessageBox {
	notice(&stencil_i18n::tr!("core.tray.the_sessions_were_not_stopped"), reason)
}

/// What Stop Sessions… says when the daemon did not answer.
pub(super) fn unreachable() -> MessageBox {
	notice(
		&stencil_i18n::tr!("core.tray.the_sessions_could_not_be_reached"),
		&stencil_i18n::tr!("core.tray.nothing_was_stopped"),
	)
}

#[cfg(test)]
mod tests {
	use stencil_platform::{Image, MenuItem};

	use super::*;
	use crate::daemon::wire::ClientSummary;

	/// The check marks of a machine that shares its sessions and does not
	/// start at login.
	const SHOWN: Shown = Shown { share_sessions: true, login: Login::Off };

	/// A pane of window `window` in `state` for `state_ms`.
	fn pane(pane: u64, window: &str, state: AttentionState, state_ms: u64) -> PaneSummary {
		PaneSummary {
			pane,
			window: window.to_owned(),
			label: format!("pane {pane}"),
			program: String::from("zsh"),
			cwd: String::from("/"),
			state,
			message: String::new(),
			state_ms,
			approval: None,
			shown: false,
		}
	}

	/// A summary of `panes` with their counts.
	fn summary(panes: Vec<PaneSummary>) -> Summary {
		let of =
			|state: AttentionState| panes.iter().filter(|pane| pane.state == state).count() as u32;
		Summary {
			running: panes.len() as u32,
			working: of(AttentionState::Working),
			waiting: of(AttentionState::Waiting),
			panes,
			..Summary::default()
		}
	}

	/// The menu's rows as text: a header as `# text`, a separator as `-`,
	/// an action as its label (checked: `[x] label`, unchecked: `[ ]
	/// label`, disabled: `(label)`), a submenu as `label >` with its rows
	/// after it, indented.
	fn outline(menu: &Menu) -> Vec<String> {
		let mut rows = Vec::new();
		for item in &menu.items {
			match item {
				MenuItem::Header(text) => rows.push(format!("# {text}")),
				MenuItem::Separator => rows.push(String::from("-")),
				MenuItem::Action(action) => {
					let label = match action.check {
						Some(check) if check.is_on() => format!("[x] {}", action.label),
						Some(_) => format!("[ ] {}", action.label),
						None => action.label.clone(),
					};
					rows.push(if action.enabled {
						label
					} else {
						format!("({label})")
					});
				},
				MenuItem::Submenu(sub) => {
					rows.push(format!("{} >", sub.label));
					rows.extend(outline(&sub.menu).into_iter().map(|row| format!("  {row}")));
				},
				other => rows.push(format!("{other:?}")),
			}
		}
		rows
	}

	/// The ids of the menu's actions, submenus included, in order.
	fn ids(menu: &Menu) -> Vec<String> {
		let mut found = Vec::new();
		for item in &menu.items {
			match item {
				MenuItem::Action(action) => found.push(action.id.clone()),
				MenuItem::Submenu(sub) => found.extend(ids(&sub.menu)),
				_ => {},
			}
		}
		found
	}

	#[test]
	fn nothing_running_shows_the_fixed_rows_alone() {
		assert_eq!(outline(&menu(&Summary::default(), SHOWN)), [
			"# Nothing running",
			"-",
			"Open Tern",
			"New Window",
			"Connect from Mobile…",
			"-",
			"[x] Share Sessions",
			"[ ] Start at Login",
			"-",
			"Settings…",
			"-",
			"Restart Session Daemon",
			"Stop Sessions…",
		]);
	}

	#[test]
	fn programs_that_do_not_wait_add_no_rows() {
		let summary = summary(vec![
			pane(1, "", AttentionState::Idle, 0),
			pane(2, "", AttentionState::Working, 0),
			pane(3, "", AttentionState::Finished, 0),
		]);
		let rows = outline(&menu(&summary, SHOWN));
		assert_eq!(rows[..3], ["# 1 working", "-", "Open Tern"]);
		assert!(
			ids(&menu(&summary, SHOWN))
				.iter()
				.all(|id| !id.starts_with(PANE))
		);
	}

	#[test]
	fn waiting_panes_are_listed_most_recent_first_up_to_the_cap() {
		let mut panes: Vec<PaneSummary> = (1..=10)
			.map(|id| pane(id, "", AttentionState::Waiting, 1000 * id))
			.collect();
		// The newest wait is last in the daemon's order (by id).
		panes.push(pane(11, "", AttentionState::Waiting, 5));
		panes.push(pane(12, "", AttentionState::Working, 1));
		let menu = menu(&summary(panes), SHOWN);
		let waiting: Vec<String> = ids(&menu)
			.into_iter()
			.filter(|id| id.starts_with(PANE))
			.collect();
		assert_eq!(waiting, [11, 1, 2, 3, 4, 5, 6, 7].map(|id| Choice::Pane(id).id()));
		assert_eq!(outline(&menu)[..3], ["# 1 working · 11 need you", "pane 11", "pane 1"]);
	}

	#[test]
	fn a_waiting_row_says_what_the_pane_waits_with_on_one_short_line() {
		let mut asking = pane(1, "", AttentionState::Waiting, 0);
		asking.label = String::from("claude");
		asking.message = String::from("Run  tests\n&& deploy?");
		assert_eq!(line(&asking), "claude: Run tests && deploy?");
		assert_eq!(
			outline(&menu(&summary(vec![asking.clone()]), SHOWN))[1],
			"claude: Run tests &&&& deploy?",
			"a menu label doubles & to show it"
		);

		asking.message = "é".repeat(200);
		let cut = line(&asking);
		assert_eq!(cut.chars().count(), ROW_WIDTH);
		assert!(cut.starts_with("claude: ééé") && cut.ends_with("é…"), "{cut}");

		asking.message = "é".repeat(ROW_WIDTH - "claude: ".len());
		assert!(!line(&asking).ends_with('…'), "a line that fits is whole");

		asking.label = String::new();
		asking.message = String::new();
		assert_eq!(line(&asking), "Pane 1");
	}

	#[test]
	fn kept_windows_reopen_from_a_submenu_only_beside_an_attached_window() {
		let client = |kind| ClientSummary {
			conn: 1,
			kind,
			window: String::from("3"),
			focused: true,
			label: None,
		};
		let reopens = |summary: &Summary| {
			outline(&menu(summary, SHOWN)).contains(&String::from("Reopen Window >"))
		};
		let mut summary = summary(vec![
			pane(1, "", AttentionState::Idle, 0),
			pane(2, "2", AttentionState::Idle, 0),
			pane(3, "2", AttentionState::Idle, 0),
		]);
		summary.clients = vec![client(ClientKind::Window)];
		assert!(!reopens(&summary), "nothing is kept");
		summary.attached = vec![String::from("3"), String::from("5"), String::from(QUICK_WINDOW)];
		summary.clients.push(ClientSummary {
			conn: 2,
			window: String::from("5"),
			..client(ClientKind::Remote)
		});
		let choices = ids(&menu(&summary, SHOWN));
		assert!(choices.contains(&Choice::Window(String::from("5")).id()));
		assert!(!choices.contains(&Choice::Window(String::from("3")).id()));
		assert!(!choices.contains(&Choice::Window(String::from(QUICK_WINDOW)).id()));
		summary.attached.clear();

		summary.kept = vec![String::new(), String::from("2"), String::from("7")];
		summary.clients.clear();
		assert!(!reopens(&summary), "Open Tern brings every kept window back");
		summary.clients = vec![client(ClientKind::Remote)];
		assert!(!reopens(&summary), "a window on another machine opens none here");

		summary.clients.push(client(ClientKind::Window));
		let menu = menu(&summary, SHOWN);
		let rows = outline(&menu);
		let at = rows
			.iter()
			.position(|row| row == "Reopen Window >")
			.expect("the submenu");
		assert_eq!(rows[at - 1..at + 5], [
			"New Window",
			"Reopen Window >",
			"  Window 1 (1 program)",
			"  Window 2 (2 programs)",
			"  Window 7",
			"Connect from Mobile…",
		]);
		assert!(ids(&menu).contains(&Choice::Window(String::new()).id()));
	}

	#[test]
	fn restart_to_update_shows_only_beside_an_outdated_daemon() {
		let mut summary = Summary::default();
		assert!(!ids(&menu(&summary, SHOWN)).contains(&Choice::Update.id()));
		summary.outdated = true;
		let rows = outline(&menu(&summary, SHOWN));
		let at = rows
			.iter()
			.position(|row| row == "Restart to Update")
			.expect("the row");
		assert_eq!(rows[at + 1], "Settings…");
	}

	#[test]
	fn the_check_marks_follow_the_settings() {
		let rows = |shown| outline(&menu(&Summary::default(), shown));
		let on = rows(Shown { share_sessions: true, login: Login::On });
		assert!(on.contains(&String::from("[x] Share Sessions")));
		assert!(on.contains(&String::from("[x] Start at Login")));
		let off = rows(Shown { share_sessions: false, login: Login::Off });
		assert!(off.contains(&String::from("[ ] Share Sessions")));
		assert!(off.contains(&String::from("[ ] Start at Login")));
		let unavailable = rows(Shown { share_sessions: false, login: Login::Unavailable });
		assert!(unavailable.contains(&String::from("([ ] Start at Login)")));
	}

	#[test]
	fn every_row_s_id_parses_back_into_its_choice() {
		for choice in [
			Choice::Pane(0),
			Choice::Pane(u64::MAX),
			Choice::Open,
			Choice::NewWindow,
			Choice::Window(String::new()),
			Choice::Window(String::from("2")),
			Choice::Window(String::from("window:pane:7 & co/é\n")),
			Choice::Pairing,
			Choice::ShareSessions,
			Choice::StartAtLogin,
			Choice::Update,
			Choice::Settings,
			Choice::RestartDaemon,
			Choice::Stop,
		] {
			assert_eq!(Choice::parse(&choice.id()), Some(choice.clone()), "{choice:?}");
		}
		let mut summary = summary(vec![pane(4, "", AttentionState::Waiting, 0)]);
		summary.kept = vec![String::from("3")];
		summary.clients = vec![ClientSummary {
			conn:    1,
			kind:    ClientKind::Window,
			window:  String::new(),
			focused: true,
			label:   None,
		}];
		summary.outdated = true;
		for id in ids(&menu(&summary, SHOWN)) {
			assert!(Choice::parse(&id).is_some(), "{id}");
		}
	}

	#[test]
	fn ids_no_row_has_are_no_choice() {
		for id in ["", "quit", "pane", "pane:", "pane:x", "pane:-1", "pane:1 ", "Open", "window"] {
			assert_eq!(Choice::parse(id), None, "{id:?}");
		}
	}

	#[test]
	fn the_texts_count_in_singular_and_plural() {
		let counts =
			|running, working, waiting| Summary { running, working, waiting, ..Summary::default() };
		let none = counts(0, 0, 0);
		assert_eq!(header(&none), "Nothing running");
		assert_eq!(tooltip(&none), "Tern: nothing running");
		assert_eq!(title(&none, Platform::Mac), None);

		let idle = counts(1, 0, 0);
		assert_eq!(header(&idle), "1 running");
		assert_eq!(tooltip(&idle), "Tern: 1 running");

		let one = counts(3, 1, 1);
		assert_eq!(header(&one), "1 working · 1 needs you");
		assert_eq!(tooltip(&one), "Tern: 1 working, 1 needs you");
		assert_eq!(title(&one, Platform::Mac).as_deref(), Some("1"));

		let many = counts(9, 2, 3);
		assert_eq!(header(&many), "2 working · 3 need you");
		assert_eq!(tooltip(&many), "Tern: 2 working, 3 need you");
		assert_eq!(title(&many, Platform::Mac).as_deref(), Some("3"));

		let waiting = counts(4, 0, 2);
		assert_eq!(header(&waiting), "2 need you");

		// Only macOS shows text beside the icon.
		assert_eq!(title(&many, Platform::Windows), None);
		assert_eq!(title(&many, Platform::Linux), None);
	}

	#[test]
	fn the_icon_wears_its_dot_while_a_pane_waits() {
		let image = |alpha| Image {
			width:    1,
			height:   1,
			scale:    1.0,
			pixels:   std::sync::Arc::from(vec![stencil_color::Rgb8::BLACK.with_alpha(alpha)]),
			template: true,
		};
		let icons = Icons { plain: image(1), waiting: image(2) };
		let quiet = summary(vec![pane(1, "", AttentionState::Working, 0)]);
		let asked = summary(vec![pane(1, "", AttentionState::Waiting, 0)]);
		assert_eq!(tray(&quiet, SHOWN, Platform::Mac, &icons).icon, Some(icons.plain.clone()));
		assert_eq!(tray(&asked, SHOWN, Platform::Mac, &icons).icon, Some(icons.waiting.clone()));
	}

	#[test]
	fn the_question_counts_what_stops_and_takes_a_click_to_confirm() {
		let question = stop_question(1, 0);
		assert_eq!(question.message, "Stop 1 program?");
		assert_eq!(question.detail.as_deref(), Some("Sessions come back the next time Tern starts."));
		assert_eq!(question.buttons[STOP_BUTTON], "Stop");
		assert_eq!(question.cancel, Some(CANCEL_BUTTON), "Escape keeps the sessions");
		assert_eq!(question.default, CANCEL_BUTTON, "so does Return: stopping takes a click");

		let question = stop_question(4, 2);
		assert_eq!(question.message, "Stop 4 programs?");
		assert_eq!(
			question.detail.as_deref(),
			Some("2 agents are mid-turn. Sessions come back the next time Tern starts.")
		);
		assert!(
			stop_question(4, 1)
				.detail
				.is_some_and(|detail| detail.starts_with("1 agent is mid-turn."))
		);
	}

	#[test]
	fn only_the_restart_button_lets_the_programs_end() {
		let question = restart_question("cannot write the handoff file");
		assert_eq!(question.buttons[RESTART_BUTTON], "Restart");
		assert_eq!(question.default, CANCEL_BUTTON, "Return keeps the programs");
		assert!(
			question
				.detail
				.is_some_and(|detail| detail.contains("(cannot write the handoff file)"))
		);
		let pressed = |button| DialogResult::Message { button, checked: false };
		assert!(restart_confirmed(&pressed(RESTART_BUTTON)));
		assert!(!restart_confirmed(&pressed(CANCEL_BUTTON)));
		assert!(!restart_confirmed(&DialogResult::Unshown));
	}
}
