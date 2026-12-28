//! `git apply`.

use super::{
	Die, OrDie as _, Res,
	args::{Arg, Args},
	fatal,
	git::Git,
};

/// `git apply`.
pub fn apply(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = stencil_vcs::ApplyOptions {
		cached:     false,
		index_path: None,
		reverse:    false,
		three_way:  false,
	};
	let mut files = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Long("cached") => options.cached = true,
			Arg::Short('R') | Arg::Long("reverse") => options.reverse = true,
			Arg::Long("whitespace") => drop(args.value()?),
			Arg::Dashes => {},
			Arg::Value(file) => files.push(file),
			_ => return Err(args.unknown()),
		}
	}
	let root = git.root()?;
	let mut patch = Vec::new();
	if files.is_empty() {
		files.push("-");
	}
	for file in files {
		if file == "-" {
			patch.extend_from_slice(git.input);
		} else {
			patch.extend(std::fs::read(git.path(file)).map_err(|_| {
				fatal(format_args!("can't open patch '{file}': No such file or directory"))
			})?);
		}
	}
	let patch =
		String::from_utf8(patch).map_err(|_| fatal("this git applies UTF-8 patches only"))?;
	if patch.trim().is_empty() {
		return Err(Die {
			code: 128,
			text: String::from("error: No valid patches in input (allow with \"--allow-empty\")\n"),
		});
	}
	stencil_vcs::git::GitRepo::require(root)
		.die()?
		.apply_patch(&patch, &options)
		.map_err(super::error)
}
