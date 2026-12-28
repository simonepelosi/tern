//! Shared shell-integration event classification and chat session handle
//! tracking consumed by both the session daemon (`daemon/server.rs::answer`)
//! and the window session loop (`session.rs::Session::poll`).
//!
//! Centralizing OSC 133 command-boundary semantics, OSC 1337 session handle
//! parsing (`omp_session_file`, `tern_acp_session`), OSC 7577 resume events,
//! and event classification guarantees the daemon and attached windows agree
//! on command lifecycle and session state transitions.

use std::path::{Path, PathBuf};

use stencil_term::{
	Event, Notification, PermissionRequest, ReadRequest, ShellState, SurfaceId, TransferRequest,
	resume::Report as ResumeReport, status::Update,
};

/// The OSC 1337 user variable omp sets to its session file's absolute path.
pub const OMP_SESSION_VAR: &str = "omp_session_file";
/// The OSC 1337 user variable `tern acp` sets to its chat's
/// `<agent>:<session>` identifier.
pub const ACP_SESSION_VAR: &str = "tern_acp_session";

/// Validates an omp session file path: an absolute path ending in `.jsonl`
/// without control characters. On Windows an omp in WSL reports a POSIX path,
/// which [`host_omp_session`] tells apart.
pub fn parse_omp_session(value: &str) -> Option<&str> {
	let path = Path::new(value);
	((path.is_absolute() || value.starts_with('/'))
		&& path.extension().is_some_and(|ext| ext == "jsonl")
		&& !value.chars().any(char::is_control))
	.then_some(value)
}

/// Omp session file `file` as this machine's own programs open it: `None` on
/// Windows for the POSIX path an omp in WSL reports.
pub fn host_omp_session(file: &str) -> Option<&Path> {
	let path = Path::new(file);
	path.is_absolute().then_some(path)
}

/// Validates a `tern acp` chat session identifier: `<agent>:<session>`, where
/// `<agent>` is 1..=64 lowercase ASCII `[a-z0-9][a-z0-9._-]*` and `<session>`
/// is 1..=256 quote-safe `[A-Za-z0-9._:@+=/-]+`.
pub fn parse_acp_session(value: &str) -> Option<&str> {
	let (agent, session) = value.split_once(':')?;
	let agent_ok = (1..=64).contains(&agent.len())
		&& agent.bytes().enumerate().all(|(i, b)| {
			b.is_ascii_lowercase() || b.is_ascii_digit() || (i > 0 && matches!(b, b'.' | b'_' | b'-'))
		});
	let session_ok = (1..=256).contains(&session.len())
		&& session
			.bytes()
			.all(|b| b.is_ascii_alphanumeric() || b"._:@+=/-".contains(&b));
	(agent_ok && session_ok).then_some(value)
}

/// Whether a shell command exit status represents a user-initiated quit
/// (`0` or `130` / `SIGINT`), as opposed to an unexpected termination or
/// shutdown cut-off.
pub const fn command_was_quit(exit_status: i32) -> bool {
	matches!(exit_status, 0 | 130)
}

/// The chat session reported by a program running in a pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionHandle {
	/// An omp session file ([`parse_omp_session`]).
	Omp(String),
	/// A `tern acp` chat's `<agent>:<session>` ([`parse_acp_session`]).
	Acp(String),
}

/// Parsed OSC 1337 user-variable update affecting a pane's chat session handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HandleVar {
	/// `omp_session_file` report (`Some` when valid, `None` when cleared or
	/// invalid).
	OmpSession(Option<String>),
	/// `tern_acp_session` report (`Some` when valid, `None` when cleared or
	/// invalid).
	AcpSession(Option<String>),
}

/// Tracks a pane's reported chat session handle across OSC 1337 user-variable
/// reports and OSC 133 command boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HandleTracker {
	/// Active chat session reported during the current command, if any.
	pub handle: Option<SessionHandle>,
}

impl HandleTracker {
	/// Creates an empty tracker with no active session handle.
	pub const fn new() -> Self {
		Self { handle: None }
	}

	/// Applies a classified [`HandleVar`] update.
	pub fn apply_var(&mut self, var: HandleVar) {
		match var {
			HandleVar::OmpSession(Some(file)) => {
				self.handle = Some(SessionHandle::Omp(file));
			},
			HandleVar::OmpSession(None) => {
				if matches!(self.handle, Some(SessionHandle::Omp(_))) {
					self.handle = None;
				}
			},
			HandleVar::AcpSession(Some(session)) => {
				self.handle = Some(SessionHandle::Acp(session));
			},
			HandleVar::AcpSession(None) => {
				if matches!(self.handle, Some(SessionHandle::Acp(_))) {
					self.handle = None;
				}
			},
		}
	}

	/// Resets the handle when a new shell command starts.
	pub fn command_started(&mut self) {
		self.handle = None;
	}

	/// Takes the active handle when a shell command finishes.
	pub const fn command_finished(&mut self) -> Option<SessionHandle> {
		self.handle.take()
	}
}

/// Shared classification of [`stencil_term::Event`] consumed by both the
/// session daemon and window session poll loop.
#[derive(Clone, Debug, PartialEq)]
pub enum ShellEvent {
	/// Chat session handle OSC 1337 user-variable update.
	HandleVar(HandleVar),
	/// Shell command started (OSC 133;C).
	CommandStarted {
		/// Command line reported by the shell (may be empty).
		cmdline: String,
		/// Working directory at the start marker, if reported.
		cwd:     Option<String>,
	},
	/// Shell command finished (OSC 133;D or A).
	CommandFinished {
		/// Exit status reported by the shell.
		exit_status: i32,
		/// Whether the exit status indicates a user-initiated quit.
		quit:        bool,
	},
	/// Terminal window title changed (OSC 0/2).
	TitleChanged {
		/// Sanitized title string.
		title: String,
	},
	/// Shell working directory changed (OSC 7).
	CwdChanged {
		/// Decoded directory path (`None` clears it).
		path: Option<PathBuf>,
		/// Remote host named by the `file://` URL, if any.
		host: Option<String>,
	},
	/// Native shell prompt state report.
	PromptState {
		/// Reported prompt state.
		state:      ShellState,
		/// Whether this report starts a new prompt.
		new_prompt: bool,
	},
	/// Terminal bell (BEL).
	Bell,
	/// Program status update (OSC 7501 / legacy progress).
	Status(Update),
	/// Authenticated program resume report (OSC 7577).
	Resume(ResumeReport),
	/// Desktop notification request (OSC 9/99/777).
	Notification(Notification),
	/// Desktop notification dismissal by id (OSC 99).
	CloseNotification(String),
	/// TSP surface update.
	SurfaceChanged(SurfaceId),
	/// Clipboard read request (OSC 52/5522).
	ClipboardRead(ReadRequest),
	/// Clipboard permission request (OSC 52/5522).
	ClipboardPermission(PermissionRequest),
	/// File transfer permission request (OSC 5113).
	TransferRequest(TransferRequest),
	/// Window-only or unclassified terminal event.
	Other(Event),
}

/// Classifies an OSC 1337 user variable into a [`HandleVar`] if it names a
/// chat session handle variable.
pub fn classify_user_var(name: &str, value: Option<&str>) -> Option<HandleVar> {
	if name == OMP_SESSION_VAR {
		Some(HandleVar::OmpSession(value.and_then(parse_omp_session).map(str::to_owned)))
	} else if name == ACP_SESSION_VAR {
		Some(HandleVar::AcpSession(value.and_then(parse_acp_session).map(str::to_owned)))
	} else {
		None
	}
}

/// Classifies a raw [`stencil_term::Event`] into the shared [`ShellEvent`]
/// vocabulary.
pub fn classify_event(event: Event) -> ShellEvent {
	match event {
		Event::UserVar { name, value } => match classify_user_var(&name, value.as_deref()) {
			Some(var) => ShellEvent::HandleVar(var),
			None => ShellEvent::Other(Event::UserVar { name, value }),
		},
		Event::CommandStarted { cmdline, cwd } => ShellEvent::CommandStarted {
			cmdline,
			cwd: cwd.map(|dir| {
				dir.into_os_string()
					.into_string()
					.unwrap_or_else(|s| s.to_string_lossy().into_owned())
			}),
		},
		Event::CommandFinished { exit_status } => {
			ShellEvent::CommandFinished { exit_status, quit: command_was_quit(exit_status) }
		},
		Event::TitleChanged { title, .. } => ShellEvent::TitleChanged { title },
		Event::CwdChanged { path, host } => ShellEvent::CwdChanged { path, host },
		Event::PromptState { state, new_prompt } => ShellEvent::PromptState { state, new_prompt },
		Event::Bell => ShellEvent::Bell,
		Event::Status(update) => ShellEvent::Status(update),
		Event::Resume(report) => ShellEvent::Resume(report),
		Event::Notification(notification) => ShellEvent::Notification(notification),
		Event::CloseNotification(id) => ShellEvent::CloseNotification(id),
		Event::SurfaceChanged(id) => ShellEvent::SurfaceChanged(id),
		Event::ClipboardRead(request) => ShellEvent::ClipboardRead(request),
		Event::ClipboardPermission(request) => ShellEvent::ClipboardPermission(request),
		Event::TransferRequest(request) => ShellEvent::TransferRequest(request),
		other => ShellEvent::Other(other),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn classifies_user_vars_and_tracks_handle_lifecycle() {
		let mut tracker = HandleTracker::new();

		let session_path = if cfg!(windows) {
			r"C:\sessions\chat.jsonl"
		} else {
			"/tmp/chat.jsonl"
		};
		let omp_set = classify_event(Event::UserVar {
			name:  OMP_SESSION_VAR.to_owned(),
			value: Some(session_path.to_owned()),
		});
		assert_eq!(
			omp_set,
			ShellEvent::HandleVar(HandleVar::OmpSession(Some(session_path.to_owned())))
		);
		if let ShellEvent::HandleVar(var) = omp_set {
			tracker.apply_var(var);
		}
		assert_eq!(tracker.handle, Some(SessionHandle::Omp(session_path.to_owned())));

		// An omp in WSL reports a POSIX path on Windows too.
		assert_eq!(
			classify_user_var(OMP_SESSION_VAR, Some("/home/me/.omp/s.jsonl")),
			Some(HandleVar::OmpSession(Some(String::from("/home/me/.omp/s.jsonl"))))
		);

		// Clearing ACP does not clear an active omp handle.
		tracker.apply_var(HandleVar::AcpSession(None));
		assert!(matches!(tracker.handle, Some(SessionHandle::Omp(_))));

		// Invalid omp path clears the omp handle.
		let invalid_omp = classify_event(Event::UserVar {
			name:  OMP_SESSION_VAR.to_owned(),
			value: Some(String::from("relative.jsonl")),
		});
		assert_eq!(invalid_omp, ShellEvent::HandleVar(HandleVar::OmpSession(None)));
		if let ShellEvent::HandleVar(var) = invalid_omp {
			tracker.apply_var(var);
		}
		assert_eq!(tracker.handle, None);

		// Valid ACP handle sets and clears cleanly.
		let acp_set = classify_event(Event::UserVar {
			name:  ACP_SESSION_VAR.to_owned(),
			value: Some(String::from("claude:sess-1")),
		});
		assert_eq!(
			acp_set,
			ShellEvent::HandleVar(HandleVar::AcpSession(Some(String::from("claude:sess-1"))))
		);
		if let ShellEvent::HandleVar(var) = acp_set {
			tracker.apply_var(var);
		}
		assert_eq!(tracker.handle, Some(SessionHandle::Acp(String::from("claude:sess-1"))));

		// Command finished returns the handle and resets tracker state.
		assert_eq!(
			tracker.command_finished(),
			Some(SessionHandle::Acp(String::from("claude:sess-1")))
		);
		assert_eq!(tracker.handle, None);

		// Command started clears any prior handle.
		tracker.apply_var(HandleVar::AcpSession(Some(String::from("codex:xyz"))));
		tracker.command_started();
		assert_eq!(tracker.handle, None);

		// Unrelated user variables pass through as `Other`.
		let other = classify_event(Event::UserVar {
			name:  String::from("custom_var"),
			value: Some(String::from("hello")),
		});
		assert!(matches!(other, ShellEvent::Other(Event::UserVar { .. })));
	}

	#[test]
	fn classifies_command_boundaries_and_shell_events() {
		assert_eq!(
			classify_event(Event::CommandStarted {
				cmdline: String::from("cargo test"),
				cwd:     None,
			}),
			ShellEvent::CommandStarted { cmdline: String::from("cargo test"), cwd: None }
		);
		assert_eq!(
			classify_event(Event::CommandFinished { exit_status: 0 }),
			ShellEvent::CommandFinished { exit_status: 0, quit: true }
		);
		assert_eq!(
			classify_event(Event::CommandFinished { exit_status: 130 }),
			ShellEvent::CommandFinished { exit_status: 130, quit: true }
		);
		assert_eq!(
			classify_event(Event::CommandFinished { exit_status: 143 }),
			ShellEvent::CommandFinished { exit_status: 143, quit: false }
		);
		assert_eq!(
			classify_event(Event::TitleChanged {
				title: String::from("vim"),
				icon:  String::from("vim"),
			}),
			ShellEvent::TitleChanged { title: String::from("vim") }
		);
		assert_eq!(
			classify_event(Event::CwdChanged {
				path: Some(PathBuf::from("/work/stencil")),
				host: Some(String::from("devbox")),
			}),
			ShellEvent::CwdChanged {
				path: Some(PathBuf::from("/work/stencil")),
				host: Some(String::from("devbox")),
			}
		);
		assert_eq!(
			classify_event(Event::PromptState { state: ShellState::default(), new_prompt: true }),
			ShellEvent::PromptState { state: ShellState::default(), new_prompt: true }
		);
		assert_eq!(classify_event(Event::Bell), ShellEvent::Bell);
		let status = Update { record: None, entered: true, mapped: false };
		assert_eq!(classify_event(Event::Status(status.clone())), ShellEvent::Status(status));
		let notice = Notification {
			id:              String::from("n1"),
			title:           String::from("Done"),
			body:            String::new(),
			app_name:        String::new(),
			types:           Vec::new(),
			icon_names:      Vec::new(),
			icon_data:       None,
			buttons:         Vec::new(),
			sound:           String::new(),
			urgency:         stencil_term::Urgency::Normal,
			occasion:        stencil_term::Occasion::Always,
			timeout_ms:      -1,
			actions:         stencil_term::NotifyActions::default(),
			close_reporting: false,
		};
		assert_eq!(
			classify_event(Event::Notification(notice.clone())),
			ShellEvent::Notification(notice)
		);
		assert_eq!(
			classify_event(Event::CloseNotification(String::from("n1"))),
			ShellEvent::CloseNotification(String::from("n1"))
		);
		let sf = SurfaceId::new(1).expect("nonzero surface id");
		assert_eq!(classify_event(Event::SurfaceChanged(sf)), ShellEvent::SurfaceChanged(sf));
		assert!(matches!(
			classify_event(Event::ColorsChanged),
			ShellEvent::Other(Event::ColorsChanged)
		));
	}
}
