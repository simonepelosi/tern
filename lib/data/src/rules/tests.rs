use std::path::Path;

use super::*;
use crate::apply;

const IGNORE: &str = "# Build output\n/target/\n/dist/\n*.log\n\n# \
                      Editors\n.idea/\n.vscode/*\n!.vscode/settings.json\n\n# \
                      Secrets\n.env\n!.env.example\n\n# Assets\nassets/\n!assets/icons/*.svg\n";

const ATTRS: &str = "[attr]bin -diff -merge -text\n\n# Line endings\n*            text=auto \
                     eol=lf\n*.{bat,ps1}  eol=crlf\n\n# Binaries\n*.png binary\n*.psd filter=lfs \
                     diff=lfs merge=lfs -text\n  \"with space.txt\" text\n";

fn run(text: &str, flavor: Flavor, op: RuleOp<'_>) -> String {
	let rules = parse(text, flavor);
	let splices = edit(&rules, text, &op).unwrap_or_else(|e| panic!("{op:?}: {e}"));
	assert!(
		splices
			.windows(2)
			.all(|w| w[0].range.end <= w[1].range.start),
		"{splices:?}"
	);
	apply(text, &splices)
}

fn ig(op: RuleOp<'_>) -> String {
	run(IGNORE, Flavor::Ignore, op)
}

fn at(op: RuleOp<'_>) -> String {
	run(ATTRS, Flavor::Attributes, op)
}

fn patterns(rules: &Rules) -> Vec<&str> {
	rules.rules.iter().map(|r| r.pattern.as_str()).collect()
}

#[test]
fn ignore_shape() {
	let rules = parse(IGNORE, Flavor::Ignore);
	let titles: Vec<_> = rules.sections.iter().map(|s| s.title.as_str()).collect();
	assert_eq!(titles, ["Build output", "Editors", "Secrets", "Assets"]);
	assert_eq!(&IGNORE[rules.sections[1].span.clone()], "# Editors");
	assert_eq!(patterns(&rules), [
		"/target",
		"/dist",
		"*.log",
		".idea",
		".vscode/*",
		".vscode/settings.json",
		".env",
		".env.example",
		"assets",
		"assets/icons/*.svg"
	]);
	let target = &rules.rules[0];
	assert_eq!(
		(target.line, target.dir_only, target.anchored, target.negated),
		(2, true, true, false)
	);
	assert_eq!(&IGNORE[target.pattern_span.clone()], "/target/");
	let log = &rules.rules[2];
	assert_eq!((log.anchored, log.dir_only, log.section), (false, false, Some(0)));
	let keep = &rules.rules[9];
	assert_eq!((keep.line, keep.negated, keep.anchored, keep.section), (17, true, true, Some(3)));
	assert_eq!(&IGNORE[keep.span.clone()], "!assets/icons/*.svg");
}

#[test]
fn ignore_escapes_and_crlf() {
	let text = "\\#hash\r\n\\!bang\r\nkeep\\ \r\ntrail  \r\n# note\r\nlast";
	let rules = parse(text, Flavor::Ignore);
	assert_eq!(patterns(&rules), ["#hash", "!bang", "keep ", "trail", "last"]);
	assert!(rules.rules.iter().all(|r| !r.negated));
	assert_eq!(&text[rules.rules[2].pattern_span.clone()], "keep\\ ");
	assert_eq!(&text[rules.rules[3].pattern_span.clone()], "trail");
	assert_eq!(&text[rules.rules[3].span.clone()], "trail  ");
	assert_eq!(rules.rules[4].line, 6);
	// A comment after a rule (no blank line) titles nothing.
	assert!(rules.sections.is_empty());
	assert_eq!(
		run(text, Flavor::Ignore, RuleOp::Insert { index: 5, line: "new/" }),
		"\\#hash\r\n\\!bang\r\nkeep\\ \r\ntrail  \r\n# note\r\nlast\r\nnew/"
	);
	assert_eq!(
		run(text, Flavor::Ignore, RuleOp::Remove { rule: 4 }),
		"\\#hash\r\n\\!bang\r\nkeep\\ \r\ntrail  "
	);
	assert_eq!(
		run(text, Flavor::Ignore, RuleOp::Move { rule: 4, index: 0 }),
		"# note\r\nlast\r\n\\#hash\r\n\\!bang\r\nkeep\\ \r\ntrail  "
	);
	assert_eq!(
		run(text, Flavor::Ignore, RuleOp::Move { rule: 0, index: 5 }),
		"\\!bang\r\nkeep\\ \r\ntrail  \r\n# note\r\nlast\r\n\\#hash"
	);
}

#[test]
fn attributes_shape() {
	let rules = parse(ATTRS, Flavor::Attributes);
	assert_eq!(rules.macros.len(), 1);
	assert_eq!(rules.macros[0].name, "bin");
	let states: Vec<_> = rules.macros[0]
		.attrs
		.iter()
		.map(|a| (a.name.as_str(), a.state.clone()))
		.collect();
	assert_eq!(states, [("diff", State::Unset), ("merge", State::Unset), ("text", State::Unset)]);
	assert_eq!(patterns(&rules), ["*", "*.{bat,ps1}", "*.png", "*.psd", "with space.txt"]);
	let star = &rules.rules[0];
	assert_eq!(star.attrs[0], Attr {
		name:  "text".into(),
		state: State::Value("auto".into()),
		span:  ATTRS.find("text=auto").unwrap()..ATTRS.find(" eol=lf").unwrap(),
	});
	let quoted = &rules.rules[4];
	assert_eq!(&ATTRS[quoted.pattern_span.clone()], "\"with space.txt\"");
	assert_eq!(&ATTRS[quoted.span.clone()], "  \"with space.txt\" text");
	assert_eq!(
		rules
			.sections
			.iter()
			.map(|s| s.title.as_str())
			.collect::<Vec<_>>(),
		["Line endings", "Binaries"]
	);
	assert!(!is_lfs(&rules.rules[2]));
	assert!(is_lfs(&rules.rules[3]));
	let lockable = parse("*.psd -text lockable merge=lfs diff=lfs filter=lfs\n", Flavor::Attributes);
	assert!(is_lfs(&lockable.rules[0]));
	let escaped = parse("\"a\\tb\\042\" -diff\n", Flavor::Attributes);
	assert_eq!(escaped.rules[0].pattern, "a\tb\"");
}

/// Every rule set to what it already is leaves the text alone, and every
/// rule's span is its line.
#[test]
fn identity() {
	for (text, flavor) in [
		(IGNORE, Flavor::Ignore),
		(ATTRS, Flavor::Attributes),
		("a\r\n\r\n# t\r\nb  \r\n\\#c", Flavor::Ignore),
	] {
		let rules = parse(text, flavor);
		let mut lines = 0;
		let mut pos = 0;
		while pos < text.len() {
			let line = parse::line_at(text, pos);
			lines += 1;
			if let Some(r) = rules.rules.iter().find(|r| r.line == lines) {
				assert_eq!(r.span, line.start..line.end);
			}
			pos = line.next;
		}
		for (i, r) in rules.rules.iter().enumerate() {
			let written = &text[r.pattern_span.clone()];
			let same = edit(&rules, text, &RuleOp::SetPattern { rule: i, pattern: written }).unwrap();
			assert!(same.is_empty(), "{written}");
			for a in &r.attrs {
				let op = RuleOp::SetAttr { rule: i, name: &a.name, state: Some(a.state.clone()) };
				assert!(edit(&rules, text, &op).unwrap().is_empty());
			}
			assert!(
				edit(&rules, text, &RuleOp::Move { rule: i, index: i })
					.unwrap()
					.is_empty()
			);
			let next = rules.rules.get(i + 1);
			if next.is_none_or(|n| n.line == r.line + 1) {
				assert!(
					edit(&rules, text, &RuleOp::Move { rule: i, index: i + 1 })
						.unwrap()
						.is_empty()
				);
			}
		}
		let title = rules.sections.first().map(|s| s.title.clone());
		if let (Some(title), Some(first)) =
			(title, rules.rules.iter().position(|r| r.section == Some(0)))
		{
			let op = RuleOp::Comment { rule: first, text: Some(&title) };
			assert!(edit(&rules, text, &op).unwrap().is_empty());
		}
	}
}

#[test]
fn insert_and_add_section() {
	assert_eq!(
		ig(RuleOp::Insert { index: 3, line: "out/" }),
		IGNORE.replace("# Editors\n.idea/", "# Editors\nout/\n.idea/")
	);
	assert_eq!(
		ig(RuleOp::Insert { index: 2, line: "*.tmp" }),
		IGNORE.replace("*.log\n", "*.tmp\n*.log\n")
	);
	assert_eq!(ig(RuleOp::Insert { index: 10, line: "*.bak" }), format!("{IGNORE}*.bak\n"));
	assert!(matches!(
		edit(&parse(IGNORE, Flavor::Ignore), IGNORE, &RuleOp::Insert { index: 0, line: "# no" }),
		Err(EditError::Invalid(_))
	));
	assert!(matches!(
		edit(&parse(IGNORE, Flavor::Ignore), IGNORE, &RuleOp::Insert { index: 0, line: "a\nb" }),
		Err(EditError::Invalid(_))
	));
	assert_eq!(
		edit(&parse(IGNORE, Flavor::Ignore), IGNORE, &RuleOp::Insert { index: 11, line: "x" }),
		Err(EditError::Missing)
	);
	assert_eq!(
		ig(RuleOp::AddSection {
			title: Some("Rust"),
			lines: &["# Generated by Cargo", "/target/", "", "**/*.rs.bk", "*.pdb", "*.pdb"],
		}),
		format!("{IGNORE}\n# Rust\n**/*.rs.bk\n*.pdb\n")
	);
	assert_eq!(
		ig(RuleOp::AddSection { title: None, lines: &["coverage/"] }),
		format!("{IGNORE}coverage/\n")
	);
	let rules = parse(IGNORE, Flavor::Ignore);
	let op = RuleOp::AddSection { title: Some("Again"), lines: &["/target/", ".env"] };
	assert!(edit(&rules, IGNORE, &op).unwrap().is_empty());
	assert_eq!(
		run("a\n\n", Flavor::Ignore, RuleOp::AddSection { title: Some("B"), lines: &["b"] }),
		"a\n\n# B\nb\n"
	);
	assert_eq!(
		run("a", Flavor::Ignore, RuleOp::AddSection { title: Some("B"), lines: &["b"] }),
		"a\n\n# B\nb"
	);
	assert_eq!(
		run("", Flavor::Ignore, RuleOp::AddSection { title: Some("B"), lines: &["b"] }),
		"# B\nb\n"
	);
	assert_eq!(
		at(RuleOp::AddSection {
			title: Some("LFS"),
			lines: &["*.blend filter=lfs diff=lfs merge=lfs -text", "*.png   binary"],
		}),
		format!("{ATTRS}\n# LFS\n*.blend filter=lfs diff=lfs merge=lfs -text\n")
	);
}

#[test]
fn remove() {
	assert_eq!(ig(RuleOp::Remove { rule: 1 }), IGNORE.replace("/dist/\n", ""));
	// The first rule of a section keeps the title for the rest.
	assert_eq!(ig(RuleOp::Remove { rule: 3 }), IGNORE.replace(".idea/\n", ""));
	// A section's only rules go one by one; the last takes the title along.
	let text = "a\n\n# Solo\nsolo\n\nb\n";
	assert_eq!(run(text, Flavor::Ignore, RuleOp::Remove { rule: 1 }), "a\n\nb\n");
	assert_eq!(run("# Solo\nsolo\n\nb\n", Flavor::Ignore, RuleOp::Remove { rule: 0 }), "b\n");
	assert_eq!(run("a\n\n# Solo\nsolo\n", Flavor::Ignore, RuleOp::Remove { rule: 1 }), "a\n");
	assert_eq!(run("a\n\n# Solo\nsolo", Flavor::Ignore, RuleOp::Remove { rule: 1 }), "a");
	// A comment on a rule (not a title) goes with it.
	assert_eq!(run("a\n# why\nb\nc\n", Flavor::Ignore, RuleOp::Remove { rule: 1 }), "a\nc\n");
}

#[test]
fn move_rules() {
	assert_eq!(
		ig(RuleOp::Move { rule: 0, index: 2 }),
		IGNORE.replace("/target/\n/dist/\n", "/dist/\n/target/\n")
	);
	// Before the first rule of a section: under its title.
	assert_eq!(
		ig(RuleOp::Move { rule: 0, index: 3 }),
		IGNORE
			.replace("/target/\n", "")
			.replace("# Editors\n", "# Editors\n/target/\n")
	);
	assert_eq!(
		ig(RuleOp::Move { rule: 2, index: 6 }),
		IGNORE
			.replace("*.log\n", "")
			.replace("# Secrets\n", "# Secrets\n*.log\n")
	);
	assert_eq!(
		ig(RuleOp::Move { rule: 0, index: 10 }),
		format!("{}/target/\n", IGNORE.replace("/target/\n", ""))
	);
	assert_eq!(
		run("a\n# why\nb\nc\n", Flavor::Ignore, RuleOp::Move { rule: 1, index: 3 }),
		"a\nc\n# why\nb\n"
	);
	assert_eq!(
		run("a\n# why\nb\nc\n", Flavor::Ignore, RuleOp::Move { rule: 2, index: 1 }),
		"a\nc\n# why\nb\n"
	);
	assert_eq!(
		edit(&parse(IGNORE, Flavor::Ignore), IGNORE, &RuleOp::Move { rule: 0, index: 11 }),
		Err(EditError::Missing)
	);
}

#[test]
fn set_pattern() {
	assert_eq!(
		ig(RuleOp::SetPattern { rule: 2, pattern: "*.trace" }),
		IGNORE.replace("*.log", "*.trace")
	);
	assert_eq!(
		ig(RuleOp::SetPattern { rule: 3, pattern: "#idea/" }),
		IGNORE.replace(".idea/", "\\#idea/")
	);
	assert_eq!(
		ig(RuleOp::SetPattern { rule: 3, pattern: "name " }),
		IGNORE.replace(".idea/", "name\\ ")
	);
	assert_eq!(
		ig(RuleOp::SetPattern { rule: 6, pattern: "!.env" }),
		IGNORE.replace("\n.env\n", "\n!.env\n")
	);
	assert_eq!(
		at(RuleOp::SetPattern { rule: 2, pattern: "my file.png" }),
		ATTRS.replace("*.png", "\"my file.png\"")
	);
	assert_eq!(
		at(RuleOp::SetPattern { rule: 4, pattern: "plain.txt" }),
		ATTRS.replace("\"with space.txt\"", "plain.txt")
	);
	let rules = parse(IGNORE, Flavor::Ignore);
	assert!(matches!(
		edit(&rules, IGNORE, &RuleOp::SetPattern { rule: 0, pattern: "" }),
		Err(EditError::Invalid(_))
	));
}

#[test]
fn set_attr() {
	let lfs = "filter=lfs diff=lfs merge=lfs -text";
	assert_eq!(
		at(RuleOp::SetAttr { rule: 0, name: "eol", state: Some(State::Value("crlf".into())) }),
		ATTRS.replace("text=auto eol=lf", "text=auto eol=crlf")
	);
	assert_eq!(
		at(RuleOp::SetAttr { rule: 0, name: "eol", state: None }),
		ATTRS.replace("text=auto eol=lf", "text=auto")
	);
	assert_eq!(
		at(RuleOp::SetAttr { rule: 0, name: "text", state: None }),
		ATTRS.replace("*            text=auto eol=lf", "* eol=lf")
	);
	assert_eq!(
		at(RuleOp::SetAttr { rule: 2, name: "diff", state: Some(State::Unset) }),
		ATTRS.replace("*.png binary", "*.png binary -diff")
	);
	assert_eq!(
		at(RuleOp::SetAttr { rule: 3, name: "lockable", state: Some(State::Set) }),
		ATTRS.replace(lfs, &format!("{lfs} lockable"))
	);
	assert_eq!(
		at(RuleOp::SetAttr { rule: 3, name: "text", state: Some(State::Unspecified) }),
		ATTRS.replace(lfs, "filter=lfs diff=lfs merge=lfs !text")
	);
	assert_eq!(
		run("a x -x x=1\n", Flavor::Attributes, RuleOp::SetAttr {
			rule:  0,
			name:  "x",
			state: Some(State::Unset),
		}),
		"a -x\n"
	);
	let rules = parse(ATTRS, Flavor::Attributes);
	let bad = RuleOp::SetAttr { rule: 0, name: "-x", state: Some(State::Set) };
	assert!(matches!(edit(&rules, ATTRS, &bad), Err(EditError::Invalid(_))));
	let bad = RuleOp::SetAttr { rule: 0, name: "eol", state: Some(State::Value("a b".into())) };
	assert!(matches!(edit(&rules, ATTRS, &bad), Err(EditError::Invalid(_))));
	let ignore = parse(IGNORE, Flavor::Ignore);
	let op = RuleOp::SetAttr { rule: 0, name: "text", state: Some(State::Set) };
	assert!(matches!(edit(&ignore, IGNORE, &op), Err(EditError::Unsupported(_))));
}

#[test]
fn comments() {
	assert_eq!(
		ig(RuleOp::Comment { rule: 3, text: Some("IDEs") }),
		IGNORE.replace("# Editors", "# IDEs")
	);
	assert_eq!(ig(RuleOp::Comment { rule: 3, text: None }), IGNORE.replace("# Editors\n", ""));
	assert_eq!(
		ig(RuleOp::Comment { rule: 4, text: Some("VS Code\n\nkeeps settings") }),
		IGNORE.replace(".vscode/*", "# VS Code\n#\n# keeps settings\n.vscode/*")
	);
	assert_eq!(
		at(RuleOp::Comment { rule: 4, text: Some("odd") }),
		ATTRS.replace("  \"with", "  # odd\n  \"with")
	);
	let crlf = "a\r\nb\r\n";
	assert_eq!(
		run(crlf, Flavor::Ignore, RuleOp::Comment { rule: 1, text: Some("x") }),
		"a\r\n# x\r\nb\r\n"
	);
}

/// A lint as (rule, its bytes, message, fix).
type Seen = (usize, String, String, Option<(String, String)>);

fn lints(text: &str, flavor: Flavor) -> Vec<Seen> {
	lint(&parse(text, flavor))
		.into_iter()
		.map(|l| (l.rule, text[l.span].to_owned(), l.message, l.fix))
		.collect()
}

#[test]
fn lint_reinclude() {
	let l = lint(&parse(IGNORE, Flavor::Ignore));
	assert_eq!(l.len(), 1, "{l:?}");
	assert_eq!((l[0].rule, l[0].severity), (9, Severity::Error));
	assert_eq!(&IGNORE[l[0].span.clone()], "assets/");
	assert_eq!(l[0].message, "assets/ is excluded by line 16, so nothing inside comes back");
	let (fix, label) = l[0].fix.clone().unwrap();
	assert_eq!(label, "use assets/* and re-include assets/icons/");
	let mut fixed = IGNORE.to_owned();
	fixed.replace_range(l[0].span.clone(), &fix);
	assert!(fixed.ends_with("assets/*\n!assets/icons/\nassets/icons/*\n!assets/icons/*.svg\n"));
	assert!(lint(&parse(&fixed, Flavor::Ignore)).is_empty());

	assert_eq!(lints("build\n!build/keep.txt\n", Flavor::Ignore), [(
		1,
		"build".into(),
		"build/ is excluded by line 1, so nothing inside comes back".into(),
		Some(("build/*".into(), "use build/*".into()))
	)]);
	let crlf = lint(&parse("/out/\r\n!/out/a/b\r\n", Flavor::Ignore));
	assert_eq!(crlf[0].fix.as_ref().unwrap().0, "/out/*\r\n!/out/a/\r\n/out/a/*");
	// Globs exclude too, without a fix; a re-included folder is fine.
	let globbed = lints("bu*/\n!build/keep\n", Flavor::Ignore);
	assert_eq!((globbed[0].1.as_str(), globbed[0].3.is_none()), ("bu*/", true));
	assert!(lint(&parse("dist/*\n!dist/keep\n", Flavor::Ignore)).is_empty());
	assert!(lint(&parse("a/*\n!a/b/\na/b/*\n!a/b/c\n", Flavor::Ignore)).is_empty());
	assert!(lint(&parse("**/tmp\n!src/keep\n", Flavor::Ignore)).is_empty());
	assert_eq!(lint(&parse("**/tmp/\n!x/tmp/keep\n", Flavor::Ignore)).len(), 1);
}

#[test]
fn lint_reinclude_with_mixed_wildcards() {
	for (pattern, dir, excluded) in [
		("src/**/cache-*[0-9]", "src/cache-v2", true),
		("src/**/cache-*[0-9]", "src/pkg/lib/cache-v2", true),
		("src/**/cache-*[0-9]", "src/pkg/lib/cache-vx", false),
		("src/**/cache-*[0-9]", "src/pkg/lib/cache-v/2", false),
		("src/**/cache-*[!0-9]", "src/pkg/lib/cache-vx", true),
		("src/**/cache-*[!0-9]", "src/pkg/lib/cache-v2", false),
		("src/*-?/cache/**", "src/pkg-a/cache/icons", true),
		("src/*-?/cache/**", "src/pkg/sub-a/cache/icons", false),
	] {
		let text = format!("{pattern}\n!{dir}/keep\n");
		let lints = lint(&parse(&text, Flavor::Ignore));
		assert_eq!(lints.len(), usize::from(excluded), "{text}{lints:?}");
		if let Some(lint) = lints.first() {
			assert_eq!(
				(lint.rule, lint.severity, &text[lint.span.clone()]),
				(1, Severity::Error, pattern)
			);
		}
	}
}

#[test]
fn glob_brackets_and_escapes() {
	for (pattern, path, matched) in [
		(r"src/**/cache\[-*", "src/pkg/cache[-v2", true),
		(r"src/**/cache\[-*", "src/pkg/cache]-v2", false),
		("src/**/cache[[-*", "src/pkg/cache[[-v2", true),
		("src/**/cache[[-*", "src/pkg/cache[-v2", false),
		("src/**/cache[!a]v2", "src/pkg/cache/v2", false),
		("src/**/cache[]a]v2", "src/pkg/cache]v2", true),
	] {
		assert_eq!(glob::matches(pattern.as_bytes(), path.as_bytes()), matched, "{pattern} | {path}");
	}
}

#[test]
fn lint_repeats_and_shadows() {
	assert_eq!(lints("*.log\nx\n*.log\n", Flavor::Ignore), [(
		2,
		"*.log".into(),
		"Repeats line 1".into(),
		None
	)]);
	assert_eq!(lints("foo\n!foo\n", Flavor::Ignore), [(
		0,
		"foo".into(),
		"Line 2 re-includes everything this rule ignores".into(),
		None
	)]);
	assert_eq!(
		lints("!foo\nfoo\n", Flavor::Ignore)[0].2,
		"Line 2 ignores these paths again, so this rule has no effect"
	);
	// Re-ignoring after a re-include is not a repeat.
	let l = lints("foo\n!foo\nfoo\n", Flavor::Ignore);
	assert_eq!(l.iter().map(|l| l.0).collect::<Vec<_>>(), [0, 1]);
	assert_eq!(lints("*.c  diff\n*.c diff\n", Flavor::Attributes), [(
		1,
		"*.c diff".into(),
		"Repeats line 1".into(),
		None
	)]);
	assert_eq!(lints("*.c diff\n*.c -diff text\n", Flavor::Attributes), [(
		0,
		"*.c diff".into(),
		"Line 2 sets these attributes for the same paths, so this rule has no effect".into(),
		None
	)]);
	assert!(lint(&parse("*.c diff\n*.c text\n", Flavor::Attributes)).is_empty());
}

#[test]
fn lint_spaces_and_stars() {
	assert_eq!(lints("a  \nb\\ \n", Flavor::Ignore), [(
		0,
		"  ".into(),
		"Git drops trailing spaces; escape the last one as \"\\ \" to keep them".into(),
		Some((String::new(), "remove the trailing spaces".into()))
	)]);
	let stars = |p: &str| !lint(&parse(p, Flavor::Ignore)).is_empty();
	for bad in ["a**b", "**foo", "foo**", "a/***/b", "x/**.rs"] {
		assert!(stars(bad), "{bad}");
	}
	for good in ["**/foo", "a/**/b", "a/**", "/**/x", "*.rs", "a\\*\\*b"] {
		assert!(!stars(good), "{good}");
	}
	assert_eq!(lints("src/**.rs text\n", Flavor::Attributes)[0].1, "src/**.rs");
}

#[test]
fn lint_attributes() {
	assert_eq!(lints("*.lock -diff linguist-generatd\n", Flavor::Attributes), [(
		0,
		"linguist-generatd".into(),
		"Git does not know linguist-generatd; did you mean linguist-generated?".into(),
		Some(("linguist-generated".into(), "use linguist-generated".into()))
	)]);
	assert_eq!(lints("*.x !tex\n", Flavor::Attributes)[0].1, "tex");
	assert_eq!(lints("*.x my-tool\n", Flavor::Attributes), [(
		0,
		"my-tool".into(),
		"Git does not know the attribute my-tool".into(),
		None
	)]);
	assert!(
		lint(&parse("[attr]my-tool -diff\n*.x my-tool linguist-vendored\n", Flavor::Attributes))
			.is_empty()
	);
	assert_eq!(
		lints("*.x -crlf\n", Flavor::Attributes)[0].3,
		Some(("-text".into(), "use -text".into()))
	);
	for (text, culprit) in [
		("*.bin -text eol=lf\n", "eol=lf"),
		("*.bin binary eol=lf\n", "eol=lf"),
		("[attr]raw -text\n*.bin raw eol=crlf\n", "eol=crlf"),
	] {
		assert_eq!(lints(text, Flavor::Attributes), [(
			0,
			culprit.into(),
			"eol has no effect: text is unset".into(),
			None
		)]);
	}
	assert!(lint(&parse("*.bin -text text eol=lf\n", Flavor::Attributes)).is_empty());
	let neg = lint(&parse("!*.x text\n", Flavor::Attributes));
	assert_eq!(
		(neg[0].severity, neg[0].message.as_str()),
		(Severity::Error, "Attributes files cannot negate patterns: git skips this line")
	);
	assert!(lint(&parse(ATTRS, Flavor::Attributes)).is_empty());
}

#[test]
fn lint_attributes_macro_order() {
	let text = "\
[attr]raw -text
[attr]raw text
[attr]layer raw diff
[attr]packed binary layer -text
*.first packed eol=lf
*.second packed layer eol=lf
*.third layer binary eol=crlf
*.fourth -packed eol=lf
*.fifth packed !text eol=lf
[attr]binary text
";
	// The file's `binary` definition takes precedence, even after the rules.
	let lints = lints(text, Flavor::Attributes);
	assert_eq!(lints, [(0, "eol=lf".into(), "eol has no effect: text is unset".into(), None)]);
}

#[test]
fn lint_attributes_macro_depth() {
	let text = "\
[attr]one two
[attr]two three
[attr]three four
[attr]four five
[attr]five six
[attr]six seven
[attr]seven wrapped
[attr]wrapped raw
[attr]raw -text
[attr]cycle-a -text cycle-b
[attr]cycle-b cycle-a
*.deep one eol=lf
*.direct wrapped eol=crlf
*.boundary two eol=lf
*.cycle cycle-a eol=lf
";
	let lints = lints(text, Flavor::Attributes);
	assert_eq!(
		lints
			.iter()
			.map(|(rule, span, ..)| (*rule, span.as_str()))
			.collect::<Vec<_>>(),
		[(1, "eol=crlf"), (2, "eol=lf"), (3, "eol=lf")]
	);
}

#[test]
fn flavors_by_path() {
	for (path, flavor) in [
		(".gitignore", Some(Flavor::Ignore)),
		("crates/tern/.gitignore", Some(Flavor::Ignore)),
		("web/.dockerignore", Some(Flavor::Ignore)),
		(".vscodeignore", Some(Flavor::Ignore)),
		("repo/.git/info/exclude", Some(Flavor::Ignore)),
		(".git/info/attributes", Some(Flavor::Attributes)),
		(".gitattributes", Some(Flavor::Attributes)),
		(".GitIgnore", Some(Flavor::Ignore)),
		("info/exclude", None),
		(".git/exclude", None),
		("gitignore", None),
		("exclude", None),
	] {
		assert_eq!(Flavor::from_path(Path::new(path)), flavor, "{path}");
	}
}

#[test]
fn bundled_templates() {
	let names: Vec<_> = templates().iter().map(|t| t.name).collect();
	assert_eq!(names, [
		"Go",
		"Java",
		"JetBrains",
		"Linux",
		"macOS",
		"Node",
		"Python",
		"Rust",
		"Swift",
		"VisualStudioCode",
		"Windows"
	]);
	for t in templates() {
		let rules = parse(t.text, Flavor::Ignore);
		assert!(!rules.rules.is_empty(), "{}", t.name);
		// Adding a template to a file that already has it adds nothing.
		let lines: Vec<&str> = t.text.lines().collect();
		let op = RuleOp::AddSection { title: Some(t.name), lines: &lines };
		assert!(edit(&rules, t.text, &op).unwrap().is_empty(), "{}", t.name);
	}
	let rust = templates().iter().find(|t| t.name == "Rust").unwrap();
	assert!(
		parse(rust.text, Flavor::Ignore)
			.rules
			.iter()
			.any(|r| r.pattern == "target")
	);
}
