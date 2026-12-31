//! `tern report`: file feedback without opening or driving a window.

use std::{
	io::{self, Read},
	path::PathBuf,
	process::ExitCode,
};

use super::{Draft, Filed, Kind, Log, MAX_MESSAGE, TOKEN_WAIT};
use crate::{account, facts};

const USAGE: &str =
	"tern report issue|feature|performance [--message TEXT] [--screenshot PATH] [--no-log] [--json]";

struct Args {
	kind:       Kind,
	message:    String,
	screenshot: Option<PathBuf>,
	log:        bool,
	json:       bool,
}

/// Parses the shell's arguments, sends the report and prints its receipt id.
pub fn main() -> ExitCode {
	let args = std::env::args().skip(2);
	if matches!(std::env::args().nth(2).as_deref(), Some("-h" | "--help")) {
		stencil_trace::outln!(
			"{USAGE}\n\nRead standard input unless --message is given (up to 16 KiB).\nIncludes \
			 version, system details and Tern's recent log unless --no-log is given.\nPrints the \
			 report id, or a JSON object with --json."
		);
		return ExitCode::SUCCESS;
	}
	let args = match parse(args, io::stdin().lock()) {
		Ok(args) => args,
		Err(error) => {
			stencil_trace::errln!("{error}\nUsage: {USAGE}");
			return ExitCode::from(2);
		},
	};
	match send(args) {
		Ok(receipt) => {
			stencil_trace::outln!("{receipt}");
			ExitCode::SUCCESS
		},
		Err(error) => {
			stencil_trace::errln!("tern report: {error}");
			ExitCode::FAILURE
		},
	}
}

fn parse(mut args: impl Iterator<Item = String>, stdin: impl Read) -> Result<Args, String> {
	let kind = match args.next().as_deref() {
		Some("issue") => Kind::Issue,
		Some("feature") => Kind::Feature,
		Some("performance") => Kind::Performance,
		_ => return Err("Expected issue, feature or performance".into()),
	};
	let mut message = None;
	let mut screenshot = None;
	let mut log = true;
	let mut json = false;
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--message" if message.is_none() => message = Some(args.next().ok_or("Missing message")?),
			"--screenshot" if screenshot.is_none() => {
				screenshot = Some(PathBuf::from(args.next().ok_or("Missing screenshot path")?));
			},
			"--no-log" => log = false,
			"--json" => json = true,
			_ => return Err(format!("Unexpected argument: {arg}")),
		}
	}
	let message = match message {
		Some(text) => text,
		None => {
			let mut text = String::new();
			stdin
				.take(MAX_MESSAGE as u64 + 1)
				.read_to_string(&mut text)
				.map_err(|e| e.to_string())?;
			text
		},
	};
	if message.trim().is_empty() || message.len() > MAX_MESSAGE {
		return Err("Supply a nonempty message of at most 16 KiB".into());
	}
	Ok(Args { kind, message, screenshot, log, json })
}

fn send(args: Args) -> Result<String, String> {
	let screenshot = args
		.screenshot
		.as_deref()
		.map(super::load_image)
		.transpose()
		.map_err(|e| format!("Cannot load screenshot: {e}"))?;
	facts::gather();
	let draft = Draft {
		kind: args.kind,
		message: args.message,
		trace: None,
		screenshot,
		facts: Vec::new(),
		log: if args.log { Log::Disk } else { Log::None },
	};
	match super::file(draft, || {
		stencil_secrets::use_window_store();
		let worker = account::Worker::guest(stencil_secrets::secrets()).ok()?;
		worker.access().token(TOKEN_WAIT).ok()
	}) {
		Filed::Sent(_, Some(id)) if !id.is_empty() => Ok(if args.json {
			serde_json::json!({"id": id}).to_string()
		} else {
			id
		}),
		Filed::Sent(dir, _) => Err(format!("Sent without a receipt id: {}", dir.display())),
		Filed::Saved(dir) => Err(format!("Sending disabled; saved in {}", dir.display())),
		Filed::Later(dir, why) => {
			Err(format!("Queued for a later launch in {}: {why}", dir.display()))
		},
		Filed::Refused(dir, status) => {
			Err(format!("Refused (HTTP {status}); saved in {}", dir.display()))
		},
		Filed::Lost(why) => Err(why),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn report_accepts_stdin_or_an_explicit_message() {
		let args = parse(
			["feature", "--no-log", "--screenshot", "a b.png", "--json"]
				.into_iter()
				.map(String::from),
			&b"one\ntwo"[..],
		)
		.unwrap();
		assert_eq!(args.kind, Kind::Feature);
		assert_eq!(args.message, "one\ntwo");
		assert_eq!(args.screenshot, Some(PathBuf::from("a b.png")));
		assert!(!args.log && args.json);
		let args = parse(
			["performance", "--message", "slow"]
				.into_iter()
				.map(String::from),
			&b"ignored"[..],
		)
		.unwrap();
		assert_eq!(args.kind, Kind::Performance);
		assert_eq!(args.message, "slow");
		assert!(args.log);
	}

	#[test]
	fn report_rejects_bad_options_and_empty_or_overlong_input() {
		for input in [
			"wrong",
			"issue --message",
			"issue --screenshot",
			"issue --message a --message b",
			"issue --typo",
		] {
			assert!(parse(input.split_whitespace().map(String::from), &b"text"[..]).is_err());
		}
		for text in [" \n".to_owned(), "a".repeat(MAX_MESSAGE + 1)] {
			assert!(parse(["issue".to_owned()].into_iter(), text.as_bytes()).is_err());
		}
	}
}
