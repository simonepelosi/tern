//! `git tag`.

use gix::{bstr::ByteSlice as _, objs::Kind};

use super::{
	Die, OrDie as _, Res,
	args::{Arg, Args},
	commit, err, fatal,
	git::Git,
	out, quiet,
	refs::{self, Filter, short, valid},
};

/// `git tag`.
pub fn tag(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut delete, mut force, mut annotate, mut list) = (false, false, false, false);
	let mut message: Option<Vec<u8>> = None;
	let mut lines = None;
	let mut form = None;
	let mut filter = Filter::default();
	let mut names: Vec<&str> = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Short('d') | Arg::Long("delete") => delete = true,
			Arg::Short('l') | Arg::Long("list") => list = true,
			Arg::Short('f') | Arg::Long("force") => force = true,
			Arg::Short('a') | Arg::Long("annotate") => annotate = true,
			Arg::Short('m') | Arg::Long("message") => {
				let text = args.value()?;
				let message = message.get_or_insert_default();
				if !message.is_empty() {
					message.push(b'\n');
				}
				message.extend_from_slice(text.as_bytes());
				message.push(b'\n');
			},
			Arg::Short('F') | Arg::Long("file") => {
				let file = args.value()?;
				message = Some(if file == "-" {
					git.input.to_vec()
				} else {
					std::fs::read(git.path(file)).die()?
				});
			},
			Arg::Short('n') => {
				lines = Some(
					args
						.attached()
						.and_then(|n| n.parse().ok())
						.unwrap_or(1_usize),
				);
				list = true;
			},
			Arg::Short('s' | 'u') | Arg::Long("sign" | "local-user") => {
				return Err(commit::unsigned());
			},
			Arg::Long("format") => form = Some(args.value()?),
			Arg::Long("sort") => filter.sort.push(args.value()?),
			Arg::Long("no-column" | "column" | "no-sign") => {
				let _ = args.attached();
			},
			Arg::Long(name) => {
				if !filter.option(git, name, args)? {
					return Err(args.unknown());
				}
				list = true;
			},
			Arg::Dashes => {},
			Arg::Value(name) => names.push(name),
			Arg::Short(_) => return Err(args.unknown()),
		}
	}
	if delete {
		let mut failed = false;
		for name in names {
			let full = format!("refs/tags/{name}");
			let Some(id) = git.lookup(&full)? else {
				err!(git, "error: tag '{name}' not found.\n");
				failed = true;
				continue;
			};
			git.delete(&full)?;
			out!(git, "Deleted tag '{name}' (was {})\n", git.short(id));
		}
		return if failed { Err(quiet(1)) } else { Ok(()) };
	}
	if list || names.is_empty() {
		let mut found = git.refs("refs/tags/")?;
		found.retain(|r| {
			names.is_empty()
				|| names.iter().any(|pattern| {
					gix::glob::wildmatch(
						pattern.as_bytes().as_bstr(),
						short(&r.name).as_bytes().as_bstr(),
						gix::glob::wildmatch::Mode::empty(),
					)
				})
		});
		filter.apply(git, &mut found)?;
		for r in &found {
			if let Some(form) = form {
				git.put(&refs::expand(git, r, form, None)?);
			} else if let Some(count) = lines {
				let text = match git.header(r.id) {
					Some((Kind::Tag, _)) => git.tag(r.id)?.message,
					Some((Kind::Commit, _)) => git.commit(r.id)?.message.clone(),
					_ => Default::default(),
				};
				out!(git, "{:<15} ", short(&r.name));
				for (at, line) in text.lines().take(count).enumerate() {
					if at > 0 {
						git.put(b"\n    ");
					}
					git.put(line);
				}
			} else {
				git.put(short(&r.name).as_bytes());
			}
			git.put(b"\n");
		}
		return Ok(());
	}
	let (name, spec) = match names.as_slice() {
		[name] => (*name, "HEAD"),
		[name, spec] => (*name, *spec),
		_ => return Err(fatal("too many arguments")),
	};
	let full = format!("refs/tags/{name}");
	if !valid(&full) || name.starts_with('-') || name == "HEAD" {
		return Err(fatal(format_args!("'{name}' is not a valid tag name.")));
	}
	let id = match git.rev(spec) {
		Some(id) if git.has(id) => id,
		_ => return Err(fatal(format_args!("Failed to resolve '{spec}' as a valid ref."))),
	};
	let old = git.lookup(&full)?;
	if old.is_some() && !force {
		return Err(fatal(format_args!("tag '{name}' already exists")));
	}
	let new = match message {
		None if annotate => {
			return Err(Die {
				code: 128,
				text: String::from("fatal: this git starts no editor; use -m <message>\n"),
			});
		},
		None => id,
		Some(message) => {
			let message = commit::cleaned(&message, false);
			if message.is_empty() {
				return Err(fatal("no tag message?"));
			}
			let (kind, _) = git
				.header(id)
				.ok_or_else(|| fatal(format_args!("bad object {id}")))?;
			let mut data =
				format!("object {id}\ntype {kind}\ntag {name}\ntagger {}\n\n", git.committer()?)
					.into_bytes();
			data.extend_from_slice(&message);
			git.write(Kind::Tag, &data)?
		},
	};
	git.update(&full, new, Some(old), "")?;
	if let Some(old) = old.filter(|old| *old != new) {
		out!(git, "Updated tag '{name}' (was {})\n", git.short(old));
	}
	Ok(())
}
