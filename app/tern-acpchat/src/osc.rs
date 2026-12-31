//! The escape sequences the chat writes around TSP: the pane title, the
//! progress ring, the program status (OSC 7501) Tern's tabs and inbox read,
//! the user variable the daemon reopens sessions by, the working directory
//! (OSC 7) and the clipboard. (Kitty's clipboard-read mode for pastes is
//! `paste::Paste`'s.)

use std::{
	iter,
	path::Path,
	time::{SystemTime, UNIX_EPOCH},
};

use sha2::{Digest as _, Sha256};
use stencil_encoding::{
	base64::{Engine as _, STANDARD},
	hex,
};

/// OSC 9;4: the indeterminate progress ring while a turn runs.
pub const BUSY: &[u8] = b"\x1b]9;4;3\x07";
/// OSC 9;4: no progress.
pub const IDLE: &[u8] = b"\x1b]9;4;0\x07";

/// OSC 7501: removes the program status record.
pub const STATUS_CLEAR: &[u8] = b"\x1b]7501;state=clear\x1b\\";
/// The most bytes a status `msg` carries before base64 (the protocol's
/// decoded limit).
const STATUS_MSG_MAX: usize = 2048;
/// The most bytes a status `model` carries (the protocol's limit).
const STATUS_MODEL_MAX: usize = 96;

/// The user variable naming the open session (`<agent>:<session>`).
pub const SESSION_VAR: &str = "tern_acp_session";

/// Environment variable carrying the per-terminal OSC 7577 token.
pub const RESUME_TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Protocol minimum sequence length limit for OSC 7577 reports.
const RESUME_MAX_BYTES: usize = 2048;

/// A program status (OSC 7501) state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
	/// Waiting for an instruction (also after the user stopped a turn).
	Idle,
	/// A turn runs.
	Working,
	/// The turn waits on the user.
	Blocked,
	/// A turn finished.
	Done,
	/// A turn failed.
	Error,
}

impl State {
	/// The protocol's name.
	const fn name(self) -> &'static str {
		match self {
			Self::Idle => "idle",
			Self::Working => "working",
			Self::Blocked => "blocked",
			Self::Done => "done",
			Self::Error => "error",
		}
	}
}

/// What a blocked turn waits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	/// A tool's permission.
	Permission,
	/// A question, a plan or a URL to visit.
	Question,
}

impl Kind {
	/// The protocol's name.
	const fn name(self) -> &'static str {
		match self {
			Self::Permission => "permission",
			Self::Question => "question",
		}
	}
}

/// Optional metadata on a program status (OSC 7501) report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatusMeta<'a> {
	/// Active model id or name (sanitized to protocol-safe ASCII, at most 96
	/// bytes).
	pub model:  Option<&'a str>,
	/// Token count for the active or finished turn (emitted when > 0 on
	/// `working`, `blocked`, `done`, or `error`).
	pub tokens: Option<u64>,
}

/// OSC 7501: the program status report `state=<state>[:kind=<kind>]:app=<app>
/// [:msg=<base64>][:model=<model>][:tokens=<n>]`, terminated by ST. `kind`
/// goes with [`State::Blocked`] only, `msg` with blocked and error only (one
/// control-free line of at most 2048 bytes, dropped when nothing printable
/// remains), and `tokens` with `working`, `blocked`, `done` and `error` when
/// non-zero.
pub fn status(
	state: State,
	kind: Option<Kind>,
	app: &str,
	msg: Option<&str>,
	meta: StatusMeta<'_>,
) -> Vec<u8> {
	let mut body = format!("state={}", state.name());
	if state == State::Blocked
		&& let Some(kind) = kind
	{
		body.push_str(":kind=");
		body.push_str(kind.name());
	}
	let app: String = app
		.chars()
		.filter(|c| !c.is_control() && !matches!(c, ':' | ';' | '='))
		.collect();
	body.push_str(":app=");
	body.push_str(&app);
	if matches!(state, State::Blocked | State::Error)
		&& let Some(line) = msg.and_then(status_line)
	{
		body.push_str(":msg=");
		body.push_str(&STANDARD.encode(line));
	}
	if let Some(model) = meta.model.and_then(status_model) {
		body.push_str(":model=");
		body.push_str(&model);
	}
	if matches!(state, State::Working | State::Blocked | State::Done | State::Error)
		&& let Some(tokens) = meta.tokens.filter(|&n| n > 0)
	{
		body.push_str(":tokens=");
		body.push_str(&tokens.to_string());
	}
	format!("\x1b]7501;{body}\x1b\\").into_bytes()
}

/// Sanitizes `model` to OSC 7501 `model` characters (`alnum | _ | . | + | - |
/// /`), mapping whitespace and `:` to `-`, capped at [`STATUS_MODEL_MAX`]
/// bytes.
fn status_model(model: &str) -> Option<String> {
	let clean: String = model
		.chars()
		.filter_map(|c| {
			if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-' | '/') {
				Some(c)
			} else if c.is_ascii_whitespace() || c == ':' {
				Some('-')
			} else {
				None
			}
		})
		.take(STATUS_MODEL_MAX)
		.collect();
	(!clean.is_empty()).then_some(clean)
}

/// `text` as one line without control characters, whitespace runs collapsed,
/// cut to [`STATUS_MSG_MAX`] bytes on a character boundary; `None` when
/// empty.
fn status_line(text: &str) -> Option<String> {
	let mut line = String::with_capacity(text.len().min(STATUS_MSG_MAX));
	for word in text
		.split(|c: char| c.is_whitespace() || c.is_control())
		.filter(|w| !w.is_empty())
	{
		let sep = usize::from(!line.is_empty());
		if line.len() + sep + word.len() > STATUS_MSG_MAX {
			if sep == 1 && line.len() < STATUS_MSG_MAX {
				line.push(' ');
			}
			let room = STATUS_MSG_MAX.saturating_sub(line.len());
			line.push_str(&word[..word.floor_char_boundary(room)]);
			break;
		}
		if sep == 1 {
			line.push(' ');
		}
		line.push_str(word);
	}
	let line = line.trim_end().to_owned();
	(!line.is_empty()).then_some(line)
}

/// OSC 2: the pane title, control characters blanked so it can't end early.
pub fn title(text: &str) -> Vec<u8> {
	let clean: String = text
		.chars()
		.map(|c| if c.is_control() { ' ' } else { c })
		.collect();
	format!("\x1b]2;{clean}\x07").into_bytes()
}

/// OSC 1337 `SetUserVar`: `name` set to `value` (base64 on the wire).
pub fn user_var(name: &str, value: &str) -> Vec<u8> {
	format!("\x1b]1337;SetUserVar={name}={}\x07", STANDARD.encode(value)).into_bytes()
}

/// How the daemon reopens `agent`'s session `session`: the session variable
/// and, given a `token`, the [`resume`] report (or [`resume_clear`], so that
/// none of an earlier session stays when it can't be made).
///
/// The variable can't carry `flags`, so a chat that has some and can't report
/// them clears it: it must not reopen without its sandbox or denied tools.
pub fn reopen(
	exe: Option<&str>,
	agent: &str,
	session: &str,
	cwd: &Path,
	flags: &[String],
	token: Option<&str>,
) -> Vec<u8> {
	let report = token.and_then(|token| resume(exe, agent, session, cwd, flags, token));
	let mut out = if report.is_some() || flags.is_empty() {
		user_var(SESSION_VAR, &format!("{agent}:{session}"))
	} else {
		tracing::warn!("the agent's flags can't be saved; the chat won't reopen by itself");
		user_var(SESSION_VAR, "")
	};
	if let Some(seq) = report.or_else(|| token.and_then(resume_clear)) {
		out.extend_from_slice(&seq);
	}
	out
}

/// OSC 7577: reports how to resume `tern acp` on `agent`'s `session` in `cwd`
/// with Tern's console program `exe` ([`crate::Launch::exe`]; `tern` when it
/// is `None`, relative or holds control characters) and the agent's own
/// `flags` ([`crate::Forward::resume`]), authenticated with `token`. Returns
/// `None` if the sequence cannot fit within the protocol limit or contains
/// control characters; it never leaves out a flag.
fn resume(
	exe: Option<&str>,
	agent: &str,
	session: &str,
	cwd: &Path,
	flags: &[String],
	token: &str,
) -> Option<Vec<u8>> {
	let pid = std::process::id();
	let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
	if pid == 0 || now == 0 {
		return None;
	}
	let exe = exe
		.filter(|p| Path::new(p).is_absolute() && !p.chars().any(char::is_control))
		.unwrap_or("tern");
	let target = format!("{agent}:{session}");
	let mut body = format!("pid={pid}:time={now}:argv={}", STANDARD.encode(exe));
	for arg in iter::once("acp")
		.chain(flags.iter().map(String::as_str))
		.chain(["--resume", &target])
	{
		if arg.len() > RESUME_MAX_BYTES || arg.chars().any(char::is_control) {
			return None;
		}
		body.push(',');
		STANDARD.encode_string(arg, &mut body);
	}
	if let Some(dir) = cwd.to_str()
		&& cwd.is_absolute()
		&& !dir.chars().any(char::is_control)
	{
		body.push_str(":cwd=");
		body.push_str(&STANDARD.encode(dir));
	}
	let seq = sign_resume(&body, token);
	(seq.len() <= RESUME_MAX_BYTES).then_some(seq)
}

/// OSC 7577: removes this process's resume record on user-initiated quit.
pub fn resume_clear(token: &str) -> Option<Vec<u8>> {
	let pid = std::process::id();
	let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
	if pid == 0 || now == 0 {
		return None;
	}
	Some(sign_resume(&format!("pid={pid}:time={now}:clear=1"), token))
}

/// Signs an OSC 7577 `body` (without `:mac=`) with `token` and wraps it in
/// `ESC ] 7577 ; ... ESC \`.
fn sign_resume(body: &str, token: &str) -> Vec<u8> {
	let mut hasher = Sha256::new();
	hasher.update(body.as_bytes());
	hasher.update(b":");
	hasher.update(token.as_bytes());
	let digest: [u8; 32] = hasher.finalize().into();
	let mac = hex::encode(&digest);
	format!("\x1b]7577;{body}:mac={mac}\x1b\\").into_bytes()
}

/// OSC 7: the working directory as a `file://` URL, so Tern shows the
/// folder and splits start there; nothing for a relative `dir`.
pub fn place(dir: &Path) -> Vec<u8> {
	stencil_os::path::file_url(dir).map_or_default(|url| format!("\x1b]7;{url}\x07").into_bytes())
}

/// OSC 52: `text` onto the system clipboard.
pub fn copy(text: &str) -> Vec<u8> {
	format!("\x1b]52;c;{}\x07", STANDARD.encode(text)).into_bytes()
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The decoded `msg` of report `bytes`.
	fn msg_of(bytes: &[u8]) -> Option<String> {
		let text = std::str::from_utf8(bytes).expect("utf-8");
		let body = text.strip_circumfix("\x1b]7501;", "\x1b\\")?;
		let encoded = body.split(':').find_map(|f| f.strip_prefix("msg="))?;
		let decoded = STANDARD.decode(encoded).expect("base64");
		Some(String::from_utf8(decoded).expect("utf-8"))
	}

	#[test]
	fn reports_carry_kind_and_msg_only_where_the_protocol_reads_them() {
		let empty = StatusMeta::default();
		assert_eq!(
			status(State::Working, None, "claude", Some("x"), empty),
			b"\x1b]7501;state=working:app=claude\x1b\\"
		);
		assert_eq!(
			status(State::Done, Some(Kind::Question), "claude", None, empty),
			b"\x1b]7501;state=done:app=claude\x1b\\"
		);
		let blocked =
			status(State::Blocked, Some(Kind::Permission), "codex", Some("Run npm test"), empty);
		assert!(blocked.starts_with(b"\x1b]7501;state=blocked:kind=permission:app=codex:msg="));
		assert_eq!(msg_of(&blocked).as_deref(), Some("Run npm test"));
		let error = status(State::Error, None, "gemini", Some("  quota\n\texceeded \x07 "), empty);
		assert_eq!(msg_of(&error).as_deref(), Some("quota exceeded"));
		assert_eq!(
			status(State::Error, None, "gemini", Some(" \n "), empty),
			b"\x1b]7501;state=error:app=gemini\x1b\\"
		);
		assert_eq!(STATUS_CLEAR, b"\x1b]7501;state=clear\x1b\\");
	}

	#[test]
	fn reports_carry_sanitized_model_and_nonzero_tokens() {
		let meta = StatusMeta { model: Some("Claude Opus 4.5"), tokens: Some(182_000) };
		assert_eq!(
			status(State::Working, None, "omp", None, meta),
			b"\x1b]7501;state=working:app=omp:model=Claude-Opus-4.5:tokens=182000\x1b\\"
		);
		// Idle drops tokens; zero tokens is omitted.
		assert_eq!(
			status(State::Idle, None, "omp", None, meta),
			b"\x1b]7501;state=idle:app=omp:model=Claude-Opus-4.5\x1b\\"
		);
		assert_eq!(
			status(State::Done, None, "omp", None, StatusMeta {
				model:  Some("anthropic:claude/opus"),
				tokens: Some(0),
			}),
			b"\x1b]7501;state=done:app=omp:model=anthropic-claude/opus\x1b\\"
		);
		let long = "a".repeat(120);
		assert_eq!(status_model(&long).map(|s| s.len()), Some(STATUS_MODEL_MAX));
	}

	#[test]
	fn a_status_msg_is_one_line_within_the_limit() {
		let long = format!("{} {}", "a".repeat(2000), "é".repeat(100));
		let line = status_line(&long).expect("a line");
		assert!(line.len() <= STATUS_MSG_MAX);
		assert!(line.starts_with(&"a".repeat(2000)));
		assert!(line.ends_with('é'));
		assert_eq!(status_line("one\r\ntwo"), Some("one two".to_owned()));
		let app = status(State::Idle, None, "my:app;x", None, StatusMeta::default());
		assert_eq!(app, b"\x1b]7501;state=idle:app=myappx\x1b\\");
	}

	#[test]
	fn a_chat_reopens_with_its_flags_or_not_by_itself() {
		let cwd = std::env::current_dir().expect("cwd");
		let named = String::from_utf8(user_var(SESSION_VAR, "copilot:s:1")).expect("utf-8");
		let unnamed = String::from_utf8(user_var(SESSION_VAR, "")).expect("utf-8");
		let report = |flags: &[String], token| {
			String::from_utf8(reopen(None, "copilot", "s:1", &cwd, flags, token)).expect("utf-8")
		};
		let argv = |report: &str| -> Vec<String> {
			let (_, rest) = report.split_once(":argv=").expect("a command");
			let decode = |arg| STANDARD.decode(arg).expect("base64");
			let args = rest.split(':').next().expect("its words").split(',');
			args
				.map(|arg| String::from_utf8(decode(arg)).expect("utf-8"))
				.collect()
		};
		let flags = ["--sandbox", "--deny-tool", "shell(git push)", "it's \u{e9}"].map(String::from);
		let kept = report(&flags, Some("token"));
		assert!(kept.starts_with(&named), "{kept:?}");
		assert_eq!(
			argv(&kept),
			[&["tern", "acp"], flags.each_ref().map(String::as_str).as_slice(), &[
				"--resume",
				"copilot:s:1"
			],]
			.concat()
		);
		// Without flags the session alone is enough.
		assert_eq!(argv(&report(&[], Some("token"))), ["tern", "acp", "--resume", "copilot:s:1"]);
		assert_eq!(report(&[], None), named);
		// With flags no report can carry, nothing names the chat.
		assert_eq!(report(&flags, None), unnamed);
		for lost in ["a\nb".to_owned(), "a".repeat(RESUME_MAX_BYTES)] {
			let report = report(&["--deny-tool".to_owned(), lost], Some("token"));
			assert!(report.starts_with(&unnamed), "{report:?}");
			assert!(report.contains(":clear=1") && !report.contains("argv="), "{report:?}");
		}
	}

	#[test]
	fn the_place_is_a_file_url() {
		assert_eq!(place(Path::new("/work/my app")), b"\x1b]7;file:///work/my%20app\x07");
	}
}
