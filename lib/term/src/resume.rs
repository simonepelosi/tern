//! OSC 7577, the Program Resume Protocol: how a program tells the terminal to
//! resume it after a terminal restart.
//!
//! Specification: <https://www.superlogical.com/rex/docs/build/program-resume>.
//!
//! Each terminal creates a fresh, cryptographically random [`Token`] and sets
//! [`TOKEN_ENV`] (`OSC7577_TOKEN`) in the initial environment of the first
//! process on its pseudoterminal. Programs prove they know the token by ending
//! every report with `:mac=<sha256(prefix + ":" + token)>`.
//!
//! [`Verifier`] authenticates and parses reports strictly in the required
//! order:
//!
//! 1. `?` (reserved), missing token, missing/non-trailing/wrong `mac`, or
//!    missing/malformed/out-of-window/non-monotonic `time` → **ignored** (no
//!    effect on stored records).
//! 2. Once `mac` and `time` check out, any syntax error, repeated key, unknown
//!    `need` key, limit violation, invalid base64, invalid UTF-8, control
//!    character, or relative path → **rejected** ([`Report::Reject`], which
//!    tells the host to drop all records owned by that `pid`).
//!
//! Resume state is never cleared by unauthenticated terminal escape sequences
//! (RIS, DECSTR, alternate screen switches, display/scrollback erases, or
//! OSC 133 prompt marks), and the token is never exposed in snapshots or logs.

use std::{fmt, path::Path};

use sha2::{Digest as _, Sha256};
use stencil_encoding::{
	base64::{Engine as _, STANDARD, STANDARD_NO_PAD},
	hex,
};
use web_time::{SystemTime, UNIX_EPOCH};

/// Environment variable carrying the per-terminal authentication token.
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Environment variable carrying the path to a one-time file of
/// newline-delimited resume arguments handed to an integrated shell, which
/// runs them at (fish: just before) its first prompt.
pub const RESUME_FILE_ENV: &str = "TERN_RESUME_FILE";

/// Maximum total byte length of a report sequence (`OSC` through `ST`).
///
/// The protocol requires accepting at least 2048 bytes; 16 KiB leaves headroom
/// for long session paths and argument lists while bounding memory.
pub(crate) const MAX_SEQUENCE: usize = 16_384;

/// Maximum number of elements in `argv` (protocol minimum: 64).
pub const MAX_ARGV: usize = 256;

/// Allowed clock skew between a report's `time` and the terminal's clock, in
/// seconds (protocol recommendation: 60 seconds).
pub const TIME_WINDOW: u64 = 60;

/// Maximum number of owning pids whose last accepted timestamp is remembered
/// for per-pid monotonicity checks.
const MAX_TRACKED_PIDS: usize = 256;

/// Protocol keys implemented by this terminal (checked against `need`).
const IMPLEMENTED_KEYS: &[&[u8]] = &[b"pid", b"time", b"mac", b"argv", b"cwd", b"clear", b"need"];

/// A per-terminal OSC 7577 authentication token (22–64 chars of
/// `[A-Za-z0-9_-]`).
///
/// [`Debug`] redacts the value so it cannot leak into logs or traces.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl fmt::Debug for Token {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("Token(<redacted>)")
	}
}

impl Token {
	/// Generates a fresh 256-bit cryptographically random token (43 URL-safe
	/// base64 characters without padding).
	///
	/// Returns `None` if the OS random source fails; never falls back to a
	/// predictable value.
	#[cfg(native)]
	#[must_use]
	pub fn generate() -> Option<Self> {
		let mut bytes = [0u8; 32];
		if let Err(error) = getrandom::fill(&mut bytes) {
			tracing::warn!(%error, "cannot generate OSC 7577 resume token");
			return None;
		}
		Some(Self(stencil_encoding::base64::URL_SAFE_NO_PAD.encode(bytes)))
	}

	/// Validates and wraps an existing token (22–64 ASCII characters of
	/// `[A-Za-z0-9_-]`), for adopting a handed-over terminal or testing.
	#[must_use]
	pub fn parse(raw: String) -> Option<Self> {
		let ok = (22..=64).contains(&raw.len())
			&& raw
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
		ok.then_some(Self(raw))
	}

	/// The raw token string, solely for setting [`TOKEN_ENV`] on the initial
	/// child process or handing an already-running terminal to a successor
	/// daemon over a private channel.
	#[must_use]
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Computes `SHA-256(prefix || ":" || token)`.
	#[must_use]
	pub fn compute_mac(&self, prefix: &[u8]) -> [u8; 32] {
		let mut hasher = Sha256::new();
		hasher.update(prefix);
		hasher.update(b":");
		hasher.update(self.0.as_bytes());
		hasher.finalize().into()
	}
}

/// The outcome of a verified OSC 7577 report that passed `mac` and `time`
/// checks.
///
/// Ignored reports (bad/missing `mac`, bad/stale/replayed `time`, reserved `?`,
/// or missing token) produce no [`Report`] at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
	/// Valid resume command report for owning process `pid`.
	Set {
		/// Owning process id.
		pid:  u32,
		/// Unix timestamp (seconds) reported by the program.
		time: u64,
		/// Resume command and arguments (`argv[0]` is a bare non-`-` name or
		/// an absolute path; no element contains control characters).
		argv: Vec<String>,
		/// Explicit absolute working directory from the `cwd` key, if sent.
		cwd:  Option<String>,
	},
	/// Valid request to remove any stored record for owning process `pid`.
	Clear {
		/// Owning process id.
		pid:  u32,
		/// Unix timestamp (seconds) reported by the program.
		time: u64,
	},
	/// Authenticated report (`mac` and `time` valid) rejected for malformed
	/// syntax, unsupported `need`, exceeded limits, or invalid field values.
	///
	/// The host MUST remove all records owned by `pid` when `Some`.
	Reject {
		/// Usable owning process id, if one could be unambiguously extracted.
		pid: Option<u32>,
	},
}

/// Per-terminal OSC 7577 report verifier held by [`crate::Screen`].
///
/// Holds the terminal's secret [`Token`] and the last accepted timestamp per
/// owning `pid`. Never cleared by terminal resets or prompt marks, and never
/// serialized into screen snapshots.
#[derive(Clone, Debug, Default)]
pub struct Verifier {
	/// Secret token set in the initial child environment; `None` when program
	/// resumption is disabled for this terminal (e.g. remote mirror or root).
	token:     Option<Token>,
	/// Least-recently-updated `(pid, last_accepted_time)` pairs, bounded by
	/// [`MAX_TRACKED_PIDS`].
	last_time: Vec<(u32, u64)>,
}

impl Verifier {
	/// Installs the terminal's authentication token.
	pub fn set_token(&mut self, token: Token) {
		self.token = Some(token);
	}

	/// The terminal's authentication token, if enabled.
	#[must_use]
	pub const fn token(&self) -> Option<&Token> {
		self.token.as_ref()
	}

	/// Verifies and parses an OSC 7577 `body` (everything after `7577;`) using
	/// the current wall clock, returning `None` if the report must be ignored.
	///
	/// `whole_len` is the byte length of the full escape sequence (`OSC`
	/// through `ST`).
	pub fn verify(&mut self, body: &[u8], whole_len: usize) -> Option<Report> {
		let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
		self.verify_at(body, whole_len, now)
	}

	/// Like [`Self::verify`], against an explicit Unix timestamp `now` (in
	/// seconds) for deterministic testing.
	pub fn verify_at(&mut self, body: &[u8], whole_len: usize, now: u64) -> Option<Report> {
		// `?` is reserved for future use and MUST be ignored.
		if body == b"?" {
			return None;
		}
		let token = self.token.as_ref()?;

		// 1. Verify trailing `:mac=<64 lowercase hex>` before inspecting any
		//    other field.
		let (prefix, mac) = split_trailing_mac(body)?;
		let expected = token.compute_mac(prefix);
		if !ct_eq(&expected, &mac) {
			tracing::debug!("ignored OSC 7577 report with mismatched mac");
			return None;
		}

		// 2. Verify `time` (and per-pid monotonicity) before rejecting anything.
		let time = precheck_time(prefix, now)?;
		let owner_pid = extract_unique_pid(prefix);
		if let Some(pid) = owner_pid
			&& self.last_time(pid).is_some_and(|last| time < last)
		{
			tracing::debug!(pid, time, "ignored out-of-order OSC 7577 report");
			return None;
		}

		// 3. Authenticated and timely: any error from here is a Rejection that
		//    clears records for `owner_pid`.
		if whole_len > MAX_SEQUENCE {
			tracing::debug!(bytes = whole_len, "rejected oversized OSC 7577 report");
			return Some(Report::Reject { pid: owner_pid });
		}
		let Some(parsed) = parse_strict(prefix) else {
			tracing::debug!("rejected malformed OSC 7577 report");
			return Some(Report::Reject { pid: owner_pid });
		};

		self.remember_time(parsed.pid, parsed.time);
		Some(match parsed.action {
			Action::Clear => Report::Clear { pid: parsed.pid, time: parsed.time },
			Action::Set { argv, cwd } => Report::Set { pid: parsed.pid, time: parsed.time, argv, cwd },
		})
	}

	/// Last accepted timestamp for `pid`, if any.
	fn last_time(&self, pid: u32) -> Option<u64> {
		self
			.last_time
			.iter()
			.find(|&&(p, _)| p == pid)
			.map(|&(_, t)| t)
	}

	/// Records `time` as the last accepted timestamp for `pid`.
	fn remember_time(&mut self, pid: u32, time: u64) {
		if let Some(at) = self.last_time.iter().position(|&(p, _)| p == pid) {
			self.last_time.remove(at);
		} else if self.last_time.len() >= MAX_TRACKED_PIDS {
			self.last_time.remove(0);
		}
		self.last_time.push((pid, time));
	}
}

/// Validates a resume `argv` element list for safety (used both when parsing
/// reports and as defense-in-depth when loading persisted state from disk).
#[must_use]
pub fn valid_argv(argv: &[String]) -> bool {
	let Some(first) = argv.first() else {
		return false;
	};
	if argv.len() > MAX_ARGV || !is_valid_program(first) {
		return false;
	}
	argv.iter().all(|arg| !arg.chars().any(char::is_control))
}

/// Validates an explicit `cwd` path (non-empty, absolute, no control chars).
#[must_use]
pub fn valid_cwd(cwd: &str) -> bool {
	!cwd.is_empty() && !cwd.chars().any(char::is_control) && is_absolute_path(cwd)
}

/// Encodes `argv` as one argument per LF-terminated line for a one-time shell
/// resume file (`TERN_RESUME_FILE`).
///
/// Lossless because valid OSC 7577 arguments never contain control characters
/// (including `\n`, `\r`, or `\0`). Returns `None` if `argv` fails
/// [`valid_argv`].
#[must_use]
pub fn encode_resume_file(argv: &[String]) -> Option<String> {
	if !valid_argv(argv) {
		return None;
	}
	let cap: usize = argv.iter().map(|s| s.len() + 1).sum();
	let mut out = String::with_capacity(cap);
	for arg in argv {
		out.push_str(arg);
		out.push('\n');
	}
	Some(out)
}

/// Formats a complete OSC 7577 escape sequence (`ESC ] 7577 ; ... ESC \`)
/// authenticated with `token`.
///
/// Pass `Some(argv)` for a set report or `None` for a `clear=1` report.
/// Returns `None` if `pid == 0`, `time == 0`, `argv` is invalid, or `cwd` is
/// invalid.
#[must_use]
pub fn format_report(
	pid: u32,
	time: u64,
	argv: Option<&[&str]>,
	cwd: Option<&str>,
	token: &str,
) -> Option<Vec<u8>> {
	if pid == 0 || time == 0 {
		return None;
	}
	let mut body = format!("pid={pid}:time={time}");
	match argv {
		Some(args) => {
			let first = *args.first()?;
			if args.len() > MAX_ARGV
				|| !is_valid_program(first)
				|| args.iter().any(|a| a.chars().any(char::is_control))
			{
				return None;
			}
			body.push_str(":argv=");
			for (i, arg) in args.iter().enumerate() {
				if i > 0 {
					body.push(',');
				}
				if !arg.is_empty() {
					body.push_str(&STANDARD.encode(arg));
				}
			}
			if let Some(dir) = cwd {
				if !valid_cwd(dir) {
					return None;
				}
				body.push_str(":cwd=");
				body.push_str(&STANDARD.encode(dir));
			}
		},
		None => {
			body.push_str(":clear=1");
		},
	}
	let mut hasher = Sha256::new();
	hasher.update(body.as_bytes());
	hasher.update(b":");
	hasher.update(token.as_bytes());
	let digest: [u8; 32] = hasher.finalize().into();
	let mac = hex::encode(&digest);
	Some(format!("\x1b]7577;{body}:mac={mac}\x1b\\").into_bytes())
}

/// Validated report payload after strict parsing.
struct Parsed {
	pid:    u32,
	time:   u64,
	action: Action,
}

/// Parsed set or clear action.
enum Action {
	Set { argv: Vec<String>, cwd: Option<String> },
	Clear,
}

/// Splits the required trailing `:mac=<64 lowercase hex>` from `body`.
fn split_trailing_mac(body: &[u8]) -> Option<(&[u8], [u8; 32])> {
	const TAIL_LEN: usize = b":mac=".len() + 64;
	let split = body.len().checked_sub(TAIL_LEN)?;
	if split == 0 {
		return None;
	}
	let (prefix, tail) = body.split_at(split);
	let mac_hex = tail.strip_prefix(b":mac=")?;
	// Grammar requires lowercase `[0-9a-f]{64}`.
	if !mac_hex
		.iter()
		.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
	{
		return None;
	}
	let mac = hex::decode_array::<32>(mac_hex)?;
	Some((prefix, mac))
}

/// Constant-time 32-byte digest comparison.
fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
	let mut diff = 0u8;
	for (&x, &y) in a.iter().zip(b.iter()) {
		diff |= x ^ y;
	}
	diff == 0
}

/// Pre-checks every `time=` pair in `prefix` before any rejection can happen:
/// at least one `time=` pair must exist, and every one must match
/// `[1-9][0-9]*`, fit in `u64`, and lie within `±TIME_WINDOW` of `now`.
fn precheck_time(prefix: &[u8], now: u64) -> Option<u64> {
	let mut found = None;
	for pair in prefix.split(|&b| b == b':') {
		let Some(eq) = pair.iter().position(|&b| b == b'=') else {
			continue;
		};
		if &pair[..eq] != b"time" {
			continue;
		}
		let t = parse_positive_u64(&pair[eq + 1..])?;
		if t.abs_diff(now) > TIME_WINDOW {
			return None;
		}
		found = Some(t);
	}
	found
}

/// Extracts the owning `pid` when `prefix` contains exactly one valid `pid=`
/// pair that fits in a usable OS process id.
fn extract_unique_pid(prefix: &[u8]) -> Option<u32> {
	let mut found = None;
	for pair in prefix.split(|&b| b == b':') {
		let Some(eq) = pair.iter().position(|&b| b == b'=') else {
			continue;
		};
		if &pair[..eq] != b"pid" {
			continue;
		}
		if found.is_some() {
			return None;
		}
		found = Some(parse_pid(&pair[eq + 1..])?);
	}
	found
}

/// Strictly parses all `key=value` pairs in `prefix` after `mac` and `time`
/// checks have already passed.
fn parse_strict(prefix: &[u8]) -> Option<Parsed> {
	let mut seen: Vec<&[u8]> = Vec::with_capacity(8);
	let mut pid: Option<u32> = None;
	let mut time: Option<u64> = None;
	let mut argv_raw: Option<&[u8]> = None;
	let mut cwd_raw: Option<&[u8]> = None;
	let mut clear_raw: Option<&[u8]> = None;
	let mut need_raw: Option<&[u8]> = None;

	for pair in prefix.split(|&b| b == b':') {
		let eq = pair.iter().position(|&b| b == b'=')?;
		let key = &pair[..eq];
		let value = &pair[eq + 1..];

		if key.is_empty()
			|| !key.iter().all(u8::is_ascii_lowercase)
			|| !value.iter().all(|&b| is_value_byte(b))
		{
			return None;
		}
		// `mac` already appeared at the end; any earlier occurrence is a repeat.
		if key == b"mac" || seen.contains(&key) {
			return None;
		}
		seen.push(key);

		match key {
			b"pid" => pid = Some(parse_pid(value)?),
			b"time" => time = Some(parse_positive_u64(value)?),
			b"argv" => argv_raw = Some(value),
			b"cwd" => cwd_raw = Some(value),
			b"clear" => clear_raw = Some(value),
			b"need" => need_raw = Some(value),
			// Unknown keys are ignored unless listed in `need`.
			_ => {},
		}
	}

	let pid = pid?;
	let time = time?;

	// `need`: every listed key must be a valid key name we implement.
	if let Some(need) = need_raw {
		if need.is_empty() {
			return None;
		}
		for required in need.split(|&b| b == b',') {
			if required.is_empty()
				|| !required.iter().all(u8::is_ascii_lowercase)
				|| !IMPLEMENTED_KEYS.contains(&required)
			{
				return None;
			}
		}
	}

	// Validate `cwd` if present.
	let cwd = match cwd_raw {
		Some(raw) => {
			if raw.is_empty() {
				return None;
			}
			let decoded = decode_base64_utf8(raw)?;
			if !valid_cwd(&decoded) {
				return None;
			}
			Some(decoded)
		},
		None => None,
	};

	// Exactly one of `argv` and `clear` must be present.
	match (argv_raw, clear_raw) {
		(Some(_), Some(_)) | (None, None) => None,
		(None, Some(clear)) => {
			if clear != b"1" {
				return None;
			}
			Some(Parsed { pid, time, action: Action::Clear })
		},
		(Some(raw), None) => {
			let mut argv = Vec::new();
			for (index, elem) in raw.split(|&b| b == b',').enumerate() {
				if index >= MAX_ARGV {
					return None;
				}
				if elem.is_empty() {
					// Empty elements are allowed anywhere except as argv[0].
					if index == 0 {
						return None;
					}
					argv.push(String::new());
				} else {
					argv.push(decode_base64_utf8(elem)?);
				}
			}
			if !valid_argv(&argv) {
				return None;
			}
			Some(Parsed { pid, time, action: Action::Set { argv, cwd } })
		},
	}
}

/// Parses `[1-9][0-9]*` into a `u64`.
fn parse_positive_u64(bytes: &[u8]) -> Option<u64> {
	let (&first, rest) = bytes.split_first()?;
	if !matches!(first, b'1'..=b'9') || !rest.iter().all(u8::is_ascii_digit) {
		return None;
	}
	std::str::from_utf8(bytes).ok()?.parse().ok()
}

/// Parses `[1-9][0-9]*` into a usable OS process id (`u32`, fitting `pid_t` on
/// Unix).
fn parse_pid(bytes: &[u8]) -> Option<u32> {
	let raw = parse_positive_u64(bytes)?;
	let pid = u32::try_from(raw).ok()?;
	#[cfg(unix)]
	if libc::pid_t::try_from(pid).is_err() {
		return None;
	}
	Some(pid)
}

/// Decodes a standard base64 UTF-8 value with no control characters.
///
/// Padding is optional when omitted altogether, and MUST be canonical when any
/// `=` padding byte is present.
fn decode_base64_utf8(bytes: &[u8]) -> Option<String> {
	let decoded = if bytes.contains(&b'=') {
		STANDARD.decode(bytes).ok()?
	} else {
		STANDARD_NO_PAD.decode(bytes).ok()?
	};
	let text = String::from_utf8(decoded).ok()?;
	(!text.chars().any(char::is_control)).then_some(text)
}

/// Whether `b` is allowed in a protocol `value` (`[A-Za-z0-9_.,+/=-]`).
const fn is_value_byte(b: u8) -> bool {
	b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
}

/// Whether `path` is an absolute path on the host platform.
fn is_absolute_path(path: &str) -> bool {
	#[cfg(windows)]
	{
		Path::new(path).is_absolute()
	}
	#[cfg(not(windows))]
	{
		let _ = Path::new(path);
		path.starts_with('/')
	}
}

/// Whether `arg0` is a valid resume executable: an absolute path or a bare
/// command name (no path separators, not starting with `-`, not `.` or `..`).
fn is_valid_program(arg0: &str) -> bool {
	if arg0.is_empty() {
		return false;
	}
	if is_absolute_path(arg0) {
		return true;
	}
	#[cfg(windows)]
	let has_sep = arg0.contains(['/', '\\', ':']);
	#[cfg(not(windows))]
	let has_sep = arg0.contains('/');
	!has_sep && !arg0.starts_with('-') && arg0 != "." && arg0 != ".."
}

#[cfg(test)]
mod tests {
	use super::*;

	const SPEC_TOKEN: &str = "dummy-token-replace-me";
	const SPEC_TIME: u64 = 1_795_543_200;

	fn verifier() -> Verifier {
		let mut v = Verifier::default();
		v.set_token(Token::parse(SPEC_TOKEN.to_owned()).expect("spec token valid"));
		v
	}

	fn signed(prefix: &str) -> Vec<u8> {
		let tok = Token::parse(SPEC_TOKEN.to_owned()).unwrap();
		let mac = hex::encode(&tok.compute_mac(prefix.as_bytes()));
		format!("{prefix}:mac={mac}").into_bytes()
	}

	fn seq_len(body: &[u8]) -> usize {
		b"\x1b]7577;".len() + body.len() + b"\x1b\\".len()
	}

	#[test]
	fn spec_valid_examples_verify_verbatim() {
		let mut v = verifier();

		// Example 1: Neovim set + clear at the same timestamp.
		let nvim = b"pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b";
		assert_eq!(
			v.verify_at(nvim, seq_len(nvim), SPEC_TIME),
			Some(Report::Set {
				pid:  74877,
				time: SPEC_TIME,
				argv: vec![
					"nvim".into(),
					"-S".into(),
					"/home/user/.local/state/nvim/sessions/8f2c1d.vim".into(),
				],
				cwd:  None,
			})
		);

		let nvim_clear = b"pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";
		assert_eq!(
			v.verify_at(nvim_clear, seq_len(nvim_clear), SPEC_TIME),
			Some(Report::Clear { pid: 74877, time: SPEC_TIME })
		);

		// Example 2: lazygit with cwd.
		let lazygit = b"pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
		assert_eq!(
			v.verify_at(lazygit, seq_len(lazygit), SPEC_TIME),
			Some(Report::Set {
				pid:  74877,
				time: SPEC_TIME,
				argv: vec!["lazygit".into()],
				cwd:  Some("/home/user/src/project".into()),
			})
		);

		// Example 3: resume-wrap ssh devbox (unpadded base64 elements).
		let wrap = b"pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65";
		assert_eq!(
			v.verify_at(wrap, seq_len(wrap), SPEC_TIME),
			Some(Report::Set {
				pid:  90412,
				time: SPEC_TIME,
				argv: vec!["resume-wrap".into(), "ssh".into(), "devbox".into()],
				cwd:  None,
			})
		);
	}

	#[test]
	fn spec_invalid_reports_distinguish_ignore_and_reject() {
		let mut v = verifier();

		// Ignored: wrong mac, missing mac, mac not last, stale time, missing
		// time, `?`.
		let bad_mac = format!("pid=74877:time={SPEC_TIME}:argv=bnZpbQ==:mac={}", "0".repeat(64));
		assert_eq!(v.verify_at(bad_mac.as_bytes(), seq_len(bad_mac.as_bytes()), SPEC_TIME), None);

		let no_mac = format!("pid=74877:time={SPEC_TIME}:argv=bnZpbQ==");
		assert_eq!(v.verify_at(no_mac.as_bytes(), seq_len(no_mac.as_bytes()), SPEC_TIME), None);

		let mac_first = format!("mac={}:pid=74877:time={SPEC_TIME}:argv=bnZpbQ==", "a".repeat(64));
		assert_eq!(v.verify_at(mac_first.as_bytes(), seq_len(mac_first.as_bytes()), SPEC_TIME), None);

		let stale = signed("pid=74877:time=1000000000:argv=bnZpbQ==");
		assert_eq!(v.verify_at(&stale, seq_len(&stale), SPEC_TIME), None);

		let no_time = signed("pid=74877:argv=bnZpbQ==");
		assert_eq!(v.verify_at(&no_time, seq_len(&no_time), SPEC_TIME), None);

		assert_eq!(v.verify_at(b"?", 10, SPEC_TIME), None);

		// Rejected (returns Reject with owner pid): relative argv[0], both argv &
		// clear, relative cwd, unsupported need.
		let rel_prog = signed(&format!("pid=74877:time={SPEC_TIME}:argv=Li9ydW4uc2g="));
		assert_eq!(
			v.verify_at(&rel_prog, seq_len(&rel_prog), SPEC_TIME),
			Some(Report::Reject { pid: Some(74877) })
		);

		let both = signed(&format!("pid=74877:time={SPEC_TIME}:argv=bnZpbQ==:clear=1"));
		assert_eq!(
			v.verify_at(&both, seq_len(&both), SPEC_TIME),
			Some(Report::Reject { pid: Some(74877) })
		);

		let rel_cwd = signed(&format!("pid=74877:time={SPEC_TIME}:argv=bnZpbQ==:cwd=cHJvamVjdA=="));
		assert_eq!(
			v.verify_at(&rel_cwd, seq_len(&rel_cwd), SPEC_TIME),
			Some(Report::Reject { pid: Some(74877) })
		);

		let need_later = signed(&format!("pid=74877:time={SPEC_TIME}:argv=bnZpbQ==:need=later"));
		assert_eq!(
			v.verify_at(&need_later, seq_len(&need_later), SPEC_TIME),
			Some(Report::Reject { pid: Some(74877) })
		);
	}

	#[test]
	fn time_window_and_per_pid_monotonicity() {
		let mut v = verifier();

		// Boundary: ±60s accepted, ±61s ignored.
		let too_old = signed(&format!("pid=10:time={}:argv=bnZpbQ==", SPEC_TIME - 61));
		assert_eq!(v.verify_at(&too_old, seq_len(&too_old), SPEC_TIME), None);

		let too_new = signed(&format!("pid=10:time={}:argv=bnZpbQ==", SPEC_TIME + 61));
		assert_eq!(v.verify_at(&too_new, seq_len(&too_new), SPEC_TIME), None);

		let edge_future = signed(&format!("pid=10:time={}:argv=bnZpbQ==", SPEC_TIME + 60));
		assert!(matches!(
			v.verify_at(&edge_future, seq_len(&edge_future), SPEC_TIME),
			Some(Report::Set { pid: 10, .. })
		));

		// Earlier timestamp for the same pid is ignored even inside the window.
		let earlier = signed(&format!("pid=10:time={}:argv=bnZpbQ==", SPEC_TIME + 59));
		assert_eq!(v.verify_at(&earlier, seq_len(&earlier), SPEC_TIME), None);

		// Same timestamp for the same pid is allowed.
		let equal = signed(&format!("pid=10:time={}:clear=1", SPEC_TIME + 60));
		assert_eq!(
			v.verify_at(&equal, seq_len(&equal), SPEC_TIME),
			Some(Report::Clear { pid: 10, time: SPEC_TIME + 60 })
		);

		// Different pid is unaffected.
		let other_pid = signed(&format!("pid=11:time={}:argv=bnZpbQ==", SPEC_TIME - 60));
		assert!(matches!(
			v.verify_at(&other_pid, seq_len(&other_pid), SPEC_TIME),
			Some(Report::Set { pid: 11, .. })
		));

		// A rejected report does NOT advance last_time for its pid.
		let bad_future = signed(&format!("pid=12:time={}:argv=Li9ydW4=", SPEC_TIME + 30));
		assert_eq!(
			v.verify_at(&bad_future, seq_len(&bad_future), SPEC_TIME),
			Some(Report::Reject { pid: Some(12) })
		);
		let good_earlier = signed(&format!("pid=12:time={SPEC_TIME}:argv=bnZpbQ=="));
		assert!(matches!(
			v.verify_at(&good_earlier, seq_len(&good_earlier), SPEC_TIME),
			Some(Report::Set { pid: 12, .. })
		));
	}

	#[test]
	fn strict_parsing_base64_padding_controls_and_limits() {
		let mut v = verifier();

		// Unpadded base64 and empty later args succeed.
		let unpadded = signed(&format!("pid=20:time={SPEC_TIME}:argv=bnZpbQ,,LVM"));
		assert_eq!(
			v.verify_at(&unpadded, seq_len(&unpadded), SPEC_TIME),
			Some(Report::Set {
				pid:  20,
				time: SPEC_TIME,
				argv: vec!["nvim".into(), String::new(), "-S".into()],
				cwd:  None,
			})
		);

		// Wrong padding amount (`bnZpbQ=` needs `==`) rejected.
		let bad_pad = signed(&format!("pid=20:time={SPEC_TIME}:argv=bnZpbQ="));
		assert_eq!(
			v.verify_at(&bad_pad, seq_len(&bad_pad), SPEC_TIME),
			Some(Report::Reject { pid: Some(20) })
		);

		// Empty argv[0] (`argv=` or `argv=,foo`) rejected.
		let empty_prog = signed(&format!("pid=20:time={SPEC_TIME}:argv="));
		assert_eq!(
			v.verify_at(&empty_prog, seq_len(&empty_prog), SPEC_TIME),
			Some(Report::Reject { pid: Some(20) })
		);

		// Bare name starting with `-` rejected.
		let dash_prog = signed(&format!("pid=20:time={SPEC_TIME}:argv={}", STANDARD.encode("-evil")));
		assert_eq!(
			v.verify_at(&dash_prog, seq_len(&dash_prog), SPEC_TIME),
			Some(Report::Reject { pid: Some(20) })
		);

		// Control characters (newline, C1 U+0085, DEL, NUL) rejected.
		for bad in ["a\nb", "a\x00b", "a\x7fb", "a\u{0085}b"] {
			let body =
				signed(&format!("pid=20:time={SPEC_TIME}:argv=bnZpbQ==,{}", STANDARD.encode(bad)));
			assert_eq!(
				v.verify_at(&body, seq_len(&body), SPEC_TIME),
				Some(Report::Reject { pid: Some(20) }),
				"should reject {bad:?}"
			);
		}

		// Unknown key is ignored without `need`, accepted when keys in `need` are
		// implemented.
		let ext = signed(&format!("pid=20:time={SPEC_TIME}:future=123:need=argv,cwd:argv=bnZpbQ=="));
		assert!(matches!(
			v.verify_at(&ext, seq_len(&ext), SPEC_TIME),
			Some(Report::Set { pid: 20, .. })
		));

		// Duplicate key rejected.
		let dup = signed(&format!("pid=20:time={SPEC_TIME}:argv=bnZpbQ==:argv=bnZpbQ=="));
		assert_eq!(
			v.verify_at(&dup, seq_len(&dup), SPEC_TIME),
			Some(Report::Reject { pid: Some(20) })
		);

		// Oversized sequence rejected (clearing owner) after MAC and time check.
		let ok = signed(&format!("pid=20:time={SPEC_TIME}:argv=bnZpbQ=="));
		assert_eq!(
			v.verify_at(&ok, MAX_SEQUENCE + 1, SPEC_TIME),
			Some(Report::Reject { pid: Some(20) })
		);

		// Uppercase hex in mac is ignored.
		let ok_str = String::from_utf8(ok).unwrap();
		let (head, mac) = ok_str.rsplit_once(":mac=").unwrap();
		let upper_mac = format!("{head}:mac={}", mac.to_uppercase());
		assert_eq!(v.verify_at(upper_mac.as_bytes(), seq_len(upper_mac.as_bytes()), SPEC_TIME), None);
	}

	#[test]
	fn format_report_round_trips_and_token_debug_is_redacted() {
		let tok = Token::generate().expect("generates token");
		assert!((22..=64).contains(&tok.as_str().len()));
		assert_eq!(format!("{tok:?}"), "Token(<redacted>)");

		let mut v = Verifier::default();
		v.set_token(tok.clone());
		let seq = format_report(
			4242,
			SPEC_TIME,
			Some(&["nvim", "", "$(reboot)", "a; b"]),
			Some("/tmp/work"),
			tok.as_str(),
		)
		.expect("formats");
		let body = &seq[b"\x1b]7577;".len()..seq.len() - b"\x1b\\".len()];
		assert_eq!(
			v.verify_at(body, seq.len(), SPEC_TIME),
			Some(Report::Set {
				pid:  4242,
				time: SPEC_TIME,
				argv: vec!["nvim".into(), String::new(), "$(reboot)".into(), "a; b".into()],
				cwd:  Some("/tmp/work".into()),
			})
		);
	}
}
