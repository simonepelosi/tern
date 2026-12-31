//! Track unsupported scopes, not their truth values. A missing or mismatched
//! terminator leaves the scope closed to imports for the rest of the file.

#[derive(Default)]
pub(super) struct Blocks<'a> {
	ends: Vec<&'static str>,
	// Heredoc and text-command bodies are opaque, even to block matching.
	text: Option<(&'a str, &'a str)>,
}

impl<'a> Blocks<'a> {
	pub(super) fn skip(&mut self, raw: &'a str, line: &'a str) -> bool {
		if let Some((end, indent)) = self.text {
			if raw == end || raw.strip_prefix(indent) == Some(end) {
				self.text = None;
			}
			return true;
		}
		if line.is_empty() || line.starts_with('"') {
			return false;
		}

		// Track every command in a chain, but never import a fragment of it.
		let mut skip = !self.ends.is_empty();
		let mut rest = Some(line);
		while let Some(part) = rest {
			let continued = part.starts_with('\\');
			let (cmd, args) = command(part.trim_start_matches('\\'));
			if cmd.is_empty() && args.starts_with('"') {
				break;
			}
			let (args, next) = arguments(cmd, args);
			rest = next;
			skip |= next.is_some();
			if let Some((end, trim)) = heredoc(cmd, args) {
				let indent = if trim {
					&raw[..raw.len() - raw.trim_start().len()]
				} else {
					""
				};
				self.text = Some((end, indent));
				return true;
			}
			let end = match cmd {
				"if" => "endif",
				"else" | "elseif" | "el" | "elsei" if self.ends.last() != Some(&"endif") => "endif",
				"for" => "endfor",
				"wh" | "whi" | "whil" | "while" => "endwhile",
				"try" => "endtry",
				"catch" | "finally" if self.ends.last() != Some(&"endtry") => "endtry",
				"fu" | "fun" | "func" | "funct" | "functi" | "functio" | "function" => "endfunction",
				"def" => "enddef",
				"class" => "endclass",
				"interface" => "endinterface",
				"enum" => "endenum",
				"aug" | "augr" | "augro" | "augrou" | "augroup" => {
					if args
						.split_ascii_whitespace()
						.next()
						.is_some_and(|s| s.eq_ignore_ascii_case("END"))
					{
						if !continued && self.ends.last() == Some(&"augroup") {
							self.ends.pop();
						}
						continue;
					}
					"augroup"
				},
				"vim9script" | "finish" | "loadkeymap" if self.ends.is_empty() => "EOF",
				"" | "au" | "autocmd" | "command" | "let" | "var" | "const" | "final"
					if args.ends_with('{') =>
				{
					"}"
				},
				_ => {
					if (!continued || cmd == "}")
						&& (args.is_empty() || args.starts_with('"'))
						&& let Some(end) = self.ends.last()
						&& closes(cmd, end)
					{
						self.ends.pop();
					}
					continue;
				},
			};
			self.ends.push(end);
		}
		skip || !self.ends.is_empty()
	}
}

fn closes(cmd: &str, end: &str) -> bool {
	let min = match end {
		"endif" => 2,
		"endfunction" | "endwhile" | "endtry" => 4,
		"endfor" => 5,
		"EOF" => return false,
		_ => end.len(),
	};
	cmd.len() >= min && end.starts_with(cmd)
}

// Only for recognizing boundaries. Importing still requires the exact,
// unmodified directive. `if(...)` and `function!` need no separating space.
fn command(mut line: &str) -> (&str, &str) {
	loop {
		line = line.trim_start_matches([' ', '\t', ':']);
		let suffix = line.strip_prefix("vim9").unwrap_or(line);
		let rest = suffix.trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == '}');
		let cmd = &line[..line.len() - rest.len()];
		let args = rest.trim_start_matches('!').trim_start();
		match cmd {
			"sil" | "sile" | "silen" | "silent" | "unsilent" | "noautocmd" | "noswapfile"
			| "keepa" | "keepal" | "keepalt" | "keepjumps" | "keepmarks" | "keeppatterns"
			| "lockmarks" | "sandbox" | "verbose" | "debug" | "legacy" | "vim9cmd" | "export"
			| "abstract" | "static" | "aboveleft" | "belowright" | "botright" | "browse"
			| "confirm" | "hide" | "horizontal" | "leftabove" | "rightbelow" | "tab" | "topleft"
			| "vertical" => line = args,
			_ => return (cmd, args),
		}
	}
}

// Find the next Ex separator without interpreting an expression. Quotes in
// mappings are literal keys (e.g. `"_d`), not string delimiters.
fn arguments<'a>(cmd: &str, args: &'a str) -> (&'a str, Option<&'a str>) {
	if !args.contains('|') || matches!(cmd, "normal" | "norm" | "au" | "autocmd" | "command") {
		return (args, None);
	}
	let mapping = cmd.ends_with("map") || cmd.ends_with("abbrev");
	let mut chars = args.char_indices().peekable();
	while let Some((i, c)) = chars.next() {
		match c {
			'\\' | '\x16' => {
				chars.next();
			},
			'"' if cmd == "set" || (i == 0 && cmd.starts_with("en")) => break,
			'"' | '\'' if !mapping => {
				while let Some((_, ch)) = chars.next() {
					if c == '"' && ch == '\\' {
						chars.next();
					} else if ch == c && (c != '\'' || chars.next_if(|&(_, ch)| ch == '\'').is_none()) {
						break;
					}
				}
			},
			'|' if !mapping && chars.next_if(|&(_, ch)| ch == '|').is_some() => {},
			'|' => return (args[..i].trim_end(), Some(&args[i + 1..])),
			_ => {},
		}
	}
	(args, None)
}

fn heredoc<'a>(cmd: &str, args: &'a str) -> Option<(&'a str, bool)> {
	if args.is_empty() && matches!(cmd, "a" | "append" | "i" | "insert" | "c" | "change") {
		return Some((".", false));
	}
	let markers = match cmd {
		"let" | "var" | "const" | "final" => args.split_once("=<<")?.1,
		"py" | "python" => args
			.strip_prefix('3')
			.unwrap_or(args)
			.trim_start()
			.strip_prefix("<<")?,
		"lua" | "pyx" | "pythonx" | "perl" | "ruby" | "tcl" | "mzscheme" => {
			args.strip_prefix("<<")?
		},
		_ => return None,
	};
	let mut trim = false;
	for word in markers.split_ascii_whitespace() {
		match word {
			"trim" => trim = true,
			"eval" => {},
			end => return Some((end, trim)),
		}
	}
	Some((".", trim))
}
