//! Showing history: `log`, `show`, `rev-list`, `reflog`, `shortlog` and
//! `format-patch`.

use std::collections::BTreeMap;

use gix::{
	bstr::{BStr, BString, ByteSlice as _},
	objs::Kind,
};

use super::{
	Die, Res,
	args::{Arg, Args},
	diff::{self, Merges, Options, Sides},
	fatal,
	format::{self, DateMode, Decorations, Pretty, ReflogName, Style},
	git::{Git, Id},
	graph::Graph,
	out,
	refs::{self, Head},
	rev::{Order, Range, Shown, Walk},
	worktree::Paths,
};

/// The revision options of `log` and `rev-list`, as they are read.
struct Revs<'a> {
	walk:     Walk,
	/// Whether any revision was named (`HEAD` is meant otherwise).
	named:    bool,
	not:      bool,
	excludes: Vec<&'a str>,
	icase:    bool,
	patterns: Vec<(char, &'a str)>,
	/// Paths read from stdin.
	paths:    Vec<String>,
}

impl<'a> Revs<'a> {
	fn new() -> Self {
		Self {
			walk:     Walk::default(),
			named:    false,
			not:      false,
			excludes: Vec::new(),
			icase:    false,
			patterns: Vec::new(),
			paths:    Vec::new(),
		}
	}

	/// Adds every ref of `kind` (`--branches`, …), or those `glob` matches.
	fn refs(&mut self, git: &Git<'_>, kind: &str, glob: Option<&str>) -> Res {
		self.named = true;
		let glob = glob.map(|glob| {
			let whole = if glob.starts_with("refs/") {
				glob.to_owned()
			} else {
				format!("{kind}{glob}")
			};
			if whole.contains(['*', '?', '[']) {
				whole
			} else {
				format!("{whole}/*")
			}
		});
		let matches = |pattern: &str, name: &str| {
			gix::glob::wildmatch(
				BStr::new(pattern),
				BStr::new(name),
				gix::glob::wildmatch::Mode::empty(),
			)
		};
		let excludes = std::mem::take(&mut self.excludes);
		for r in git.refs(kind)? {
			let short = r.name.strip_prefix(kind).unwrap_or(&r.name);
			if excludes
				.iter()
				.any(|pattern| matches(pattern, if kind == "refs/" { &r.name } else { short }))
				|| glob.as_ref().is_some_and(|glob| !matches(glob, &r.name))
			{
				continue;
			}
			if let (Kind::Commit, id) = git.peel(r.id)? {
				let range = &mut self.walk.range;
				if self.not {
					&mut range.exclude
				} else {
					&mut range.include
				}
				.push(id);
			}
		}
		Ok(())
	}

	/// Reads revisions from stdin.
	fn stdin(&mut self, git: &Git<'_>) -> Res {
		let mut not = false;
		let text = git.input.to_str_lossy();
		let mut lines = text.lines();
		while let Some(line) = lines.next() {
			match line {
				"" => {},
				"--not" => not = !not,
				"--" => {
					self.paths.extend(lines.by_ref().map(str::to_owned));
				},
				spec => {
					self.named = true;
					if !git.range(&mut self.walk.range, spec, not)? {
						return Err(fatal(format_args!("bad revision '{spec}'")));
					}
				},
			}
		}
		Ok(())
	}

	/// Reads a revision option; whether it was one.
	fn option(&mut self, git: &Git<'_>, arg: Arg<'a>, args: &mut Args<'a>) -> Res<bool> {
		let date = |args: &mut Args<'a>| -> Res<i64> {
			let text = args.value()?;
			format::parse_date(text)
				.map(|(time, _)| time)
				.ok_or_else(|| fatal(format_args!("invalid date: {text}")))
		};
		let walk = &mut self.walk;
		match arg {
			Arg::Short('n') | Arg::Long("max-count") => {
				let count: i64 = args.value()?.parse().map_err(|_| fatal("not an integer"))?;
				walk.max = usize::try_from(count).ok();
			},
			Arg::Short(digit @ '0'..='9') => {
				let rest = args.attached().unwrap_or_default();
				walk.max = Some(
					format!("{digit}{rest}")
						.parse()
						.map_err(|_| fatal(format_args!("'{digit}{rest}': not an integer")))?,
				);
			},
			Arg::Long("skip") => walk.skip = args.number()?,
			Arg::Long("since" | "after" | "since-as-filter") => walk.since = Some(date(args)?),
			Arg::Long("until" | "before") => walk.until = Some(date(args)?),
			Arg::Long("author") => self.patterns.push(('a', args.value()?)),
			Arg::Long("committer") => self.patterns.push(('c', args.value()?)),
			Arg::Long("grep") => self.patterns.push(('g', args.value()?)),
			Arg::Short('i') | Arg::Long("regexp-ignore-case") => self.icase = true,
			Arg::Short('E') | Arg::Long("extended-regexp") | Arg::Short('P') => {},
			Arg::Long("no-merges") => walk.max_parents = Some(1),
			Arg::Long("merges") => walk.min_parents = 2,
			Arg::Long("min-parents") => walk.min_parents = args.number()?,
			Arg::Long("max-parents") => walk.max_parents = Some(args.number()?),
			Arg::Long("first-parent") => walk.first_parent = true,
			Arg::Long("date-order" | "author-date-order") => walk.order = Order::Date,
			Arg::Long("topo-order") => walk.order = Order::Topo,
			Arg::Long("reverse") => walk.reverse = true,
			Arg::Long("not") => self.not = !self.not,
			Arg::Long("all") => {
				self.refs(git, "refs/", None)?;
				if let Some(id) = git.head()?.id() {
					let range = &mut self.walk.range;
					if self.not {
						&mut range.exclude
					} else {
						&mut range.include
					}
					.push(id);
				}
			},
			Arg::Long("branches") => self.refs(git, "refs/heads/", args.attached())?,
			Arg::Long("tags") => self.refs(git, "refs/tags/", args.attached())?,
			Arg::Long("remotes") => self.refs(git, "refs/remotes/", args.attached())?,
			Arg::Long("glob") => {
				let glob = args.value()?;
				self.refs(git, "refs/", Some(glob))?;
			},
			Arg::Long("exclude") => self.excludes.push(args.value()?),
			Arg::Long("stdin") => self.stdin(git)?,
			_ => return Ok(false),
		}
		Ok(true)
	}

	/// The walk asked for, over `paths`; `HEAD`'s when nothing was named.
	fn finish(mut self, git: &Git<'_>, paths: Paths, default: bool) -> Res<Walk> {
		for (what, text) in &self.patterns {
			// git's basic expressions escape what these take bare.
			let pattern = regex::bytes::RegexBuilder::new(text)
				.case_insensitive(self.icase)
				.multi_line(true)
				.build()
				.or_else(|_| regex::bytes::Regex::new(&regex::escape(text)))
				.map_err(|error| fatal(format_args!("command line, '{text}': {error}")))?;
			match what {
				'a' => self.walk.author.push(pattern),
				'c' => self.walk.committer.push(pattern),
				_ => self.walk.grep.push(pattern),
			}
		}
		if !self.named && default {
			let head = git.head()?;
			let id = head.id().ok_or_else(|| match &head {
				Head::Branch { .. } => fatal(format_args!(
					"your current branch '{}' does not have any commits yet",
					head.branch().unwrap_or_default()
				)),
				Head::Detached(_) => fatal("bad default revision 'HEAD'"),
			})?;
			self.walk.range.include.push(id);
		}
		self.walk.paths = if self.paths.is_empty() {
			paths
		} else {
			let paths: Vec<&str> = self.paths.iter().map(String::as_str).collect();
			Paths::new(git, &paths)?
		};
		Ok(self.walk)
	}
}

/// How commits and their changes are shown.
struct Show<'g> {
	style:   Style<'g>,
	options: Options,
	graph:   Option<Graph>,
	/// Whether one was shown already.
	any:     bool,
	/// The root commit's files count as changes.
	root:    bool,
}

impl<'g> Show<'g> {
	/// Prints `shown` with its changes.
	fn commit(&mut self, shown: &Shown, paths: &Paths, reflog: Option<&ReflogName<'_>>) -> Res {
		let git = self.style.git;
		let mut text = self.style.commit(shown, reflog)?;
		let end = if self.options.nul { b'\0' } else { b'\n' };
		let oneline = matches!(self.style.pretty, Pretty::Oneline | Pretty::Reference);
		// Whether each ends itself, or a line stands between two.
		let ends = match &self.style.pretty {
			Pretty::User { form, ends } => {
				if form.is_empty() {
					text.clear();
				} else if *ends {
					text.push(end);
				}
				*ends || form.is_empty()
			},
			_ => oneline,
		};
		let blank = matches!(&self.style.pretty, Pretty::User { form, .. } if form.is_empty());
		let paths = shown.paths.as_ref().unwrap_or(paths);
		let changes = self.changes(shown, paths)?;
		let mut more = Vec::new();
		if !changes.is_empty() {
			let between = !oneline && !blank;
			if between && self.options.stat && self.options.patch {
				more.extend_from_slice(b"---\n");
			} else if between {
				more.push(b'\n');
			}
			more.extend(changes);
		}
		let apart = self.any && !ends;
		self.any = true;
		let user = matches!(self.style.pretty, Pretty::User { ends: false, .. });
		if let Some(graph) = &mut self.graph {
			let mark = if self.style.marks { shown.mark } else { '*' };
			if user && !text.ends_with(b"\n") {
				text.push(b'\n');
				git.put(&graph.commit(shown, &text, &more, false, mark));
			} else {
				git.put(&graph.commit(shown, &text, &more, apart, mark));
			}
			return Ok(());
		}
		if apart {
			git.put(&[end]);
		}
		git.put(&text);
		if user && !more.is_empty() && !text.is_empty() {
			git.put(b"\n");
		}
		git.put(&more);
		Ok(())
	}

	/// What `shown` changed, as asked.
	fn changes(&self, shown: &Shown, paths: &Paths) -> Res<Vec<u8>> {
		if !self.options.any() {
			return Ok(Vec::new());
		}
		let git = self.style.git;
		let commit = &shown.commit;
		let sides = Sides::stored(git);
		let against = |parent: Option<Id>| -> Res<Vec<u8>> {
			let old = parent.map(|id| git.tree_of(id)).transpose()?;
			let (mut gone, mut came) = git.changed(old, Some(commit.tree))?;
			gone.retain(|path, _| paths.has(path.as_bstr()));
			came.retain(|path, _| paths.has(path.as_bstr()));
			let pairs = sides.pairs(gone, came, self.options.renames)?;
			sides.print(pairs, &self.options)
		};
		if commit.parents.is_empty() && !self.root {
			return Ok(Vec::new());
		}
		if commit.parents.len() < 2 {
			return against(commit.parents.first().copied());
		}
		match self.options.merges {
			Merges::None => Ok(Vec::new()),
			Merges::First => against(commit.parents.first().copied()),
			Merges::Each => {
				let mut text = Vec::new();
				for parent in &commit.parents {
					text.extend(against(Some(*parent))?);
				}
				Ok(text)
			},
			Merges::Combined => {
				let options = &self.options;
				if options.stat || options.numstat || options.shortstat || options.summary {
					let mut first = options.clone();
					first.patch = false;
					let old = git.tree_of(commit.parents[0])?;
					let (mut gone, mut came) = git.changed(Some(old), Some(commit.tree))?;
					gone.retain(|path, _| paths.has(path.as_bstr()));
					came.retain(|path, _| paths.has(path.as_bstr()));
					let mut text = sides.print(sides.pairs(gone, came, options.renames)?, &first)?;
					if options.patch {
						let patch = diff::combined(git, commit.id, paths, options)?;
						if !patch.is_empty() {
							text.push(b'\n');
							text.extend(patch);
						}
					}
					return Ok(text);
				}
				diff::combined(git, commit.id, paths, options)
			},
		}
	}
}

/// What `log` and `show` have in common besides the walk.
struct Looks {
	pretty:   Option<String>,
	oneline:  bool,
	short:    Option<bool>,
	date:     Option<DateMode>,
	/// `--decorate`: `None` as configured; `Some(None)` not at all.
	decorate: Option<Option<bool>>,
	graph:    bool,
	marks:    bool,
	parents:  bool,
	reflog:   bool,
}

impl Looks {
	const fn new() -> Self {
		Self {
			pretty:   None,
			oneline:  false,
			short:    None,
			date:     None,
			decorate: None,
			graph:    false,
			marks:    false,
			parents:  false,
			reflog:   false,
		}
	}

	/// Reads an option about looks; whether it was one.
	fn option(&mut self, arg: Arg<'_>, args: &mut Args<'_>) -> Res<bool> {
		match arg {
			Arg::Long("oneline") => {
				self.pretty = Some(String::from("oneline"));
				self.oneline = true;
			},
			Arg::Long("format" | "pretty") => {
				self.pretty = Some(args.attached().unwrap_or("medium").to_owned());
			},
			Arg::Long("abbrev-commit") => self.short = Some(true),
			Arg::Long("no-abbrev-commit") => self.short = Some(false),
			Arg::Long("date") => self.date = Some(DateMode::parse(args.value()?)?),
			Arg::Long("relative-date") => self.date = Some(DateMode::Relative),
			Arg::Long("decorate") => {
				self.decorate = Some(match args.attached().unwrap_or("short") {
					"no" => None,
					"full" => Some(true),
					_ => Some(false),
				});
			},
			Arg::Long("no-decorate") => self.decorate = Some(None),
			Arg::Long("graph") => self.graph = true,
			Arg::Long("no-graph") => self.graph = false,
			Arg::Long("left-right") => self.marks = true,
			Arg::Long("parents") => self.parents = true,
			Arg::Short('g') | Arg::Long("walk-reflogs") => self.reflog = true,
			Arg::Long(
				"no-show-signature" | "no-notes" | "no-mailmap" | "use-mailmap" | "mailmap"
				| "no-expand-tabs",
			) => {},
			Arg::Long("show-signature") => {
				return Err(args.refused("this git checks no signatures"));
			},
			_ => return Ok(false),
		}
		Ok(true)
	}

	/// The style asked for, over the configured one.
	fn style<'g>(&self, git: &'g Git<'g>, options: &Options) -> Res<Style<'g>> {
		let mut style = Style::new(git);
		let pretty = self
			.pretty
			.as_deref()
			.or_else(|| git.config.get("format.pretty"))
			.unwrap_or("medium");
		style.pretty = Pretty::parse(git, pretty)?;
		style.color = options.color;
		style.abbrev = options.abbrev;
		style.short = self
			.short
			.unwrap_or(self.oneline || git.config.bool("log.abbrevcommit", false));
		style.date = match (&self.date, git.config.get("log.date")) {
			(Some(date), _) => Some(date.clone()),
			(None, Some(date)) => Some(DateMode::parse(date)?),
			(None, None) => None,
		};
		let configured = match git.config.get("log.decorate") {
			Some("full") => Some(Some(true)),
			Some("short" | "true" | "yes" | "on") => Some(Some(false)),
			Some("false" | "no" | "off") => Some(None),
			_ => None,
		};
		let decorate = self
			.decorate
			.or(configured)
			.unwrap_or_else(|| git.shown().then_some(false));
		style.refs = decorate
			.map(|full| Decorations::new(git, full, options.color))
			.transpose()?;
		style.marks = self.marks;
		style.parents = self.parents;
		Ok(style)
	}
}

/// `git log`.
pub fn log(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = Options::new(git);
	options.merges = Merges::None;
	let mut revs = Revs::new();
	let mut looks = Looks::new();
	let mut follow = false;
	let mut specs = Vec::new();
	let paths = {
		let (options, revs, looks, follow) = (&mut options, &mut revs, &mut looks, &mut follow);
		let mut picked = None;
		// Read by both closures.
		let range = std::cell::RefCell::new((Range::default(), false));
		let not = std::cell::Cell::new(false);
		let paths = diff::split(
			git,
			args,
			|arg, args| {
				match arg {
					Arg::Long("follow") => *follow = true,
					Arg::Long("no-follow") => *follow = false,
					Arg::Short('S') => picked = Some(BString::from(args.value()?)),
					Arg::Short('m') => options.merges = Merges::Each,
					Arg::Short('c') => {
						options.merges = Merges::Combined;
						options.patch = true;
					},
					arg => {
						if looks.option(arg, args)? {
							return Ok(true);
						}
						if matches!(arg, Arg::Short('i' | 'n' | '0'..='9' | 'E' | 'P') | Arg::Long(_))
							&& revs.option(git, arg, args)?
						{
							not.set(revs.not);
							return Ok(true);
						}
						return options.option(arg, args);
					},
				}
				Ok(true)
			},
			|spec| {
				let mut range = range.borrow_mut();
				let found = git.range(&mut range.0, spec, not.get())?;
				range.1 |= found;
				if found {
					specs.push(spec);
				}
				Ok(found)
			},
		)?;
		revs.walk.pickaxe = picked;
		let (range, named) = range.into_inner();
		revs.named |= named;
		revs.walk.range.include.extend(range.include);
		revs.walk.range.exclude.extend(range.exclude);
		revs.walk.range.ends = revs.walk.range.ends.or(range.ends);
		paths
	};
	options.color = git.color(options.asked_color, "diff");
	let first = revs.walk.first_parent;
	if first && options.merges == Merges::None {
		options.merges = Merges::First;
	}
	if looks.reflog {
		let name = specs.first().copied().unwrap_or("HEAD");
		let style = looks.style(git, &options)?;
		return walk_log(git, name, &revs.finish(git, paths, false)?, style, options);
	}
	let mut walk = revs.finish(git, paths, true)?;
	walk.follow = follow;
	if follow && walk.paths.single().is_none() {
		return Err(fatal("--follow requires exactly one pathspec"));
	}
	if looks.graph {
		if walk.reverse {
			return Err(fatal("options '--reverse' and '--graph' cannot be used together"));
		}
		walk.rewrite = true;
		if walk.order == Order::Default {
			walk.order = Order::Topo;
		}
	}
	walk.rewrite |= looks.parents;
	let style = looks.style(git, &options)?;
	let graph = looks.graph.then(|| Graph::new(options.color));
	let mut show = Show { style, options, graph, any: false, root: true };
	for shown in git.walk(&walk)? {
		show.commit(&shown, &walk.paths, None)?;
	}
	Ok(())
}

/// Shows the log of ref `name` (`-g`).
fn walk_log(git: &Git<'_>, name: &str, walk: &Walk, style: Style<'_>, options: Options) -> Res {
	let full = git
		.full_name(name)?
		.ok_or_else(|| super::rev::unknown(name))?;
	let mut show = Show { style, options, graph: None, any: false, root: true };
	let max = walk.max.unwrap_or(usize::MAX);
	for (at, line) in git
		.log_of(&full)?
		.iter()
		.enumerate()
		.skip(walk.skip)
		.take(max)
	{
		if line.new.is_null() {
			continue;
		}
		let commit = git.commit(line.new)?;
		let shown = Shown { parents: commit.parents.clone(), commit, mark: '>', paths: None };
		let reflog = ReflogName {
			selector: format!(
				"{}@{{{at}}}",
				if name == full {
					refs::short(name)
				} else {
					name
				}
			),
			full:     format!("{full}@{{{at}}}"),
			message:  &line.message,
			who:      &line.who,
		};
		show.commit(&shown, &walk.paths, Some(&reflog))?;
	}
	Ok(())
}

/// Shows the log of ref `name` as `args` (`log` options) say.
pub fn list_log(git: &Git<'_>, name: &str, form: &str, args: &mut Args<'_>) -> Res {
	let mut options = Options::new(git);
	options.merges = Merges::None;
	let mut looks = Looks::new();
	looks.pretty = Some(form.to_owned());
	let mut revs = Revs::new();
	while let Some(arg) = args.next() {
		if !looks.option(arg, args)? && !revs.option(git, arg, args)? && !options.option(arg, args)? {
			return Err(args.unknown());
		}
	}
	options.color = git.color(options.asked_color, "diff");
	if git.lookup(name)?.is_none() {
		return Ok(());
	}
	let style = looks.style(git, &options)?;
	let walk = revs.finish(git, Paths::default(), false)?;
	walk_log(git, name, &walk, style, options)
}

/// `git reflog`.
pub fn reflog(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = Options::new(git);
	options.merges = Merges::None;
	let mut looks = Looks::new();
	looks.pretty = Some(String::from("oneline"));
	looks.oneline = true;
	let mut revs = Revs::new();
	let mut names: Vec<&str> = Vec::new();
	while let Some(arg) = args.next() {
		match arg {
			Arg::Value("show") if names.is_empty() => {},
			Arg::Value(verb @ ("expire" | "delete" | "drop" | "exists" | "list"))
				if names.is_empty() =>
			{
				return Err(fatal(format_args!("this git only shows reflogs, not 'reflog {verb}'")));
			},
			Arg::Value(name) => names.push(name),
			Arg::Dashes => {},
			arg => {
				if !looks.option(arg, args)?
					&& !revs.option(git, arg, args)?
					&& !options.option(arg, args)?
				{
					return Err(args.unknown());
				}
			},
		}
	}
	options.color = git.color(options.asked_color, "diff");
	let name = names.first().copied().unwrap_or("HEAD");
	if name == "HEAD" && git.head()?.id().is_none() {
		return Err(fatal(format_args!(
			"your current branch '{}' does not have any commits yet",
			git.head()?.branch().unwrap_or_default()
		)));
	}
	let style = looks.style(git, &options)?;
	let walk = revs.finish(git, Paths::default(), false)?;
	walk_log(git, name, &walk, style, options)
}

/// `git show`.
pub fn show(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = Options::new(git);
	let mut looks = Looks::new();
	let mut specs: Vec<&str> = Vec::new();
	let paths = diff::split(
		git,
		args,
		|arg, args| {
			if arg == Arg::Short('m') {
				options.merges = Merges::Each;
				return Ok(true);
			}
			if arg == Arg::Long("first-parent") {
				options.merges = Merges::First;
				return Ok(true);
			}
			if arg == Arg::Long("no-walk") {
				return Ok(true);
			}
			Ok(looks.option(arg, args)? || options.option(arg, args)?)
		},
		|spec| {
			let found = spec.contains("..") && !spec.contains(':')
				|| git.rev(spec).is_some_and(|id| git.has(id));
			if found {
				specs.push(spec);
			}
			Ok(found)
		},
	)?;
	if !options.any() && !options.silent {
		options.patch = true;
	}
	options.color = git.color(options.asked_color, "diff");
	if specs.is_empty() {
		git.head_id()?;
		specs.push("HEAD");
	}
	let style = looks.style(git, &options)?;
	let color = options.color;
	let mut show = Show { style, options, graph: None, any: false, root: true };
	for spec in specs {
		if spec.contains("..") && !spec.contains(':') {
			let mut walk = Walk::default();
			if !git.range(&mut walk.range, spec, false)? {
				return Err(fatal(format_args!("bad revision '{spec}'")));
			}
			for shown in git.walk(&walk)? {
				show.commit(&shown, &paths, None)?;
			}
			continue;
		}
		let mut id = git.need(spec)?;
		loop {
			let (kind, data) = git.object(id)?;
			match kind {
				Kind::Commit => {
					let commit = git.commit(id)?;
					let shown =
						Shown { parents: commit.parents.clone(), commit, mark: '>', paths: None };
					show.commit(&shown, &paths, None)?;
				},
				Kind::Tag => {
					let tag = git.tag(id)?;
					let yellow = if color { format::YELLOW } else { "" };
					if show.any {
						git.put(b"\n");
					}
					out!(git, "{}\n", format::paint(yellow, format_args!("tag {}", tag.name)));
					if let Some(tagger) = &tag.tagger {
						let date = show.style.date.clone().unwrap_or(DateMode::Default);
						out!(
							git,
							"Tagger: {} <{}>\nDate:   {}\n",
							tagger.name,
							tagger.email,
							date.show(tagger)
						);
					}
					out!(git, "\n");
					git.put(&tag.message);
					show.any = true;
					id = tag.target;
					continue;
				},
				Kind::Tree => {
					let yellow = if color { format::YELLOW } else { "" };
					if show.any {
						git.put(b"\n");
					}
					out!(git, "{}\n\n", format::paint(yellow, format_args!("tree {spec}")));
					for (name, node) in git.entries(id)? {
						git.put(&name);
						git.put(if node.mode == super::git::DIR {
							b"/\n"
						} else {
							b"\n"
						});
					}
					show.any = true;
				},
				Kind::Blob => {
					git.put(&data);
				},
			}
			break;
		}
	}
	Ok(())
}

/// `git rev-list`.
pub fn rev_list(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut revs = Revs::new();
	let mut looks = Looks::new();
	let mut options = Options::plain();
	let (mut count, mut silent) = (false, false);
	let mut ids = Vec::new();
	let not = std::cell::Cell::new(false);
	let mut range = Range::default();
	let mut named = false;
	let paths = diff::split(
		git,
		args,
		|arg, args| {
			match arg {
				Arg::Long("count") => count = true,
				Arg::Long("quiet") => silent = true,
				Arg::Long("objects" | "boundary" | "bisect" | "use-bitmap-index" | "cherry-pick") => {
					return Err(args.refused("not supported by this git"));
				},
				Arg::Long("abbrev") => return options.option(arg, args),
				arg => {
					let known = looks.option(arg, args)? || revs.option(git, arg, args)?;
					not.set(revs.not);
					return Ok(known);
				},
			}
			Ok(true)
		},
		|spec| {
			let found = git.range(&mut range, spec, not.get())?;
			named |= found;
			Ok(found)
		},
	)?;
	revs.named |= named;
	revs.walk.range.include.extend(range.include);
	revs.walk.range.exclude.extend(range.exclude);
	revs.walk.range.ends = range.ends;
	if !revs.named {
		return Err(Die {
			code: 129,
			text: String::from("usage: git rev-list [<options>] <commit>... [--] [<path>...]\n"),
		});
	}
	let mut walk = revs.finish(git, paths, false)?;
	walk.rewrite |= looks.parents && !walk.paths.is_empty();
	let shown = git.walk(&walk)?;
	if count {
		if looks.marks {
			let left = shown.iter().filter(|shown| shown.mark == '<').count();
			out!(git, "{left}\t{}\n", shown.len() - left);
		} else {
			out!(git, "{}\n", shown.len());
		}
		return Ok(());
	}
	if silent {
		return Ok(());
	}
	if looks.pretty.is_some() {
		let mut style = looks.style(git, &options)?;
		style.refs = None;
		for shown in &shown {
			if style.pretty != Pretty::Oneline {
				out!(git, "commit {}\n", shown.commit.id);
			}
			git.put(&style.commit(shown, None)?);
			if matches!(style.pretty, Pretty::User { .. }) {
				git.put(b"\n");
			}
		}
		return Ok(());
	}
	for shown in shown {
		let id = |id: Id| {
			if looks.short == Some(true) {
				git.short(id)
			} else {
				id.to_string()
			}
		};
		let mut line = String::new();
		if looks.marks {
			line.push(shown.mark);
		}
		line += &id(shown.commit.id);
		if looks.parents {
			for parent in &shown.parents {
				line.push(' ');
				line += &id(*parent);
			}
		}
		line.push('\n');
		ids.push(line);
	}
	git.put(ids.concat().as_bytes());
	Ok(())
}

/// `git shortlog`.
pub fn shortlog(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let (mut summary, mut numbered, mut email) = (false, false, false);
	let mut revs = Revs::new();
	let mut range = Range::default();
	let mut named = false;
	let paths = diff::split(
		git,
		args,
		|arg, args| {
			match arg {
				Arg::Short('s') | Arg::Long("summary") => summary = true,
				Arg::Short('n') | Arg::Long("numbered") => numbered = true,
				Arg::Short('e') | Arg::Long("email") => email = true,
				arg => return revs.option(git, arg, args),
			}
			Ok(true)
		},
		|spec| {
			let found = git.range(&mut range, spec, false)?;
			named |= found;
			Ok(found)
		},
	)?;
	revs.named |= named;
	revs.walk.range.include.extend(range.include);
	revs.walk.range.exclude.extend(range.exclude);
	let walk = revs.finish(git, paths, true)?;
	let mut by: BTreeMap<BString, Vec<BString>> = BTreeMap::new();
	for shown in git.walk(&walk)? {
		let author = &shown.commit.author;
		let name = if email {
			BString::from(format!("{} <{}>", author.name, author.email))
		} else {
			author.name.clone()
		};
		by.entry(name).or_default().push(shown.commit.subject());
	}
	let mut list: Vec<(BString, Vec<BString>)> = by.into_iter().collect();
	if numbered {
		list.sort_by_key(|(_, subjects)| std::cmp::Reverse(subjects.len()));
	}
	for (name, subjects) in list {
		if summary {
			out!(git, "{:>6}\t{name}\n", subjects.len());
			continue;
		}
		out!(git, "{name} ({}):\n", subjects.len());
		for subject in subjects.iter().rev() {
			out!(git, "      {subject}\n");
		}
		out!(git, "\n");
	}
	Ok(())
}

/// `git format-patch`.
pub fn format_patch(git: &Git<'_>, args: &mut Args<'_>) -> Res {
	let mut options = Options::new(git);
	let mut stdout = false;
	let mut max = None;
	let mut into = ".";
	let mut specs: Vec<&str> = Vec::new();
	let paths = diff::split(
		git,
		args,
		|arg, args| {
			match arg {
				Arg::Long("stdout") => stdout = true,
				Arg::Short(digit @ '0'..='9') => {
					let rest = args.attached().unwrap_or_default();
					max = format!("{digit}{rest}").parse().ok();
				},
				Arg::Short('n' | 'N') | Arg::Long("no-numbered" | "no-signature") => {},
				Arg::Short('o') | Arg::Long("output-directory") => into = args.value()?,
				arg => return options.option(arg, args),
			}
			Ok(true)
		},
		|spec| {
			let found = spec.contains("..") || git.rev(spec).is_some();
			if found {
				specs.push(spec);
			}
			Ok(found)
		},
	)?;
	let mut walk = Walk { max, max_parents: Some(1), ..Walk::default() };
	match specs.as_slice() {
		[] => walk.range.include.push(git.head_id()?),
		[one] if max.is_none() && !one.contains("..") => {
			walk.range.exclude.push(git.need_commit(one)?);
			walk.range.include.push(git.head_id()?);
		},
		specs => {
			for spec in specs {
				if !git.range(&mut walk.range, spec, false)? {
					return Err(super::rev::unknown(spec));
				}
			}
		},
	}
	walk.order = Order::Topo;
	let mut shown = git.walk(&walk)?;
	shown.reverse();
	options.stat = true;
	options.summary = true;
	options.patch = true;
	options.binary = true;
	options.width = 72;
	let total = shown.len();
	let mut style = Style::new(git);
	style.pretty = Pretty::Mail;
	for (at, shown) in shown.iter().enumerate() {
		let commit = &shown.commit;
		let sides = Sides::stored(git);
		let old = commit
			.parents
			.first()
			.map(|id| git.tree_of(*id))
			.transpose()?;
		let (mut gone, mut came) = git.changed(old, Some(commit.tree))?;
		gone.retain(|path, _| paths.has(path.as_bstr()));
		came.retain(|path, _| paths.has(path.as_bstr()));
		let pairs = sides.pairs(gone, came, options.renames)?;
		let mut mail = style.commit(shown, None)?;
		if total > 1 {
			let number = format!("[PATCH {}/{total}]", at + 1);
			mail = mail.replacen(b"[PATCH]", number.as_bytes(), 1);
		}
		mail.extend_from_slice(b"---\n");
		mail.extend(sides.print(pairs, &options)?);
		mail.extend_from_slice(format!("-- \n{}\n\n", super::help::VERSION).as_bytes());
		if stdout {
			git.put(&mail);
		} else {
			let subject = format::slug(commit.subject().as_bstr());
			let name = format!("{:04}-{:.52}.patch", at + 1, subject);
			let shown = if into == "." {
				name
			} else {
				format!("{}/{name}", into.trim_end_matches('/'))
			};
			let path = git.path(&shown);
			if let Some(dir) = path.parent() {
				std::fs::create_dir_all(dir).map_err(fatal)?;
			}
			std::fs::write(&path, &mail).map_err(fatal)?;
			out!(git, "{shown}\n");
		}
	}
	Ok(())
}
