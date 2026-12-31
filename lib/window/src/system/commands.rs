//! The [`Integration`](crate::system::Integration) extension's command words
//! ([`COMMANDS`]): `system` reads the targeted document's
//! [`System`](crate::system::System) state, and the rest answer it as the
//! system would.
//!
//! - `dialog [ID] open PATH...`, `dialog [ID] save PATH`, `dialog [ID] cancel`,
//!   `dialog [ID] button N [checked|unchecked]`: the user answers the oldest
//!   pending dialog headless or newest showing native dialog live (or dialog
//!   `ID`, the id its call returned); live answers are supported for macOS
//!   sheets and Windows COM pickers/task dialogs; fails when none is pending or
//!   the answer does not fit it (`open` on a message box, a button it lacks,
//!   several paths for a single pick). A `save` of `save_file` writes the file.
//! - `haptic-reply [ID] submitted|unsupported`, `haptic-reply [ID] failed
//!   "MESSAGE"`: answers the oldest pending haptic request (or `ID`). Headless
//!   only, with no physical feedback. Submitted acknowledges a request, not
//!   hardware delivery.
//! - `notification-click ID [ACTION]`: the user clicks the posted notification
//!   `ID` (or its action button); fails for unknown ones.
//! - `global-shortcut ACCEL`: the user presses a registered global shortcut
//!   (`CmdOrCtrl+Shift+K`); fails when it is not registered.
//! - `global-input key`, `global-input scroll DX DY`: the user types or scrolls
//!   (points, positive `DY` toward the end) anywhere on the system; every
//!   document with the global input monitor on gets it
//!   ([`System::set_input_monitor`](crate::system::System::set_input_monitor));
//!   fails when none has it on.
//! - `permission accessibility|input-monitoring on|off`: the user granted (or
//!   revoked) the privacy permission: every document's
//!   [`System::permission`](crate::system::System::permission) answers it from
//!   then on. Headless only: a live window reads the system's.
//! - `open-files PATH...`, `open-url URL`, `second-instance [ARG...]`: the
//!   system asks the app to open files or a URL, or a second launch hands over
//!   its arguments (from this process's working directory; its `--open-url` /
//!   `--open-file` requests arrive as their own events).
//! - `receive [--text TEXT] [PATH...]`: another app shares text (or links) and
//!   files with this one through the system's share sheet (iOS and Android
//!   deliver files as copies).
//! - `power suspend|resume|display-wake|lock|unlock|low-memory`: a power or
//!   session change, or the system running short of memory.
//! - `app-phase active|inactive|background`: a phone app becomes active, is
//!   interrupted or leaves the screen.
//! - `push-token TOKEN`, `push-token fail "REASON"`: the push service answers
//!   [`System::register_push`](crate::system::System::register_push) with a
//!   device token (reported as an APNs sandbox one) or refuses; said again, the
//!   system replaced the token. Headless it fails until the document
//!   registered.
//! - `live-activity-token [ID] TOKEN|none`: the system gives the push token of
//!   the live surface `ID`
//!   ([`System::live_activity`](crate::system::System::live_activity)), or
//!   without `ID` the token that starts one by push; `none`: that token is
//!   gone.
//! - `live-activity-answer ID ASK ANSWER`: the user presses the button `ANSWER`
//!   (`allow-once`, `deny`, …) for question `ASK` on the live surface `ID`,
//!   shown or not: the system delivers it to an app it launched for it too.
//! - `share-finish [SERVICE|cancel]`: the share UI
//!   ([`System::share`](crate::system::System::share)) closes having shared
//!   through `SERVICE` (default `cancel`: nothing shared); fails when none is
//!   shown. Headless only: a live window's share UI is native.

use std::path::PathBuf;

use stencil_platform::{
	Accelerator, AppPhase, GlobalInput, HapticOutcome, HostError, Permission, PowerEvent,
	PushService, PushToken, ShareData,
};

use crate::grammar::{Args, CommandSet, Form, Token};

/// The extension's command words.
pub const COMMANDS: CommandSet = CommandSet::new("system", &[
	Form::localized("system", "", "command.system", crate::i18n::t),
	Form::localized(
		"dialog",
		"[ID] open PATH... | save PATH | cancel | button N [checked|unchecked]",
		"command.dialog",
		crate::i18n::t,
	),
	Form::localized(
		"haptic-reply",
		"[ID] submitted|unsupported | [ID] failed \"MESSAGE\"",
		"command.haptic_reply",
		crate::i18n::t,
	),
	Form::localized(
		"notification-click",
		"ID [ACTION]",
		"command.notification_click",
		crate::i18n::t,
	),
	Form::localized("global-shortcut", "ACCEL", "command.global_shortcut", crate::i18n::t),
	Form::localized("global-input", "key | scroll DX DY", "command.global_input", crate::i18n::t),
	Form::localized(
		"permission",
		"accessibility|input-monitoring on|off",
		"command.permission",
		crate::i18n::t,
	),
	Form::localized("open-files", "PATH...", "command.open_files", crate::i18n::t),
	Form::localized("open-url", "URL", "command.open_url", crate::i18n::t),
	Form::localized("receive", "[--text TEXT] [PATH...]", "command.receive", crate::i18n::t),
	Form::localized("second-instance", "[ARG...]", "command.second_instance", crate::i18n::t),
	Form::localized(
		"power",
		"suspend|resume|display-wake|lock|unlock",
		"command.power",
		crate::i18n::t,
	),
	Form::localized("app-phase", "active|inactive|background", "command.app_phase", crate::i18n::t),
	Form::localized("push-token", "TOKEN | fail \"REASON\"", "command.push_token", crate::i18n::t),
	Form::localized(
		"live-activity-token",
		"[ID] TOKEN|none",
		"command.live_activity_token",
		crate::i18n::t,
	),
	Form::localized(
		"live-activity-answer",
		"ID ASK ANSWER",
		"command.live_activity_answer",
		crate::i18n::t,
	),
	Form::localized("share-finish", "[SERVICE|cancel]", "command.share_finish", crate::i18n::t),
]);

/// How the `dialog` command answers a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogAnswer {
	/// `open PATH...`: an open dialog picks these.
	Open(Vec<PathBuf>),
	/// `save PATH`: a save dialog chooses this file.
	Save(PathBuf),
	/// `cancel`: the dialog is canceled (a message box's cancel button).
	Cancel,
	/// `button N [checked|unchecked]`: a message box's button `N` (from 0),
	/// with its checkbox set (`None`: left as it was).
	Button {
		/// The button's index.
		index:   usize,
		/// The checkbox state.
		checked: Option<bool>,
	},
}

/// One of the extension's command lines, read.
#[derive(Clone, Debug, PartialEq)]
pub enum Word {
	/// `system`: the targeted document's system integration as JSON:
	/// pending `dialogs` (id, kind and spec), posted `notifications`,
	/// `push` (whether registration was asked and the grants keys are set
	/// for, never the keys), `liveActivities` (whether they are `available`
	/// and the ones `shown`, each with its state),
	/// `badge`, `progress`, `title`, `edited`, `represented`, `recent`
	/// documents, global `shortcuts`, `sleep`, `secure_input` (keystrokes
	/// hidden from other processes: the window is focused and the app or a
	/// focused password field asks), `backgroundGrace` (a phone app asked
	/// to keep running a while after leaving the screen), `watchedGrants`
	/// (the push grants whose hosts it shows in front by itself), the
	/// `accent` and `displays` snapshots,
	/// and a `log` of the latest one-shot requests.
	Inspect,
	/// `dialog [ID] open PATH... | save PATH | cancel | button N
	/// [checked|unchecked]`: answers a pending dialog.
	Dialog {
		/// The dialog; `None`: the oldest pending one.
		id:     Option<u64>,
		/// The answer.
		answer: DialogAnswer,
	},
	/// `haptic-reply [ID] submitted|unsupported` or `haptic-reply [ID] failed
	/// "MESSAGE"`: supplies a deterministic headless haptic response.
	HapticReply {
		/// The request; `None`: the oldest pending one.
		id:     Option<u64>,
		/// Simulated acknowledgement or failure.
		result: Result<HapticOutcome, HostError>,
	},
	/// `notification-click ID [ACTION]`: clicks a posted notification.
	NotificationClick {
		/// The notification's id.
		id:     String,
		/// Its action button; `None`: the notification itself.
		action: Option<String>,
	},
	/// `global-shortcut ACCEL`: presses a registered global shortcut.
	GlobalShortcut(Accelerator),
	/// `global-input key|scroll DX DY`: the user types or scrolls anywhere.
	GlobalInput(GlobalInput),
	/// `permission NAME on|off`: the user grants or revokes a privacy
	/// permission.
	Permission {
		/// The permission.
		permission: Permission,
		/// Whether it is granted now.
		granted:    bool,
	},
	/// `open-files PATH...`: the system asks the app to open files.
	OpenFiles(Vec<PathBuf>),
	/// `open-url URL`: the system asks the app to open a URL.
	OpenUrl(String),
	/// `receive [--text TEXT] [PATH...]`: another app shares text and files
	/// with this one.
	Receive(ShareData),
	/// `second-instance [ARG...]`: a second launch hands over its arguments.
	SecondInstance(Vec<String>),
	/// `power suspend|resume|display-wake|lock|unlock|low-memory`: a power or
	/// session change, or the system running short of memory.
	Power(PowerEvent),
	/// `app-phase active|inactive|background`: where a phone app is for its
	/// user.
	AppPhase(AppPhase),
	/// `push-token TOKEN` or `push-token fail "REASON"`: the push service's
	/// answer to a registration.
	PushToken(Result<PushToken, String>),
	/// `live-activity-token [ID] TOKEN|none`: a live surface's push token
	/// arrives or goes.
	LiveActivityToken {
		/// The surface; `None`: the token that starts one by push.
		id:    Option<String>,
		/// The token; `None`: it is gone.
		token: Option<String>,
	},
	/// `live-activity-answer ID ASK ANSWER`: a button on a live surface is
	/// pressed.
	LiveActivityAnswer {
		/// The surface.
		id:     String,
		/// The question answered.
		ask:    String,
		/// The answer.
		answer: String,
	},
	/// `share-finish [SERVICE|cancel]`: the shown share UI closes, shared
	/// through the service (`None`: canceled).
	ShareFinish(Option<String>),
}

/// The `power` command's events by name.
const POWER_EVENTS: [(&str, PowerEvent); 6] = [
	("suspend", PowerEvent::Suspend),
	("resume", PowerEvent::Resume),
	("display-wake", PowerEvent::DisplayWake),
	("lock", PowerEvent::Lock),
	("unlock", PowerEvent::Unlock),
	("low-memory", PowerEvent::LowMemory),
];

/// The `app-phase` command's phases by name.
const APP_PHASES: [(&str, AppPhase); 3] = [
	("active", AppPhase::Active),
	("inactive", AppPhase::Inactive),
	("background", AppPhase::Background),
];

impl Word {
	/// Reads the line `words` (its first word one of [`COMMANDS`]').
	///
	/// # Errors
	/// The line does not read.
	pub fn parse(words: &[Token]) -> Result<Self, String> {
		let a =
			Args::new(words).ok_or_else(|| stencil_i18n::tr!("command.empty_line").into_owned())?;
		Ok(match a.head {
			"system" if a.is_empty() => Self::Inspect,
			"system" => return Err(stencil_i18n::tr!("error.system_arity", count = a.len())),
			"dialog" => parse_dialog(&a)?,
			"haptic-reply" => parse_haptic_reply(&a)?,
			"notification-click" => match a.args {
				[id] => Self::NotificationClick { id: id.text.clone(), action: None },
				[id, action] => Self::NotificationClick {
					id:     id.text.clone(),
					action: Some(action.text.clone()),
				},
				_ => {
					return Err(stencil_i18n::tr!("error.notification_arity", count = a.len()));
				},
			},
			"global-shortcut" => {
				let text = a.text()?;
				let accelerator = text.parse::<Accelerator>().map_err(|e| {
					stencil_i18n::tr!(
						"error.shortcut_syntax",
						error = e.to_string(),
						text = format!("{text:?}"),
					)
				})?;
				Self::GlobalShortcut(accelerator)
			},
			"global-input" => Self::GlobalInput(match a.args {
				[kind] if kind.text == "key" => GlobalInput::KeyDown,
				[kind, ..] if kind.text == "scroll" && a.len() == 3 => {
					GlobalInput::Scroll { dx: a.num(1, "dx")?, dy: a.num(2, "dy")? }
				},
				_ => return Err(stencil_i18n::tr!("error.input_usage").into_owned()),
			}),
			"permission" => match a.args {
				[name, state] => Self::Permission {
					permission: Permission::from_name(&name.text).ok_or_else(|| {
						stencil_i18n::tr!("error.permission_kind", name = format!("{:?}", name.text))
					})?,
					granted:    match state.text.as_str() {
						"on" => true,
						"off" => false,
						other => {
							return Err(stencil_i18n::tr!(
								"error.permission_value",
								other = format!("{other:?}"),
							));
						},
					},
				},
				_ => return Err(stencil_i18n::tr!("error.permission_usage").into_owned()),
			},
			"open-files" => {
				if a.is_empty() {
					return Err(stencil_i18n::tr!("error.open_files_usage").into_owned());
				}
				Self::OpenFiles(a.args.iter().map(|t| PathBuf::from(&t.text)).collect())
			},
			"open-url" => Self::OpenUrl(a.text()?),
			"receive" => {
				let mut words = a.args.iter().map(|t| t.text.as_str()).peekable();
				let text = words
					.next_if_eq(&"--text")
					.and_then(|_| words.next())
					.map(str::to_owned);
				let files = words.map(PathBuf::from).collect();
				let share = ShareData { text, files, ..ShareData::default() };
				if share.is_empty() {
					return Err(stencil_i18n::tr!("error.receive_usage").into_owned());
				}
				Self::Receive(share)
			},
			"second-instance" => Self::SecondInstance(a.args.iter().map(|t| t.text.clone()).collect()),
			"power" => {
				let word = a.text()?;
				Self::Power(
					POWER_EVENTS
						.iter()
						.find(|(name, _)| *name == word)
						.map(|(_, event)| *event)
						.ok_or_else(|| {
							stencil_i18n::tr!("error.power_event", word = format!("{word:?}"))
						})?,
				)
			},
			"app-phase" => {
				let word = a.text()?;
				Self::AppPhase(
					APP_PHASES
						.iter()
						.find(|(name, _)| *name == word)
						.map(|(_, phase)| *phase)
						.ok_or_else(|| {
							stencil_i18n::tr!("error.app_phase", word = format!("{word:?}"))
						})?,
				)
			},
			"push-token" => match a.args {
				[fail, reason] if fail.text == "fail" => Self::PushToken(Err(reason.text.clone())),
				[token] => Self::PushToken(Ok(PushToken {
					service: PushService::Apns { sandbox: true },
					token:   token.text.clone(),
				})),
				_ => {
					return Err(stencil_i18n::tr!("error.push_token_arity", count = a.len()));
				},
			},
			"live-activity-token" => {
				let token = |word: &Token| (word.text != "none").then(|| word.text.clone());
				match a.args {
					[word] => Self::LiveActivityToken { id: None, token: token(word) },
					[id, word] => {
						Self::LiveActivityToken { id: Some(id.text.clone()), token: token(word) }
					},
					_ => {
						return Err(stencil_i18n::tr!("error.activity_token_arity", count = a.len()));
					},
				}
			},
			"live-activity-answer" => match a.args {
				[id, ask, answer] => Self::LiveActivityAnswer {
					id:     id.text.clone(),
					ask:    ask.text.clone(),
					answer: answer.text.clone(),
				},
				_ => {
					return Err(stencil_i18n::tr!("error.activity_answer_arity", count = a.len()));
				},
			},
			"share-finish" => match a.args {
				[] => Self::ShareFinish(None),
				[token] if token.text == "cancel" => Self::ShareFinish(None),
				[service] => Self::ShareFinish(Some(service.text.clone())),
				_ => {
					return Err(stencil_i18n::tr!("error.share_finish_arity", count = a.len()));
				},
			},
			head => return Err(stencil_i18n::tr!("error.unknown", head = head)),
		})
	}
}

/// Parses a haptic response using the same optional leading id as dialogs.
fn parse_haptic_reply(a: &Args<'_>) -> Result<Word, String> {
	let mut args = a.args;
	let id = args
		.first()
		.and_then(|token| token.text.parse::<u64>().ok());
	if id.is_some() {
		args = &args[1..];
	}
	let result = match args {
		[status] if status.text == "submitted" => Ok(HapticOutcome::Submitted),
		[status] if status.text == "unsupported" => Err(HostError::Unsupported),
		[status, message] if status.text == "failed" => Err(HostError::Failed(message.text.clone())),
		_ => return Err(stencil_i18n::tr!("error.haptic_reply_usage").into_owned()),
	};
	Ok(Word::HapticReply { id, result })
}

/// Parses `dialog [ID] open PATH... | save PATH | cancel | button N
/// [checked|unchecked]`.
fn parse_dialog(a: &Args<'_>) -> Result<Word, String> {
	let (id, rest) = if a.is_num(0) {
		let n = &a.args[0].text;
		let id = n
			.parse()
			.map_err(|_| stencil_i18n::tr!("error.dialog_id", id = format!("{n:?}")))?;
		(Some(id), &a.args[1..])
	} else {
		(None, a.args)
	};
	let Some((verb, rest)) = rest.split_first() else {
		return Err(stencil_i18n::tr!("error.dialog_usage").into_owned());
	};
	let answer = match (verb.text.as_str(), rest) {
		("open", []) => {
			return Err(stencil_i18n::tr!("error.dialog_open_usage").into_owned());
		},
		("open", paths) => DialogAnswer::Open(paths.iter().map(|t| PathBuf::from(&t.text)).collect()),
		("save", [path]) => DialogAnswer::Save(PathBuf::from(&path.text)),
		("save", _) => return Err(stencil_i18n::tr!("error.dialog_save_usage").into_owned()),
		("cancel", []) => DialogAnswer::Cancel,
		("cancel", _) => return Err(stencil_i18n::tr!("error.dialog_cancel_usage").into_owned()),
		("button", [n, state @ ..]) => {
			let index = n.text.parse().ok().filter(|_| !n.quoted).ok_or_else(|| {
				stencil_i18n::tr!("error.dialog_button_index", index = format!("{:?}", n.text),)
			})?;
			let checked = match state {
				[] => None,
				[s] if s.text == "checked" => Some(true),
				[s] if s.text == "unchecked" => Some(false),
				_ => return Err(stencil_i18n::tr!("error.dialog_button_usage").into_owned()),
			};
			DialogAnswer::Button { index, checked }
		},
		("button", []) => return Err(stencil_i18n::tr!("error.dialog_button_usage").into_owned()),
		_ => return Err(stencil_i18n::tr!("error.dialog_usage").into_owned()),
	};
	Ok(Word::Dialog { id, answer })
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::grammar::tokenize;

	/// `line` read.
	fn read(line: &str) -> Result<Word, String> {
		Word::parse(&tokenize(line)?)
	}

	#[test]
	fn every_word_reads() {
		for head in COMMANDS.heads() {
			let words = tokenize(head).expect("a word");
			let read = Word::parse(&words);
			assert!(
				read
					.as_ref()
					.map_or_else(|e| !e.ends_with("not a system command"), |_| true),
				"`{head}` is a system command"
			);
		}
	}

	#[test]
	fn system_commands_read_with_their_answers() {
		let lines = [
			"dialog open /a \"/b c\"",
			"dialog 3 save /tmp/x.txt",
			"dialog cancel",
			"dialog button 1 checked",
			"dialog 2 button 0",
			"notification-click build done",
			"notification-click \"id 2\"",
			"global-shortcut CmdOrCtrl+Shift+K",
			"open-files /a.txt /b.txt",
			"open-url example://open?repo=x",
			"receive /tmp/a.png \"/tmp/b c.jpg\"",
			"receive --text \"https://example.com/a b\" /tmp/a.png",
			"second-instance --repo \"\" /tmp",
			"second-instance",
			"power lock",
			"app-phase background",
			"push-token 00ff17",
			"push-token fail \"no network\"",
			"live-activity-token 80af",
			"live-activity-token g1 80b0",
			"live-activity-token g1 none",
			"live-activity-token none",
			"live-activity-answer g1 ask-7 allow-once",
			"share-finish com.apple.share.Mail.compose",
			"share-finish cancel",
			"share-finish",
			"global-input key",
			"global-input scroll -1.5 40",
			"permission input-monitoring on",
			"permission accessibility off",
		];
		let words: Vec<Word> = lines.iter().map(|l| read(l).expect(l)).collect();
		assert_eq!(words, [
			Word::Dialog {
				id:     None,
				answer: DialogAnswer::Open(vec!["/a".into(), "/b c".into()]),
			},
			Word::Dialog { id: Some(3), answer: DialogAnswer::Save("/tmp/x.txt".into()) },
			Word::Dialog { id: None, answer: DialogAnswer::Cancel },
			Word::Dialog {
				id:     None,
				answer: DialogAnswer::Button { index: 1, checked: Some(true) },
			},
			Word::Dialog { id: Some(2), answer: DialogAnswer::Button { index: 0, checked: None } },
			Word::NotificationClick { id: "build".to_owned(), action: Some("done".to_owned()) },
			Word::NotificationClick { id: "id 2".to_owned(), action: None },
			Word::GlobalShortcut("CmdOrCtrl+Shift+K".parse().unwrap()),
			Word::OpenFiles(vec!["/a.txt".into(), "/b.txt".into()]),
			Word::OpenUrl("example://open?repo=x".to_owned()),
			Word::Receive(ShareData {
				files: vec!["/tmp/a.png".into(), "/tmp/b c.jpg".into()],
				..ShareData::default()
			}),
			Word::Receive(ShareData {
				text: Some("https://example.com/a b".to_owned()),
				files: vec!["/tmp/a.png".into()],
				..ShareData::default()
			}),
			Word::SecondInstance(vec!["--repo".to_owned(), String::new(), "/tmp".to_owned()]),
			Word::SecondInstance(Vec::new()),
			Word::Power(PowerEvent::Lock),
			Word::AppPhase(AppPhase::Background),
			Word::PushToken(Ok(PushToken {
				service: PushService::Apns { sandbox: true },
				token:   "00ff17".to_owned(),
			})),
			Word::PushToken(Err("no network".to_owned())),
			Word::LiveActivityToken { id: None, token: Some("80af".to_owned()) },
			Word::LiveActivityToken { id: Some("g1".to_owned()), token: Some("80b0".to_owned()) },
			Word::LiveActivityToken { id: Some("g1".to_owned()), token: None },
			Word::LiveActivityToken { id: None, token: None },
			Word::LiveActivityAnswer {
				id:     "g1".to_owned(),
				ask:    "ask-7".to_owned(),
				answer: "allow-once".to_owned(),
			},
			Word::ShareFinish(Some("com.apple.share.Mail.compose".to_owned())),
			Word::ShareFinish(None),
			Word::ShareFinish(None),
			Word::GlobalInput(GlobalInput::KeyDown),
			Word::GlobalInput(GlobalInput::Scroll { dx: -1.5, dy: 40.0 }),
			Word::Permission { permission: Permission::InputMonitoring, granted: true },
			Word::Permission { permission: Permission::Accessibility, granted: false },
		]);
		let line = |src| read(src).unwrap_err();
		assert_eq!(
			line("dialog"),
			"dialog: expected [ID] open PATH... | save PATH | cancel | button N [checked|unchecked]"
		);
		assert_eq!(line("dialog open"), "dialog open: expected PATH... (`dialog cancel` picks none)");
		assert_eq!(line("dialog save /a /b"), "dialog save: expected one PATH");
		assert_eq!(line("dialog button x"), "dialog button: bad button index \"x\"");
		assert_eq!(line("dialog button 1 maybe"), "dialog button: expected N [checked|unchecked]");
		assert_eq!(
			line("global-shortcut Hyper+K"),
			"global-shortcut: unknown accelerator modifier `Hyper` in \"Hyper+K\""
		);
		assert_eq!(
			line("power nap"),
			"power: expected suspend|resume|display-wake|lock|unlock|low-memory, got \"nap\""
		);
		assert_eq!(
			line("app-phase asleep"),
			"app-phase: expected active|inactive|background, got \"asleep\""
		);
		assert_eq!(
			line("push-token a b c"),
			"push-token: expected TOKEN | fail \"REASON\", got 3 argument(s)"
		);
		assert_eq!(
			line("push-token"),
			"push-token: expected TOKEN | fail \"REASON\", got 0 argument(s)"
		);
		assert_eq!(
			line("live-activity-token"),
			"live-activity-token: expected [ID] TOKEN|none, got 0 argument(s)"
		);
		assert_eq!(
			line("live-activity-token g1 80b0 extra"),
			"live-activity-token: expected [ID] TOKEN|none, got 3 argument(s)"
		);
		assert_eq!(
			line("live-activity-answer g1 deny"),
			"live-activity-answer: expected ID ASK ANSWER, got 2 argument(s)"
		);
		assert_eq!(line("open-files"), "open-files: expected PATH...");
		assert_eq!(
			line("share-finish a b"),
			"share-finish: expected [SERVICE|cancel], got 2 argument(s)"
		);
		assert_eq!(line("global-input scroll 1"), "global-input: expected key | scroll DX DY");
		assert_eq!(
			line("global-input scroll x 1"),
			"global-input: expected number for dx, got \"x\""
		);
		assert_eq!(
			line("permission camera on"),
			"permission: expected accessibility|input-monitoring, got \"camera\""
		);
		assert_eq!(line("permission accessibility yes"), "permission: expected on|off, got \"yes\"");
	}

	#[test]
	fn haptic_reply_preserves_failure_message_and_rejects_ambiguous_answers() {
		assert_eq!(
			read("haptic-reply submitted"),
			Ok(Word::HapticReply { id: None, result: Ok(HapticOutcome::Submitted) })
		);
		assert_eq!(
			read("haptic-reply 12 unsupported"),
			Ok(Word::HapticReply { id: Some(12), result: Err(HostError::Unsupported) })
		);
		assert_eq!(
			read("haptic-reply 3 failed \"feedback disabled\""),
			Ok(Word::HapticReply {
				id:     Some(3),
				result: Err(HostError::Failed("feedback disabled".to_owned())),
			})
		);
		for line in [
			"haptic-reply",
			"haptic-reply delivered",
			"haptic-reply failed",
			"haptic-reply -1 submitted",
		] {
			assert!(read(line).is_err(), "{line}");
		}
	}
}
