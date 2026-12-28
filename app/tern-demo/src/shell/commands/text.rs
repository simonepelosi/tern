//! Commands on text: `wc`, `sort`, `uniq`, `cut`, `tr`, `echo`, `printf` and
//! the like, and the table's rows of `sed` and `diff`.

use std::{cmp::Ordering, fs, io::Write};

use super::{Command, Cx, Feed, USAGE, diff, sed};
use crate::shell::{io::Done, parse::unescape};

/// The commands.
pub(super) const COMMANDS: &[Command] = &[
	Command {
		name:    "echo",
		about:   "print its arguments",
		usage:   "[-neE] [text ...]",
		options: &[("-n", "Do not end the line."), ("-E", "Print backslashes as they are.")],
		run:     echo,
	},
	Command {
		name:    "printf",
		about:   "print arguments as a format says",
		usage:   "format [argument ...]",
		options: &[("%s %d %x %o %c %f %b %%", "Text, numbers, a character, text with escapes.")],
		run:     printf,
	},
	Command {
		name:    "wc",
		about:   "count lines, words and bytes",
		usage:   "[-lwcm] [file ...]",
		options: &[("-l, -w, -c, -m", "Only lines, words, bytes or characters.")],
		run:     wc,
	},
	Command {
		name:    "sort",
		about:   "sort lines",
		usage:   "[-bfhnru] [-k field] [-t separator] [-o file] [file ...]",
		options: &[
			("-n, -h", "By number; by size as 1.2K."),
			("-r", "The other way around."),
			("-u", "Each line once."),
			("-f", "Any case."),
			("-k field", "By a field, as 2 or 2,3."),
			("-t separator", "What stands between fields; blanks without it."),
		],
		run:     sort,
	},
	Command {
		name:    "uniq",
		about:   "leave out lines that repeat the one before",
		usage:   "[-cdiu] [file]",
		options: &[
			("-c", "Say how often each came."),
			("-d, -u", "Only lines that repeat; only those that do not."),
			("-i", "Any case."),
		],
		run:     uniq,
	},
	Command {
		name:    "cut",
		about:   "print parts of lines",
		usage:   "-f list [-d separator] [-s] | -c list [file ...]",
		options: &[
			("-f list", "Fields, as 1,3 or 2-4 or 2-."),
			("-c list, -b list", "Characters or bytes."),
			("-d separator", "What stands between fields; a tab without it."),
			("-s", "Leave out lines without the separator."),
		],
		run:     cut,
	},
	Command {
		name:    "tr",
		about:   "replace or remove characters",
		usage:   "[-cds] set [set]",
		options: &[
			("-d", "Remove the characters."),
			("-s", "Repeated ones only once."),
			("-c", "All characters but these."),
			("set", "Characters, as a-z, [:upper:] or \\n."),
		],
		run:     tr,
	},
	Command {
		name:    "sed",
		about:   "change lines as they pass",
		usage:   "[-Eni] [-e script] [script] [file ...]",
		options: &[
			("s/pattern/text/[gipN]", "Replace what matches; & and \\1 stand for what did."),
			("p, d, q, =", "Print, remove, stop, print the number."),
			("5, $, 2,4, /pattern/", "Before a command: only for these lines."),
			("-n", "Print only what p prints."),
			("-E", "Extended patterns."),
			("-i", "Change the files themselves; -i.bak keeps the old ones."),
		],
		run:     sed::sed,
	},
	Command {
		name:    "tee",
		about:   "write input to files and pass it on",
		usage:   "[-a] [file ...]",
		options: &[("-a", "Add to the files.")],
		run:     tee,
	},
	Command {
		name:    "diff",
		about:   "show how two files differ",
		usage:   "[-qru] [-U lines] old new",
		options: &[
			("-u", "With lines around each change, as Git shows it."),
			("-U lines", "So many lines around."),
			("-r", "Directories with all in them."),
			("-q", "Only say that they differ."),
		],
		run:     diff::diff,
	},
	Command {
		name:    "seq",
		about:   "print numbers",
		usage:   "[-w] [-s separator] [first [step]] last",
		options: &[
			("-w", "All as wide as the widest."),
			("-s separator", "What stands between them."),
		],
		run:     seq,
	},
];

fn echo(cx: &mut Cx<'_>) -> Done {
	let (mut end, mut escapes) = (true, true);
	let mut args = cx.args;
	while let [flag, rest @ ..] = args {
		let letters = flag.strip_prefix('-').unwrap_or_default();
		if letters.is_empty() || !letters.chars().all(|c| matches!(c, 'n' | 'e' | 'E')) {
			break;
		}
		for letter in letters.chars() {
			match letter {
				'n' => end = false,
				'e' => escapes = true,
				_ => escapes = false,
			}
		}
		args = rest;
	}
	let text = args.join(" ");
	if escapes && text.contains('\\') {
		let (text, cut) = unescape(&text);
		cx.io.write(text.as_bytes())?;
		end &= !cut;
	} else {
		cx.io.write(text.as_bytes())?;
	}
	if end {
		cx.io.write(b"\n")?;
	}
	Ok(0)
}

fn printf(cx: &mut Cx<'_>) -> Done {
	let args = cx.args;
	let [format, args @ ..] = args else {
		return cx.misused("not enough arguments");
	};
	let mut left = args.iter();
	let mut code = 0;
	loop {
		let before = left.len();
		let mut chars = format.chars().peekable();
		let mut plain = String::new();
		while let Some(c) = chars.next() {
			if c != '%' {
				plain.push(c);
				// An escape stays whole for `unescape`.
				if c == '\\' {
					plain.extend(chars.next());
				}
				continue;
			}
			if chars.next_if_eq(&'%').is_some() {
				plain.push('%');
				continue;
			}
			let (text, cut) = unescape(&std::mem::take(&mut plain));
			cx.io.write(text.as_bytes())?;
			if cut {
				return Ok(code);
			}
			let mut flags = String::new();
			while let Some(flag) = chars.next_if(|c| "-+ 0#".contains(*c)) {
				flags.push(flag);
			}
			let mut number = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
				if chars.next_if_eq(&'*').is_some() {
					return left.next().and_then(|n| n.parse::<usize>().ok());
				}
				let mut digits = String::new();
				while let Some(digit) = chars.next_if(char::is_ascii_digit) {
					digits.push(digit);
				}
				digits.parse().ok()
			};
			let width = number(&mut chars).unwrap_or(0).min(MOST_WIDE);
			let precise = chars
				.next_if_eq(&'.')
				.map(|_| number(&mut chars).unwrap_or(0).min(MOST_WIDE));
			let kind = chars.next().unwrap_or('%');
			let arg = left.next();
			let text = arg.map_or("", String::as_str);
			let mut integer = || {
				let value = whole(text);
				if value.is_none() && !text.is_empty() {
					code = 1;
				}
				value.unwrap_or(0)
			};
			let shown = match kind {
				's' => text.chars().take(precise.unwrap_or(usize::MAX)).collect(),
				'b' => unescape(text).0,
				'c' => text.chars().take(1).collect(),
				'd' | 'i' => signed(&integer().to_string(), &flags),
				'u' => (integer() as u64).to_string(),
				'x' => format!("{:x}", integer()),
				'X' => format!("{:X}", integer()),
				'o' => format!("{:o}", integer()),
				'f' | 'F' | 'e' | 'g' => {
					let value: f64 = text.parse().unwrap_or(0.0);
					let precise = precise.unwrap_or(6);
					signed(
						&if kind == 'e' {
							format!("{value:.precise$e}")
						} else {
							format!("{value:.precise$}")
						},
						&flags,
					)
				},
				other => return cx.fail(&format!("%{other}: invalid directive")),
			};
			let gap = width.saturating_sub(shown.chars().count());
			if flags.contains('-') {
				write!(cx.io, "{shown}{:gap$}", "")?;
			} else if flags.contains('0') && kind != 's' {
				let digits = shown.trim_start_matches(['-', '+']);
				let sign = &shown[..shown.len() - digits.len()];
				write!(cx.io, "{sign}{}{digits}", "0".repeat(gap))?;
			} else {
				write!(cx.io, "{:gap$}{shown}", "")?;
			}
		}
		let (text, cut) = unescape(&plain);
		cx.io.write(text.as_bytes())?;
		// The format serves until the arguments are used up.
		if cut || left.len() == 0 || left.len() == before {
			break;
		}
	}
	if code != 0 {
		cx.say("bad number")?;
	}
	Ok(code)
}

/// The widest field `printf` fills up.
const MOST_WIDE: usize = 4096;

/// `number` with the sign `flags` ask for.
fn signed(number: &str, flags: &str) -> String {
	match flags {
		_ if number.starts_with('-') => number.to_owned(),
		_ if flags.contains('+') => format!("+{number}"),
		_ if flags.contains(' ') => format!(" {number}"),
		_ => number.to_owned(),
	}
}

/// A whole number as C writes them: `42`, `0x2a`, `052`, or `'c` for a
/// character's.
fn whole(text: &str) -> Option<i64> {
	if let Some(c) = text
		.strip_prefix(['\'', '"'])
		.and_then(|rest| rest.chars().next())
	{
		return Some(i64::from(u32::from(c)));
	}
	let (sign, digits) = text
		.strip_prefix('-')
		.map_or((1, text), |digits| (-1, digits));
	let value = if let Some(hex) = digits.strip_prefix("0x") {
		i64::from_str_radix(hex, 16)
	} else if digits.len() > 1 && digits.starts_with('0') {
		i64::from_str_radix(digits, 8)
	} else {
		digits.parse()
	};
	Some(value.ok()? * sign)
}

fn wc(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("lwcm", "", &[("lines", 'l'), ("words", 'w'), ("bytes", 'c')])?
	else {
		return Ok(USAGE);
	};
	let all = !"lwcm".chars().any(|flag| options.has(flag));
	let named = !options.rest.is_empty();
	let many = options.rest.len() > 1;
	let mut feed = Feed::new(options.rest.clone());
	let mut total = [0usize; 4];
	let row = |cx: &mut Cx<'_>, counts: [usize; 4], name: &str| {
		for (count, flag) in counts.into_iter().zip(['l', 'w', 'c', 'm']) {
			if options.has(flag) || all && flag != 'm' {
				write!(cx.io, "{count:>8}")?;
			}
		}
		write!(cx.io, "{}{name}\n", if name.is_empty() { "" } else { " " })
	};
	while feed.next_file(cx)? {
		let mut counts = [0usize; 4];
		while let Some(line) = feed.line(cx)? {
			counts[0] += usize::from(line.last() == Some(&b'\n'));
			counts[2] += line.len();
			let text = String::from_utf8_lossy(&line);
			counts[1] += text.split_whitespace().count();
			counts[3] += text.chars().count();
		}
		for (sum, count) in total.iter_mut().zip(counts) {
			*sum += count;
		}
		row(cx, counts, if named { &feed.name } else { "" })?;
	}
	if many {
		row(cx, total, "total")?;
	}
	Ok(feed.code())
}

/// The number `text` starts with, 0 without one; with `sizes`, `K`, `M` and
/// `G` after it count.
fn leading(text: &str, sizes: bool) -> f64 {
	let text = text.trim_start();
	let end = text
		.char_indices()
		.find(|&(at, c)| !(c.is_ascii_digit() || c == '.' || at == 0 && matches!(c, '-' | '+')))
		.map_or(text.len(), |(at, _)| at);
	let value = text[..end].parse().unwrap_or(0.0);
	let unit = match text[end..].chars().next() {
		Some('K' | 'k') if sizes => 1024.0,
		Some('M') if sizes => 1024.0 * 1024.0,
		Some('G') if sizes => 1024.0 * 1024.0 * 1024.0,
		_ => 1.0,
	};
	value * unit
}

/// The part of `line` from field `first` to field `last`, both from 1, `last`
/// 0 for the rest.
fn key<'a>(line: &'a str, separator: Option<char>, first: usize, last: usize) -> &'a str {
	let mut starts = vec![0];
	if let Some(separator) = separator {
		starts.extend(
			line
				.match_indices(separator)
				.map(|(at, _)| at + separator.len_utf8()),
		);
	} else {
		let mut blank = true;
		for (at, c) in line.char_indices() {
			if c.is_whitespace() && !blank {
				starts.push(at);
			}
			blank = c.is_whitespace();
		}
	}
	let start = starts.get(first.max(1) - 1).copied().unwrap_or(line.len());
	let gap = separator.map_or(0, char::len_utf8);
	let end = if last == 0 {
		line.len()
	} else {
		starts.get(last).map_or(line.len(), |at| at - gap)
	};
	line.get(start..end.max(start)).unwrap_or_default()
}

fn sort(cx: &mut Cx<'_>) -> Done {
	let long = [("numeric-sort", 'n'), ("reverse", 'r'), ("unique", 'u'), ("key", 'k')];
	let Some(options) = cx.options("bfghnrusV", "kto", &long)? else {
		return Ok(USAGE);
	};
	let separator = options
		.value('t')
		.and_then(|text| unescape(text).0.chars().next());
	let mut keys = Vec::new();
	for text in options.values('k') {
		let (first, last) = text.split_once(',').unwrap_or((text, "0"));
		// `2n`, `1.3`: the field; letters count for this key.
		let field = |text: &str| {
			let end = text
				.find(|c: char| !c.is_ascii_digit())
				.unwrap_or(text.len());
			text[..end].parse::<usize>().ok()
		};
		let (Some(first), Some(last)) = (field(first), field(last)) else {
			return cx.fail(&format!("invalid field: {text}"));
		};
		keys.push((first, last, text.contains('n'), text.contains('r')));
	}
	let mut feed = Feed::new(options.rest.clone());
	let mut lines = Vec::new();
	while let Some(line) = feed.text(cx)? {
		lines.push(line);
	}
	let by = |a: &str, b: &str, numbers: bool| {
		if numbers || options.has('n') || options.has('g') {
			leading(a, false).total_cmp(&leading(b, false))
		} else if options.has('h') {
			leading(a, true).total_cmp(&leading(b, true))
		} else if options.has('f') {
			a.to_lowercase().cmp(&b.to_lowercase())
		} else if options.has('b') {
			a.trim_start().cmp(b.trim_start())
		} else {
			a.cmp(b)
		}
	};
	let compare = |a: &String, b: &String| {
		if keys.is_empty() {
			let order = by(a, b, false);
			return if options.has('r') {
				order.reverse()
			} else {
				order
			};
		}
		keys
			.iter()
			.map(|&(first, last, numbers, back)| {
				let order = by(key(a, separator, first, last), key(b, separator, first, last), numbers);
				if back || options.has('r') {
					order.reverse()
				} else {
					order
				}
			})
			.find(|order| order.is_ne())
			.unwrap_or(Ordering::Equal)
	};
	lines.sort_by(|a, b| {
		let order = compare(a, b);
		// Lines that compare the same go by all of their text.
		if options.has('u') || options.has('s') {
			order
		} else if options.has('r') {
			order.then_with(|| b.cmp(a))
		} else {
			order.then_with(|| a.cmp(b))
		}
	});
	if options.has('u') {
		lines.dedup_by(|a, b| compare(a, b).is_eq());
	}
	if let Some(name) = options.value('o') {
		let text: String = lines
			.iter()
			.flat_map(|line| [line.as_str(), "\n"])
			.collect();
		if let Err(error) = cx.path(name).and_then(|path| fs::write(path, text)) {
			return cx.trouble(name, &error);
		}
		return Ok(feed.code());
	}
	for line in &lines {
		write!(cx.io, "{line}\n")?;
	}
	Ok(feed.code())
}

fn uniq(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("cdiu", "", &[("count", 'c')])? else {
		return Ok(USAGE);
	};
	let mut feed = Feed::new(options.rest.clone());
	let show = |cx: &mut Cx<'_>, line: &str, count: usize| {
		if options.has('d') && count < 2 || options.has('u') && count > 1 {
			return Ok(());
		}
		if options.has('c') {
			write!(cx.io, "{count:>4} ")?;
		}
		write!(cx.io, "{line}\n")
	};
	let mut before: Option<(String, usize)> = None;
	while let Some(line) = feed.text(cx)? {
		let same = before.as_ref().is_some_and(|(before, _)| {
			*before == line || options.has('i') && before.to_lowercase() == line.to_lowercase()
		});
		if same {
			if let Some((_, count)) = &mut before {
				*count += 1;
			}
		} else if let Some((line, count)) = before.replace((line, 1)) {
			show(cx, &line, count)?;
		}
	}
	if let Some((line, count)) = before {
		show(cx, &line, count)?;
	}
	Ok(feed.code())
}

/// The ranges `text` lists, from 1: `1,3-5,7-`; `None` when it is no list.
fn ranges(text: &str) -> Option<Vec<(usize, usize)>> {
	text
		.split(',')
		.map(|part| {
			let (first, last) = part.split_once('-').unwrap_or((part, part));
			let first = if first.is_empty() {
				1
			} else {
				first.parse().ok()?
			};
			let last = if last.is_empty() {
				usize::MAX
			} else {
				last.parse().ok()?
			};
			(first > 0 && first <= last).then_some((first, last))
		})
		.collect()
}

fn cut(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("sn", "fcbd", &[("fields", 'f'), ("delimiter", 'd')])? else {
		return Ok(USAGE);
	};
	let list = ['f', 'c', 'b']
		.into_iter()
		.find_map(|flag| Some((flag, options.value(flag)?)));
	let Some((kind, list)) = list else {
		return cx.misused("say which fields or characters");
	};
	let Some(ranges) = ranges(list) else {
		return cx.fail(&format!("[-{kind}] list: illegal list value"));
	};
	let wanted = |i: usize| {
		ranges
			.iter()
			.any(|(first, last)| (*first..=*last).contains(&(i + 1)))
	};
	let separator = options.value('d').unwrap_or("\t").to_owned();
	if separator.chars().count() != 1 {
		return cx.fail("bad delimiter");
	}
	let mut feed = Feed::new(options.rest.clone());
	while let Some(line) = feed.text(cx)? {
		match kind {
			'f' if !line.contains(&separator) => {
				if options.has('s') {
					continue;
				}
				cx.io.write(line.as_bytes())?;
			},
			'f' => {
				let fields: Vec<&str> = line
					.split(&separator)
					.enumerate()
					.filter(|(i, _)| wanted(*i))
					.map(|(_, f)| f)
					.collect();
				cx.io.write(fields.join(&separator).as_bytes())?;
			},
			'b' => {
				let bytes: Vec<u8> = line
					.bytes()
					.enumerate()
					.filter(|(i, _)| wanted(*i))
					.map(|(_, b)| b)
					.collect();
				cx.io.write(&bytes)?;
			},
			_ => {
				let text: String = line
					.chars()
					.enumerate()
					.filter(|(i, _)| wanted(*i))
					.map(|(_, c)| c)
					.collect();
				cx.io.write(text.as_bytes())?;
			},
		}
		cx.io.write(b"\n")?;
	}
	Ok(feed.code())
}

/// The characters a set of `tr` names, in order.
fn set(text: &str) -> Vec<char> {
	let mut out = Vec::new();
	let mut rest: Vec<char> = Vec::new();
	let mut text = text;
	// Classes first: what is left holds only characters and ranges.
	while let Some((before, after)) = text.split_once("[:") {
		let Some((class, after)) = after.split_once(":]") else {
			break;
		};
		let is_in: fn(&char) -> bool = match class {
			"upper" => char::is_ascii_uppercase,
			"lower" => char::is_ascii_lowercase,
			"alpha" => char::is_ascii_alphabetic,
			"digit" => char::is_ascii_digit,
			"alnum" => char::is_ascii_alphanumeric,
			"punct" => char::is_ascii_punctuation,
			"space" => char::is_ascii_whitespace,
			"blank" => |c| matches!(c, ' ' | '\t'),
			_ => |_| false,
		};
		rest.extend(unescape(before).0.chars());
		spread(&std::mem::take(&mut rest), &mut out);
		out.extend((0..=127u8).map(char::from).filter(is_in));
		text = after;
	}
	rest.extend(unescape(text).0.chars());
	spread(&rest, &mut out);
	out
}

/// Adds `chars` to `out` with ranges as `a-z` written out.
fn spread(chars: &[char], out: &mut Vec<char>) {
	let mut i = 0;
	while i < chars.len() {
		if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i] <= chars[i + 2] {
			out.extend(chars[i]..=chars[i + 2]);
			i += 3;
		} else {
			out.push(chars[i]);
			i += 1;
		}
	}
}

fn tr(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("Ccds", "", &[])? else {
		return Ok(USAGE);
	};
	let remove = options.has('d');
	let (from, to) = match options.rest.as_slice() {
		[from] if remove || options.has('s') => (set(from), Vec::new()),
		[from, to] => (set(from), set(to)),
		_ => return cx.misused("name what to replace and with what"),
	};
	let but = options.has('c') || options.has('C');
	let squeezed = if to.is_empty() || remove { &from } else { &to };
	let mut last = None;
	while let Some(line) = cx.io.read_line()? {
		let mut out = String::with_capacity(line.len());
		for c in String::from_utf8_lossy(&line).chars() {
			let place = from.iter().rposition(|f| *f == c);
			let hit = place.is_some() != but;
			if remove && hit {
				continue;
			}
			let c = match to.last() {
				Some(&end) if hit && !remove => place
					.and_then(|place| to.get(place))
					.copied()
					.unwrap_or(end),
				_ => c,
			};
			let squeezes = squeezed.contains(&c) != (but && to.is_empty());
			if options.has('s') && last == Some(c) && squeezes {
				continue;
			}
			last = Some(c);
			out.push(c);
		}
		cx.io.write(out.as_bytes())?;
	}
	Ok(0)
}

fn tee(cx: &mut Cx<'_>) -> Done {
	let Some(options) = cx.options("ai", "", &[("append", 'a')])? else {
		return Ok(USAGE);
	};
	let mut files = Vec::new();
	let mut code = 0;
	for name in options.rest.iter().filter(|name| *name != "/dev/null") {
		let file = cx.path(name).and_then(|path| {
			fs::OpenOptions::new()
				.write(true)
				.create(true)
				.append(options.has('a'))
				.truncate(!options.has('a'))
				.open(path)
		});
		match file {
			Ok(file) => files.push((name.clone(), file)),
			Err(error) => code = cx.trouble(name, &error)?,
		}
	}
	while let Some(bytes) = cx.io.read()? {
		cx.io.write(&bytes)?;
		for (name, file) in &mut files {
			if let Err(error) = file.write_all(&bytes) {
				code = cx.trouble(name, &error)?;
			}
		}
	}
	Ok(code)
}

fn seq(cx: &mut Cx<'_>) -> Done {
	// `-1` is a number here, not an option.
	let mut separator = "\n".to_owned();
	let mut wide = false;
	let mut numbers = Vec::new();
	let mut args = cx.args.iter();
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"-w" => wide = true,
			"-s" => separator = args.next().map(|text| unescape(text).0).unwrap_or_default(),
			_ if arg.parse::<f64>().is_ok_and(f64::is_finite) => numbers.push(arg.as_str()),
			_ => return cx.misused(&format!("invalid number: {arg}")),
		}
	}
	let (first, step, last) = match numbers.as_slice() {
		[last] => ("1", None, *last),
		[first, last] => (*first, None, *last),
		[first, step, last] => (*first, Some(*step), *last),
		_ => return cx.misused("name the last number"),
	};
	let digits = |text: &str| text.split_once('.').map_or(0, |(_, after)| after.len());
	let precise = digits(first).max(step.map_or(0, digits));
	let value = |text: &str| text.parse::<f64>().unwrap_or(0.0);
	let (from, to) = (value(first), value(last));
	let step = step.map_or(if from <= to { 1.0 } else { -1.0 }, value);
	if step == 0.0 {
		return cx.fail("zero increment");
	}
	let count = ((to - from) / step + 1e-9).floor();
	let width = if wide {
		let len = |value: f64| format!("{value:.precise$}").len();
		len(from).max(len(to))
	} else {
		0
	};
	let mut i = 0.0;
	while i <= count {
		if i > 0.0 {
			cx.io.write(separator.as_bytes())?;
		}
		write!(cx.io, "{:0width$.precise$}", step.mul_add(i, from))?;
		i += 1.0;
	}
	if i > 0.0 {
		cx.io.write(b"\n")?;
	}
	Ok(0)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_sort_key_is_a_field() {
		assert_eq!(key("a,b,c", Some(','), 2, 2), "b");
		assert_eq!(key("a,b,c", Some(','), 2, 0), "b,c");
		assert_eq!(key("one  two three", None, 2, 2), "  two");
		assert_eq!(key("one", None, 4, 4), "");
	}

	#[test]
	fn sets_and_lists_read_ranges_and_classes() {
		assert_eq!(set("a-c[:digit:]x").iter().collect::<String>(), "abc0123456789x");
		assert_eq!(set("\\n-"), ['\n', '-']);
		assert_eq!(ranges("1,3-4,6-"), Some(vec![(1, 1), (3, 4), (6, usize::MAX)]));
		assert_eq!(ranges("0"), None);
	}
}
