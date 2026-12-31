//! Behavior of the parser's edge rules: emphasis flanking, strict
//! strikethrough, math delimiters, autolinks, link policy, swatches, block
//! structure, and borrowing from the source.

use std::{borrow::Cow, fmt::Write as _};

use stencil_color::Rgba8;
use stencil_markdown::{
	Block, CalloutKind, Cell, Definitions, HtmlToken, Inline, Length, ListItem, Math, Options, Pane,
	Pill, StepStatus, StepsPart, TreeNode, chunks, html_tokens, parse, parse_with,
};

/// The blocks of `src`.
fn blocks(src: &str) -> Vec<Block<'_>> {
	parse(src, &Options::default()).blocks
}

/// The inline content of `src`, which must be a single paragraph.
fn inlines(src: &str) -> Vec<Inline<'_>> {
	match blocks(src).as_slice() {
		[Block::Paragraph(content)] => content.clone(),
		other => panic!("expected one paragraph, got {other:?}"),
	}
}

/// A text node.
const fn text(s: &str) -> Inline<'_> {
	Inline::Text(Cow::Borrowed(s))
}

/// The plain text of inline nodes (text only), for compact assertions.
fn flat(nodes: &[Inline<'_>]) -> String {
	let mut out = String::new();
	for n in nodes {
		match n {
			Inline::Text(t) => out.push_str(t),
			Inline::SoftBreak => out.push('\n'),
			Inline::Em(c) => {
				out.push_str("<em>");
				out.push_str(&flat(c));
				out.push_str("</em>");
			},
			Inline::Strong(c) => {
				out.push_str("<strong>");
				out.push_str(&flat(c));
				out.push_str("</strong>");
			},
			Inline::Del(c) => {
				out.push_str("<del>");
				out.push_str(&flat(c));
				out.push_str("</del>");
			},
			Inline::Link { content, href, .. } => {
				let _ = write!(out, "<a {href}>{}</a>", flat(content));
			},
			Inline::Math { tex, display } => {
				let _ = write!(out, "<math {display}>{tex}</math>");
			},
			Inline::Code { text, .. } => {
				let _ = write!(out, "<code>{text}</code>");
			},
			Inline::Swatch { text, .. } => {
				let _ = write!(out, "<swatch>{text}</swatch>");
			},
			Inline::Pill { text, .. } => {
				let _ = write!(out, "<pill>{text}</pill>");
			},
			Inline::Note { tag, content, closed, .. } => {
				let end = if *closed { "]" } else { "" };
				let _ = write!(out, "<note>{tag}{}{end}</note>", flat(content));
			},
			Inline::Html(raw) => {
				let _ = write!(out, "<html>{raw}</html>");
			},
			Inline::Break => out.push_str("<br>"),
			Inline::Image { alt, src, .. } => {
				let _ = write!(out, "<img {src}>{alt}</img>");
			},
		}
	}
	out
}

/// Rendering of a one-paragraph document through [`flat`].
fn render(src: &str) -> String {
	flat(&inlines(src))
}

#[test]
fn underscore_does_not_emphasize_inside_words_but_star_does() {
	assert_eq!(render("snake_case_name and foo_bar_"), "snake_case_name and foo_bar_");
	assert_eq!(render("2*3*4"), "2<em>3</em>4");
	assert_eq!(render("_a_b and *a*b"), "_a_b and <em>a</em>b");
	assert_eq!(render("**bold with *em* inside**"), "<strong>bold with <em>em</em> inside</strong>");
	assert_eq!(render("***both***"), "<em><strong>both</strong></em>");
	assert_eq!(render("a * b *"), "a * b *");
}

#[test]
fn underscore_flanking_reads_whole_cjk_characters_and_full_width_punctuation() {
	// Between ideographs `_` is intraword; after `）` it only opens and is left
	// over. Full-width `，` and `：` are punctuation, so `_强调_` emphasizes.
	assert_eq!(
		render("请选择_选项：（推荐）_继续，_强调_：完成"),
		"请选择_选项：（推荐）_继续，<em>强调</em>：完成"
	);
}

#[test]
fn emphasis_rule_of_three_and_leftover_delimiters() {
	assert_eq!(render("*foo**bar**baz*"), "<em>foo<strong>bar</strong>baz</em>");
	assert_eq!(render("**foo*"), "*<em>foo</em>");
	assert_eq!(render("*foo**bar*"), "<em>foo**bar</em>");
}

#[test]
fn strikethrough_is_strict() {
	assert_eq!(render("~~gone~~ stays"), "<del>gone</del> stays");
	assert_eq!(render("~~ spaced~~ and ~~spaced ~~"), "~~ spaced~~ and ~~spaced ~~");
	assert_eq!(render("~single~"), "~single~");
	assert_eq!(render("x ~~~triple~~~ and ~~a~~~"), "x ~~~triple~~~ and ~~a~~~");
	assert_eq!(render("~~del **bold**~~"), "<del>del <strong>bold</strong></del>");
}

#[test]
fn dollar_math_follows_the_anti_currency_rules() {
	assert_eq!(render("costs $5 and $10"), "costs $5 and $10");
	assert_eq!(render("$x^2$ and $$y$$"), "<math false>x^2</math> and <math true>y</math>");
	assert_eq!(render("$ x$ and $x $"), "$ x$ and $x $");
	assert_eq!(render("$x$5 more"), "$x$5 more");
	assert_eq!(
		render("${first}-${last} and ${}^{14}$C"),
		"${first}-${last} and <math false>{}^{14}</math>C"
	);
	assert_eq!(render("\\$x$ literal"), "$x$ literal");
	assert_eq!(render("$a\nb$"), "$a\nb$");
	assert_eq!(render("$x `code` y$"), "$x <code>code</code> y$");
	assert_eq!(render("$$ $$"), "$$ $$");
	let about = "only with $$ ig, and unlike streaming, only on $$ closure";
	assert_eq!(render(about), about, "words between the delimiters are prose");
	assert_eq!(render("so $it is$ ok"), "so $it is$ ok");
	assert_eq!(
		render(r"$$ \text{so on} $$, $x and y$, $$ab + cd$$"),
		r"<math true> \text{so on} </math>, <math false>x and y</math>, <math true>ab + cd</math>"
	);
	assert_eq!(
		render("\\(a \\\\) b\\) and \\[\\]"),
		"<math false>a \\\\) b</math> and <math true></math>"
	);
}

#[test]
fn dollar_math_does_not_close_inside_a_brace_group() {
	assert_eq!(
		render(r"$\colorbox{yellow}{$\det(A)=0$}$, then $b$"),
		r"<math false>\colorbox{yellow}{$\det(A)=0$}</math>, then <math false>b</math>"
	);
	assert_eq!(render(r"$\{$ and $}x$"), r"<math false>\{</math> and <math false>}x</math>");
	assert_eq!(render("${a$ b"), "${a$ b");
}

#[test]
fn display_math_blocks() {
	let doc = blocks("$$\na\n\nb\n$$\n\n$$\\frac12$$\n\n\\[\nx\n\\]");
	let tex: Vec<&str> = doc
		.iter()
		.map(|b| match b {
			Block::Math { tex } => tex.as_ref(),
			other => panic!("expected math, got {other:?}"),
		})
		.collect();
	assert_eq!(tex, ["a\n\nb", "\\frac12", "x"]);
	assert!(matches!(&blocks("$$\nnot closed")[..], [Block::Paragraph(_)]));
	assert!(
		matches!(&blocks("text\n$$\nx\n$$")[..], [Block::Paragraph(c)] if matches!(c[..], [_, Inline::SoftBreak, Inline::Math { display: true, .. }])),
		"a block opener cannot interrupt a paragraph"
	);
}

#[test]
fn bare_math_environments_become_display_math() {
	let doc = blocks("Solve:\nf(x) =\n\\begin{cases} 1 \\\\\n0\n\\end{cases}\nafter");
	assert_eq!(doc.len(), 3, "{doc:?}");
	assert!(matches!(&doc[0], Block::Paragraph(c) if c == &[text("Solve:")]));
	assert!(
		matches!(&doc[1], Block::Math { tex } if tex == "f(x) =\n\\begin{cases} 1 \\\\\n0\n\\end{cases}")
	);
	assert!(matches!(&blocks("\\begin{tabular}\nx\n\\end{tabular}")[..], [Block::Paragraph(_)]));
	assert!(
		!blocks("\\begin{align}\na\n\nb\n\\end{align}")
			.iter()
			.any(|b| matches!(b, Block::Math { .. })),
		"a blank line inside ends the candidate"
	);
	assert!(matches!(&blocks("\\begin{align*}x\\end{align*}")[..], [Block::Math { .. }]));
}

#[test]
fn bare_autolinks_trim_and_respect_left_boundaries() {
	assert_eq!(
		render("(see https://a.b/c). and https://a.b/(c)"),
		"(see <a https://a.b/c>https://a.b/c</a>). and <a https://a.b/(c)>https://a.b/(c)</a>"
	);
	assert_eq!(render("a \"l (https://x)\" b"), "a \"l (<a https://x>https://x</a>)\" b");
	assert_eq!(
		render("PR(https://a.b/1)은 (https://a.b/(c))에서 and https://a.b/(c))+d"),
		"PR(<a https://a.b/1>https://a.b/1</a>)은 (<a https://a.b/(c)>https://a.b/(c)</a>)에서 and \
		 <a https://a.b/(c))+d>https://a.b/(c))+d</a>"
	);
	assert_eq!(render("www.x.com, now"), "<a http://www.x.com>www.x.com</a>, now");
	assert_eq!(render("~/meta/www.share/x and xhttp://a.b"), "~/meta/www.share/x and xhttp://a.b");
	assert_eq!(render("*https://a.b/c*"), "<em><a https://a.b/c>https://a.b/c</a></em>");
	assert_eq!(render("mail me@x.org. or a@b"), "mail <a mailto:me@x.org>me@x.org</a>. or a@b");
	assert_eq!(render("[see http://a.b](x)"), "<a x>see http://a.b</a>");
}

#[test]
fn bare_urls_end_before_full_width_punctuation() {
	assert_eq!(
		render("阅读 https://a.b/docs/extensions，了解你要怎么帮助开发 Chrome 插件"),
		"阅读 <a https://a.b/docs/extensions>https://a.b/docs/extensions</a>，了解你要怎么帮助开发 \
		 Chrome 插件"
	);
	for mark in "，。、；：！？（）「」『』【】《》．｡､".chars() {
		for url in ["https://a.b", "https://a.b/c?d=e#f", "https://a.b/(c)", "file:///tmp/x.html"] {
			assert_eq!(render(&format!("{url}{mark}好")), format!("<a {url}>{url}</a>{mark}好"));
		}
	}
	// What the mark leaves at the end is trimmed as before any other end.
	assert_eq!(render("https://a.b/c.）好"), "<a https://a.b/c>https://a.b/c</a>.）好");
	assert_eq!(render("www.a.b，好"), "<a http://www.a.b>www.a.b</a>，好");
	assert_eq!(render("https://，好"), "https://，好");
	// Other non-ASCII text stays in the URL.
	assert_eq!(render("https://a.b/你好/é–x"), "<a https://a.b/你好/é–x>https://a.b/你好/é–x</a>");
	// A link written out keeps its whole target.
	assert_eq!(render("<https://a.b/你，好>"), "<a https://a.b/你，好>https://a.b/你，好</a>");
	assert_eq!(render("[x](https://a.b/你，好)"), "<a https://a.b/你，好>x</a>");
}

#[test]
fn only_web_mail_file_and_relative_links_survive() {
	assert_eq!(render("[x](javascript:alert(1)) [y](data:text/html,z)"), "x y");
	// omp hands a finished reply's links over resolved to `file:` URLs.
	assert_eq!(
		render("[a.rs](file:///work/a.rs#L3) <file:///b%20c.md>"),
		"<a file:///work/a.rs#L3>a.rs</a> <a file:///b%20c.md>file:///b%20c.md</a>"
	);
	// A bare `file://` URL links as a bare web URL does (tern-sdk#19).
	assert_eq!(
		render("see file:///tmp/x/page.html."),
		"see <a file:///tmp/x/page.html>file:///tmp/x/page.html</a>."
	);
	assert_eq!(render("<ftp://f.org/x> ftp://f.org/y"), "ftp://f.org/x ftp://f.org/y");
	assert_eq!(
		render("[m](MAILTO:a@b.c) <HTTPS://a.b>"),
		"<a MAILTO:a@b.c>m</a> <a HTTPS://a.b>HTTPS://a.b</a>"
	);
	match &inlines("[d](docs/a.md) [e](https://docs/a.md)")[..] {
		[Inline::Link { internal: true, .. }, _, Inline::Link { internal: false, .. }] => {},
		other => panic!("{other:?}"),
	}
}

#[test]
fn swatches_in_prose_are_strict() {
	let found: Vec<String> = inlines(
		"#abc #123 #6C5E #fff8 #1e90ff #1e90ff80 foo#fff &#fff #fffg #1e90ffa \
		 #01234567-89ab-cdef-0123-456789abcdef (#ABC)",
	)
	.iter()
	.filter_map(|n| match n {
		Inline::Swatch { text, .. } => Some((*text).to_owned()),
		_ => None,
	})
	.collect();
	assert_eq!(found, ["#abc", "#1e90ff", "#1e90ff80", "#ABC"]);
	match &inlines("#1e90ff80")[..] {
		[Inline::Swatch { color, .. }] => assert_eq!(*color, Rgba8([0x1e, 0x90, 0xff, 0x80])),
		other => panic!("{other:?}"),
	}
	match &inlines("`#123` `#12`")[..] {
		[Inline::Code { swatch: Some(c), .. }, _, Inline::Code { swatch: None, .. }] => {
			assert_eq!(*c, Rgba8([0x11, 0x22, 0x33, 0xff]));
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn setext_underlines_win_over_custom_rules() {
	assert!(matches!(&blocks("Para\n===")[..], [Block::Heading { level: 1, .. }]));
	assert!(matches!(&blocks("Para\n---")[..], [Block::Heading { level: 2, .. }]));
	assert!(matches!(&blocks("===\n\n───\n\n━ ━ ━\n\n— — —")[..], [
		Block::Rule,
		Block::Rule,
		Block::Rule,
		Block::Rule
	]));
	assert!(matches!(&blocks("Para\n= = =")[..], [Block::Paragraph(_), Block::Rule]));
	assert!(matches!(&blocks("Para\n═══")[..], [Block::Paragraph(_), Block::Rule]));
	assert!(matches!(&blocks("==")[..], [Block::Paragraph(_)]));
}

#[test]
fn list_tightness() {
	let tight = |src: &str| match &blocks(src)[..] {
		[Block::List { tight, .. }] => *tight,
		other => panic!("{other:?}"),
	};
	assert!(tight("- a\n- b"));
	assert!(!tight("- a\n\n- b"));
	assert!(!tight("- a\n\n  b"));
	assert!(tight("- a\n  - b\n- c"));
	assert!(tight("- ```\n  x\n\n  y\n  ```\n- z"), "blank lines in a fence do not loosen");
	assert!(!tight("1. a\n\n   b\n2. c"));
}

#[test]
fn list_structure_follows_markers_and_indentation() {
	let doc = blocks("1. a\n1) b\n- c\n+ d");
	assert_eq!(doc.len(), 4, "a changed marker starts a new list: {doc:?}");
	match &blocks("3. x\n4. y")[..] {
		[Block::List { start: Some(3), items, .. }] => assert_eq!(items.len(), 2),
		other => panic!("{other:?}"),
	}
	assert!(
		matches!(&blocks("para\n2. not a list")[..], [Block::Paragraph(_)]),
		"only a list starting at 1 interrupts a paragraph"
	);
	match &blocks("- a\n  - b\n    c\n")[..] {
		[Block::List { items, .. }] => {
			assert!(matches!(&items[0].blocks[..], [Block::Paragraph(_), Block::List { .. }]));
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn task_items() {
	match &blocks("- [ ] open\n- [x] done\n- [X] upper\n- [y] no\n- [ ]tight")[..] {
		[Block::List { tasks: true, items, .. }] => {
			let tasks: Vec<Option<bool>> = items.iter().map(|i| i.task).collect();
			assert_eq!(tasks, [Some(false), Some(true), Some(true), None, None]);
			assert!(matches!(&items[0].blocks[..], [Block::Paragraph(c)] if c == &[text("open")]));
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn lazy_continuation_extends_paragraphs_only() {
	match &blocks("> a\nb")[..] {
		[Block::Quote(inner)] => assert!(matches!(&inner[..], [Block::Paragraph(c)] if c.len() == 3)),
		other => panic!("{other:?}"),
	}
	assert!(matches!(&blocks("> a\n\nb")[..], [Block::Quote(_), Block::Paragraph(_)]));
	assert!(matches!(&blocks("> a\n---")[..], [Block::Quote(_), Block::Rule]));
	match &blocks("> [!WARNING]\n> body\nlazy")[..] {
		[Block::Callout { kind: CalloutKind::Warning, blocks, .. }] => {
			assert!(matches!(&blocks[..], [Block::Paragraph(c)] if c.len() == 3));
		},
		other => panic!("{other:?}"),
	}
	// Text after the marker is the callout's title (Obsidian's form).
	assert!(
		matches!(&blocks("> [!NOTE] text")[..], [Block::Callout { title, .. }] if flat(title) == "text")
	);
}

/// The deepest container nesting in `blocks` (quotes, callouts, lists and
/// items each count) and the plain text of its innermost paragraph.
fn deepest(blocks: &[Block<'_>]) -> (usize, String) {
	blocks
		.iter()
		.map(|block| match block {
			Block::Quote(inner) | Block::Callout { blocks: inner, .. } => {
				let (depth, text) = deepest(inner);
				(depth + 1, text)
			},
			Block::List { items, .. } => items
				.iter()
				.map(|item| {
					let (depth, text) = deepest(&item.blocks);
					(depth + 2, text)
				})
				.max_by_key(|(depth, _)| *depth)
				.unwrap_or((1, String::new())),
			Block::Paragraph(content) => (0, flat(content)),
			_ => (0, String::new()),
		})
		.max_by_key(|(depth, _)| *depth)
		.unwrap_or_default()
}

/// The deepest inline element nesting in `nodes`.
fn inline_depth(nodes: &[Inline<'_>]) -> usize {
	nodes
		.iter()
		.map(|n| match n {
			Inline::Em(c) | Inline::Strong(c) | Inline::Del(c) | Inline::Link { content: c, .. } => {
				inline_depth(c) + 1
			},
			_ => 0,
		})
		.max()
		.unwrap_or(0)
}

#[test]
fn containers_past_the_depth_limit_stay_text() {
	let quotes = format!("{}x", "> ".repeat(100));
	let (depth, text) = deepest(&blocks(&quotes));
	assert_eq!(depth, 32);
	assert_eq!(text, format!("{}x", "> ".repeat(68)), "the markers past the limit stay text");
	let lists = format!("{}x", "- ".repeat(100));
	let (depth, text) = deepest(&blocks(&lists));
	assert_eq!(depth, 32);
	assert_eq!(text, format!("{}x", "- ".repeat(84)));
	// A list opened at the limit still takes its sibling items.
	let at_limit = "> ".repeat(31);
	match deepest_list(&blocks(&format!("{at_limit}- a\n{at_limit}- b"))) {
		Some(items) => assert_eq!(items, 2),
		None => panic!("no list at the limit"),
	}
}

/// The item count of the innermost list in `blocks`, through quotes.
fn deepest_list(blocks: &[Block<'_>]) -> Option<usize> {
	blocks.iter().find_map(|block| match block {
		Block::Quote(inner) => deepest_list(inner),
		Block::List { items, .. } => Some(items.len()),
		_ => None,
	})
}

#[test]
fn emphasis_past_the_depth_limit_adds_no_element() {
	let stars = "*".repeat(200);
	let src = format!("{stars}x{stars}");
	let content = inlines(&src);
	assert_eq!(inline_depth(&content), 32);
	assert!(flat(&content).contains('x'));
	let src = format!("[{stars}x{stars}](https://a.b)");
	assert_eq!(inline_depth(&inlines(&src)), 32, "a link counts toward the limit");
}

#[test]
fn table_needs_matching_delimiter_row() {
	assert!(matches!(&blocks("| a | b |\n| --- |")[..], [Block::Paragraph(_)]));
	assert!(matches!(&blocks("a | b\n--- | --- | ---")[..], [Block::Paragraph(_)]));
	match &blocks("intro\n| a | b\\|c |\n| :-: | --: |\n| 1 |\n| x | y | z |\nlazy row\n\nafter")[..]
	{
		[Block::Paragraph(_), Block::Table { head, rows, align }, Block::Paragraph(_)] => {
			assert_eq!(head.len(), 2);
			assert_eq!(flat(&head[1]), "b|c");
			assert_eq!(align.len(), 2);
			assert_eq!(rows.len(), 3);
			assert!(rows.iter().all(|r| r.len() == 2));
			assert!(matches!(&rows[0][1], Cell::Inline(c) if c.is_empty()));
		},
		other => panic!("{other:?}"),
	}
	match &blocks("| Sev |\n| --- |\n| High |\n| high risk |")[..] {
		[Block::Table { rows, .. }] => {
			assert!(matches!(rows[0][0], Cell::Severity { text: "High", .. }));
			assert!(matches!(rows[1][0], Cell::Inline(_)));
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn table_pipes_inside_math_stay_in_the_formula() {
	let src = "| a | b |\n| - | - |\n| $|x|$ | \\(\\|v\\|\\) |\n| $5 | $10 |";
	let [Block::Table { rows, .. }] = &blocks(src)[..] else {
		panic!("one table")
	};
	let tex: Vec<Vec<String>> = rows
		.iter()
		.map(|row| {
			row.iter()
				.map(|cell| match cell {
					Cell::Inline(content) => format!("{content:?}"),
					other => panic!("{other:?}"),
				})
				.collect()
		})
		.collect();
	assert!(tex[0][0].contains(r#"Math { tex: "|x|""#), "{tex:?}");
	assert!(tex[0][1].contains(r#"Math { tex: "\\|v\\|""#), "{tex:?}");
	assert_eq!(rows[1].len(), 2, "currency still splits");
}

#[test]
fn entities_decode() {
	assert_eq!(
		render("&amp; &copy; &#65; &#x1F600; &#0; &#xD800; &bogus; &MDASH; &mdash;"),
		"& © A 😀 \u{FFFD} \u{FFFD} &bogus; &MDASH; —"
	);
	assert!(
		inlines("&hellip;")
			.iter()
			.all(|n| matches!(n, Inline::Text(Cow::Borrowed(_))))
	);
	match &inlines("[x](a&amp;b \"t&quot;\")")[..] {
		[Inline::Link { href, title: Some(title), .. }] => {
			assert_eq!(href, "a&b");
			assert_eq!(title, "t\"");
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn reference_labels_match_case_and_space_insensitively() {
	let src = "[Foo  Bar]: /first 'T'\n[foo bar]: /second\n\n[x][FOO\nbar] [foo bar] [Foo Bar][] \
	           [y][nope] [nope]";
	assert_eq!(
		render_doc(src),
		"<a /first>x</a> <a /first>foo bar</a> <a /first>Foo Bar</a> [y][nope] [nope]"
	);
	assert!(blocks("[a]: /u").is_empty(), "a definition renders nothing");
	assert!(matches!(&blocks("[a]: /u\nText\n===")[..], [Block::Heading { level: 1, .. }]));
}

/// [`flat`] of the last paragraph of `src`.
fn render_doc(src: &str) -> String {
	match blocks(src).last() {
		Some(Block::Paragraph(content)) => flat(content),
		other => panic!("{other:?}"),
	}
}

#[test]
fn inline_html_normalizations() {
	assert_eq!(
		render("a<br>b <span class=\"x\">kept</span> <b title=\"a>b\">x</b> <!-- c -->"),
		"a<br>b kept <html><b title=\"a>b\"></html>x<html></b></html> <html><!-- c --></html>"
	);
	assert_eq!(render("<code>a &lt; b</code> and <code>open"), "<code>a < b</code> and open");
	assert!(
		matches!(&blocks("<div>\n*x*\n</div>")[..], [Block::Html(raw)] if raw == "<div>\n*x*\n</div>")
	);
}

#[test]
fn a_lone_tag_line_wraps_markdown_instead_of_swallowing_it() {
	// Agent prompts wrap Markdown in their own tags, no blank line after them.
	let src = "<done>\nIt holds:\n- one\n- two\n</done>\n\n<rules_for_every_agent>\n- three";
	let doc = blocks(src);
	let [
		Block::Html(done),
		Block::Paragraph(_),
		Block::List { items, .. },
		Block::Html(close),
		Block::Html(rules),
		Block::List { .. },
	] = &doc[..]
	else {
		panic!("{doc:?}");
	};
	assert_eq!((&**done, &**close, &**rules), ("<done>", "</done>", "<rules_for_every_agent>"));
	// The closing tag under the item's text stays on its own line.
	assert!(matches!(&items[1].blocks[..], [Block::Paragraph(c)] if flat(c) == "two"));
	let doc = blocks("<settings>\nA = 1\nB = 2\n</settings>");
	assert!(
		matches!(&doc[..], [Block::Html(_), Block::Paragraph(_), Block::Html(c)] if &**c == "</settings>"),
		"{doc:?}"
	);
	// A tag the inline parser reads as something else stays in the text.
	assert!(matches!(&blocks("a\n<br>\nb")[..], [Block::Paragraph(_)]));
	// Markup lines, a tag still open across lines and lines indented 4+
	// columns stay in the block.
	let html = "<picture>\n  <source srcset=\"a\">\n<img\n  src=\"b\">\n    text\n</picture>";
	assert!(matches!(&blocks(html)[..], [Block::Html(raw)] if raw == html));
	assert_eq!(render("a <file_path> b"), "a <html><file_path></html> b");
}

/// A tag image's `(src, alt, title, width, height)`, sizes as CSS text.
fn tag_image<'a>(node: &'a Inline<'_>) -> (&'a str, &'a str, Option<&'a str>, String, String) {
	let Inline::Image { src, alt, title, size, tag: Some(_) } = node else {
		panic!("expected an <img> tag image, got {node:?}");
	};
	let css = |len: Option<Length>| {
		len.map_or_else(String::new, |l| format!("{}{}", l.value, l.unit.suffix()))
	};
	(&**src, &**alt, title.as_deref(), css(size.width), css(size.height))
}

#[test]
fn img_tags_are_images_sized_by_css_lengths() {
	let doc = blocks(
		"Look:\n\n<img src=\"shot.png\" alt=\"Shot\" width=\"50%\">\n\nand <img src='a.png' \
		 height=40px> inline",
	);
	let [Block::Paragraph(look), Block::Paragraph(shot), Block::Paragraph(prose)] = &doc[..] else {
		panic!("{doc:?}");
	};
	assert_eq!(flat(look), "Look:");
	let [img] = &shot[..] else { panic!("{shot:?}") };
	assert_eq!(tag_image(img), ("shot.png", "Shot", None, "50%".into(), String::new()));
	let [and, img, rest] = &prose[..] else {
		panic!("{prose:?}")
	};
	assert_eq!((and, rest), (&text("and "), &text(" inline")));
	assert_eq!(tag_image(img), ("a.png", "", None, String::new(), "40px".into()));

	// A block of several tags is a paragraph of them, in order.
	let doc = blocks("<img src=a.png>\n  <IMG SRC=\"b.png\" />");
	let [Block::Paragraph(imgs)] = &doc[..] else {
		panic!("{doc:?}")
	};
	let srcs: Vec<&str> = imgs
		.iter()
		.filter(|n| !matches!(n, Inline::SoftBreak))
		.map(|n| tag_image(n).0)
		.collect();
	assert_eq!(srcs, ["a.png", "b.png"]);

	// Any case and order, every quoting, entities decoded, the first of a
	// name winning, other attributes ignored.
	let nodes = inlines(
		"x <img Title='T &quot;q&quot;' class=pic WIDTH=12.5em height=\"3Ch\" alt=\"A &amp; B\" \
		 src=x.png?a=1&amp;b=2 src=other.png>",
	);
	assert_eq!(
		tag_image(&nodes[1]),
		("x.png?a=1&b=2", "A & B", Some("T \"q\""), "12.5em".into(), "3ch".into())
	);
	let nodes = inlines("x <img src=a.png width=20 height=10vh>");
	let (.., width, height) = tag_image(&nodes[1]);
	assert_eq!((width.as_str(), height.as_str()), ("20px", "10vh"));

	// Sizes CSS does not take leave the natural size.
	for bad in ["auto", "-5", "+5", "1e3", "NaN", "5pt", "", "1.2.3", "px"] {
		let src = format!("x <img src=a.png width=\"{bad}\" height=\"{bad}\">");
		let nodes = inlines(&src);
		let (.., width, height) = tag_image(&nodes[1]);
		assert_eq!((width.as_str(), height.as_str()), ("", ""), "{bad:?}");
	}

	// Without a src, or mixed with other markup, it stays raw HTML.
	assert_eq!(
		render("a <img alt=x> <img src=\"\"> b"),
		"a <html><img alt=x></html> <html><img src=\"\"></html> b"
	);
	let wrapped = "<p align=\"center\"><img src=a.png></p>";
	assert!(matches!(&blocks(wrapped)[..], [Block::Html(raw)] if raw == wrapped));
	assert!(matches!(&blocks("<div>x</div>")[..], [Block::Html(raw)] if raw == "<div>x</div>"));
	assert!(matches!(&blocks("<img>")[..], [Block::Html(raw)] if raw == "<img>"));
	assert!(matches!(&blocks("<img src=a.png>\ntext")[..], [
		Block::Paragraph(_),
		Block::Paragraph(_)
	]));
	// A closing tag is no image.
	assert_eq!(render("a </img> b"), "a <html></img></html> b");
}

#[test]
fn html_tokens_split_raw_html_into_colored_pieces() {
	use HtmlToken::{Attr, Comment, Name, Punct, Text, Value};
	let pieces = |raw| {
		let mut out = Vec::new();
		html_tokens(raw, |token, text| out.push((token, text)));
		out
	};
	assert_eq!(pieces(r#"<img src="a>b" alt=x hidden/>"#), [
		(Punct, "<"),
		(Name, "img"),
		(Text, " "),
		(Attr, "src"),
		(Punct, "="),
		(Value, r#""a>b""#),
		(Text, " "),
		(Attr, "alt"),
		(Punct, "="),
		(Value, "x"),
		(Text, " "),
		(Attr, "hidden"),
		(Punct, "/>"),
	]);
	// Text keeps a `<` that opens no tag; an unterminated comment runs on.
	assert_eq!(pieces("a < b <!-- c --> <br />\n</rules_for_every_agent> <!x"), [
		(Text, "a < b "),
		(Comment, "<!-- c -->"),
		(Text, " "),
		(Punct, "<"),
		(Name, "br"),
		(Text, " "),
		(Punct, "/>"),
		(Text, "\n"),
		(Punct, "</"),
		(Name, "rules_for_every_agent"),
		(Punct, ">"),
		(Text, " "),
		(Comment, "<!x"),
	]);
}

#[test]
fn orphan_closing_fence_is_dropped_only_in_rich_documents() {
	let repaired = blocks("Prose.\n```\n## Heading\n| a | b |\n|---|---|\n| 1 | 2 |");
	assert!(matches!(&repaired[..], [
		Block::Paragraph(_),
		Block::Heading { .. },
		Block::Table { .. }
	]));
	let example = blocks("Example:\n```\n## Heading\n| a | b |\n|---|---|");
	assert!(matches!(&example[..], [Block::Paragraph(_), Block::Code { .. }]));
	let plain = blocks("Prose.\n```\n## Heading only");
	assert!(matches!(&plain[..], [Block::Paragraph(_), Block::Code { .. }]));
}

#[test]
fn mermaid_indices_restart_in_quotes() {
	let doc = blocks("```mermaid\na\n```\n> ```mermaid\n> b\n> ```\n\n- ```Mermaid\n  c\n  ```");
	match &doc[..] {
		[Block::Mermaid { index: 0, .. }, Block::Quote(q), Block::List { items, .. }] => {
			assert!(matches!(&q[..], [Block::Mermaid { index: 0, .. }]));
			assert!(
				matches!(&items[0].blocks[..], [Block::Mermaid { index: 1, source, .. }] if source == "c")
			);
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn only_a_mermaid_fence_the_source_ends_inside_is_open() {
	let closed = |src: &str| match &blocks(src)[..] {
		[Block::Mermaid { closed, .. }] => *closed,
		other => panic!("{other:?}"),
	};
	assert!(closed("```mermaid\na\n```"));
	assert!(!closed("```mermaid\na\n``"));
	assert!(!closed("```mermaid\na\n"));
	match &blocks("- ```mermaid\n  a\n  ```\n- ```mermaid\n  b")[..] {
		[Block::List { items, .. }] => assert!(matches!(&items[..], [
			ListItem { blocks: first, .. },
			ListItem { blocks: last, .. },
		] if matches!(&first[..], [Block::Mermaid { closed: true, .. }])
			&& matches!(&last[..], [Block::Mermaid { closed: false, .. }]))),
		other => panic!("{other:?}"),
	}
	// Its container's end closes a fence too.
	match &blocks("> ```mermaid\n> a\n\nafter")[..] {
		[Block::Quote(q), Block::Paragraph(_)] => {
			assert!(matches!(&q[..], [Block::Mermaid { closed: true, .. }]));
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn svg_fences_are_figures_by_their_first_info_word() {
	let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
	let fig = |src: &str| match &blocks(src)[..] {
		[Block::Svg { source, closed }] => Some((source.to_string(), *closed)),
		[Block::Code { .. }] => None,
		other => panic!("{other:?}"),
	};
	assert_eq!(fig(&format!("```svg\n{svg}\n```")), Some((svg.to_owned(), true)));
	assert_eq!(fig(&format!("~~~SVG title=x\n{svg}\n~~~")), Some((svg.to_owned(), true)));
	assert_eq!(fig(&format!("```Svg\t\n{svg}")), Some((svg.to_owned(), false)), "still open");
	assert_eq!(fig(&format!("```svgz\n{svg}\n```")), None);
	assert_eq!(fig(&format!("```xml svg\n{svg}\n```")), None);
	assert_eq!(fig(&format!("    {svg}")), None, "indented code is code");
	// Nested in containers, closed by the container's end.
	match &blocks("> ```svg\n> <svg/>\n\n- ```svg\n  <svg>")[..] {
		[Block::Quote(q), Block::List { items, .. }] => {
			assert!(matches!(&q[..], [Block::Svg { closed: true, .. }]));
			assert!(matches!(
				&items[0].blocks[..],
				[Block::Svg { source, closed: false }] if source == "<svg>"
			));
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn fences_keep_their_first_info_word_as_written_and_whether_they_ended() {
	let fence = |src: &str| match &blocks(src)[..] {
		[Block::Code { lang, text, closed }] => (lang.to_string(), text.to_string(), *closed),
		other => panic!("{other:?}"),
	};
	let obj = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3";
	assert_eq!(fence(&format!("```obj\n{obj}\n```")), ("obj".to_owned(), obj.to_owned(), true));
	assert_eq!(
		fence("~~~PLY binary\nply\nformat ascii 1.0\n~~~"),
		("PLY".to_owned(), "ply\nformat ascii 1.0".to_owned(), true),
		"the language as written"
	);
	assert_eq!(
		fence(&format!("```glTF\n{obj}")),
		("glTF".to_owned(), obj.to_owned(), false),
		"still open"
	);
	assert_eq!(fence("    a\n    b"), (String::new(), "a\nb".to_owned(), true), "indented");
	// Its container's end closes a fence too.
	match &blocks("> ```usda\n> a\n\n- ```stl\n  b")[..] {
		[Block::Quote(q), Block::List { items, .. }] => {
			assert!(matches!(&q[..], [Block::Code { lang: "usda", closed: true, .. }]));
			assert!(matches!(&items[0].blocks[..], [Block::Code { lang: "stl", closed: false, .. }]));
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn skip_title_drops_only_a_leading_h1() {
	let opts = Options { skip_title: true, ..Options::default() };
	assert!(matches!(&parse("# T\n\nx", &opts).blocks[..], [Block::Paragraph(_)]));
	assert_eq!(parse("x\n\n# T", &opts).blocks.len(), 2);
	assert!(matches!(&parse("## T", &opts).blocks[..], [Block::Heading { level: 2, .. }]));
}

#[test]
fn trailing_spaces_keeps_line_end_spaces_as_text() {
	let opts = Options { trailing_spaces: true, ..Options::default() };
	let doc = parse("# T  \n\n## U ## \n\na \nb  \nc \n", &opts);
	match &doc.blocks[..] {
		[
			Block::Heading { content: t, .. },
			Block::Heading { content: u, .. },
			Block::Paragraph(p),
		] => {
			assert_eq!(t, &[text("T  ")]);
			assert_eq!(u, &[text("U")], "a closing sequence stays syntax");
			assert_eq!(p, &[text("a "), Inline::SoftBreak, text("b"), Inline::Break, text("c ")]);
		},
		other => panic!("{other:?}"),
	}
	assert_eq!(inlines("a \nb  \nc "), [
		text("a"),
		Inline::SoftBreak,
		text("b"),
		Inline::Break,
		text("c")
	]);
}

#[test]
fn breaks_makes_every_line_ending_a_hard_break() {
	let opts = Options { breaks: true, ..Options::default() };
	let doc = parse("a \nb  \n*c\nd*\n\ne", &opts);
	match &doc.blocks[..] {
		[Block::Paragraph(p), Block::Paragraph(e)] => {
			assert_eq!(p, &[
				text("a"),
				Inline::Break,
				text("b"),
				Inline::Break,
				Inline::Em(vec![text("c"), Inline::Break, text("d")]),
			]);
			assert_eq!(e, &[text("e")], "a blank line still ends the paragraph");
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn math_off_reads_its_delimiters_as_text() {
	let opts = Options { math: Math::Off, ..Options::default() };
	let shell = "($HOME), a != b; R=$HOME is shared";
	assert!(
		inlines(shell)
			.iter()
			.any(|n| matches!(n, Inline::Math { .. })),
		"math by default"
	);
	let [Block::Paragraph(p)] = &parse(shell, &opts).blocks[..] else {
		panic!("one paragraph")
	};
	assert_eq!(flat(p), shell);
	let [Block::Paragraph(p)] = &parse(r"\(x\) $$y$$", &opts).blocks[..] else {
		panic!("one paragraph")
	};
	assert_eq!(flat(p), "(x) $$y$$", "an escaped paren, then dollars");
	for block in ["$$\nz\n$$", "\\[\nz\n\\]", "\\begin{align}\nz\n\\end{align}"] {
		assert!(
			matches!(&parse(block, &opts).blocks[..], [Block::Paragraph(_)]),
			"{block:?} is a paragraph"
		);
	}
	let table = "| a | b |\n| - | - |\n| $|x|$ |";
	let [Block::Table { rows, .. }] = &parse(table, &opts).blocks[..] else {
		panic!("one table")
	};
	assert_eq!(rows[0][..], [Cell::Inline(vec![text("$")]), Cell::Inline(vec![text("x")])]);
}

#[test]
fn strict_math_reads_shell_as_text_and_tex_apart_from_words_as_math() {
	let opts = Options { math: Math::Strict, ..Options::default() };
	let strict = |src: &str| match &parse(src, &opts).blocks[..] {
		[Block::Paragraph(p)] => flat(p),
		other => panic!("{other:?}"),
	};
	for shell in [
		"($HOME), so a != b; R=$HOME is shared",
		"PATH=$HOME/bin:$PATH",
		"echo \"$A$B\" > ${A}${B}.log",
		"cd $(dirname $0)/$(basename $1)",
		"grep ^a$|^b$ and kill $$ || echo $$",
		"costs $5 and $10",
	] {
		assert_eq!(strict(shell), shell);
	}
	assert_eq!(
		strict(r"let $x$ and ($\sum_i x_i$), the $k$-th of $n$."),
		r"let <math false>x</math> and (<math false>\sum_i x_i</math>), the <math false>k</math>-th of <math false>n</math>."
	);
	assert_eq!(
		strict(r"$\{a\}$ then ${n \choose k}$"),
		r"<math false>\{a\}</math> then <math false>{n \choose k}</math>"
	);
	assert!(
		matches!(&parse("$$ E = mc^2 $$", &opts).blocks[..], [Block::Math { tex }] if tex == " E = mc^2 "),
		"a padded span filling its paragraph"
	);
	assert_eq!(strict("so\n$$ x = y $$\nhere"), "so\n<math true> x = y </math>\nhere");
	assert_eq!(strict("so $$ x $$ here, $$y$$"), "so $$ x $$ here, <math true>y</math>");
}

#[test]
fn double_math_reads_only_closed_double_dollars() {
	let opts = Options { math: Math::Double, ..Options::default() };
	let para = |src: &str| match &parse(src, &opts).blocks[..] {
		[Block::Paragraph(p)] => flat(p),
		other => panic!("{other:?}"),
	};
	assert_eq!(
		para("and fix $$O(n^2)$$ if relevant"),
		"and fix <math true>O(n^2)</math> if relevant"
	);
	assert_eq!(para("echo $foo$$O(n^2)$$"), "echo $foo<math true>O(n^2)</math>");
	for plain in [
		"and fix $O(n^2)$ if relevant",
		"unclosed $$O(n^2)",
		"half closed $$O(n^2)$",
		"escaped \\$$O(n^2)$$",
		"`$$O(n^2)$$`",
	] {
		assert!(!para(plain).contains("<math"), "{plain:?} must stay plain text under Math::Double");
	}
	assert!(
		matches!(&parse("$$\nx^2\n$$", &opts).blocks[..], [Block::Math { tex }] if tex == "x^2")
	);
	for block in ["$$\nx^2", "\\[\nz\n\\]", "\\begin{align}\nz\n\\end{align}"] {
		assert!(
			matches!(&parse(block, &opts).blocks[..], [Block::Paragraph(_)]),
			"{block:?} must stay paragraph under Math::Double"
		);
	}
}

#[test]
fn heading_ids_slug_the_plain_text() {
	match &blocks("## Rate *limiting* for `POST /login` <b>x</b> — ok ##")[..] {
		[Block::Heading { id, .. }] => assert_eq!(id, "rate-limiting-for-post-login-x-ok"),
		other => panic!("{other:?}"),
	}
}

#[test]
fn plain_text_borrows_from_the_source() {
	let borrowed = |nodes: &[Inline<'_>]| {
		nodes.iter().all(|n| match n {
			Inline::Text(t) | Inline::Code { text: t, .. } => matches!(t, Cow::Borrowed(_)),
			_ => true,
		})
	};
	let src = "Line one `code`\r\nline two \\* x\n\n> quoted line\n> and **another**\n\n| a | `b` \
	           |\n|---|---|\n| c | d |";
	for block in blocks(src) {
		match block {
			Block::Paragraph(c) => assert!(borrowed(&c), "{c:?}"),
			Block::Quote(inner) => match &inner[..] {
				[Block::Paragraph(c)] => {
					assert!(borrowed(c), "{c:?}");
					assert!(
						matches!(&c[..], [_, Inline::SoftBreak, _, Inline::Strong(s)] if borrowed(s))
					);
				},
				other => panic!("{other:?}"),
			},
			Block::Table { head, rows, .. } => {
				assert!(head.iter().all(|c| borrowed(c)));
				assert!(
					rows
						.iter()
						.flatten()
						.all(|c| matches!(c, Cell::Inline(c) if borrowed(c)))
				);
			},
			other => panic!("{other:?}"),
		}
	}
	match &blocks("```ts\nlet a;\nlet b;\n```\n\n$$\nx\n\ny\n$$")[..] {
		[
			Block::Code { text: Cow::Borrowed(code), lang: "ts", closed: true },
			Block::Math { tex: Cow::Borrowed(tex) },
		] => {
			assert_eq!(*code, "let a;\nlet b;");
			assert_eq!(*tex, "x\n\ny");
		},
		other => panic!("{other:?}"),
	}
}

/// A compact outline of `blocks`: each block's kind, a callout's kind and
/// title, a group's panes with their titles, a paragraph's text.
fn outline(blocks: &[Block<'_>]) -> String {
	fn panes(out: &mut String, kind: &str, panes: &[Pane<'_>]) {
		out.push_str(kind);
		out.push('[');
		for (i, p) in panes.iter().enumerate() {
			if i > 0 {
				out.push_str(" | ");
			}
			out.push_str(&flat(&p.title));
			out.push(':');
			out.push_str(&outline(&p.blocks));
		}
		out.push(']');
	}
	let mut out = String::new();
	for (i, b) in blocks.iter().enumerate() {
		if i > 0 {
			out.push(' ');
		}
		match b {
			Block::Callout { kind, title, blocks } => {
				let _ = write!(out, "{}({})[{}]", kind.class(), flat(title), outline(blocks));
			},
			Block::Details { summary, blocks } => {
				let _ = write!(out, "details({})[{}]", flat(summary), outline(blocks));
			},
			Block::Tabs(p) => panes(&mut out, "tabs", p),
			Block::Columns(p) => panes(&mut out, "columns", p),
			Block::Cards(p) => panes(&mut out, "cards", p),
			Block::Paragraph(c) => out.push_str(&flat(c)),
			Block::Code { text, .. } => {
				let _ = write!(out, "code({text})");
			},
			Block::List { items, .. } => {
				out.push_str("list[");
				for (k, item) in items.iter().enumerate() {
					if k > 0 {
						out.push_str(" | ");
					}
					out.push_str(&outline(&item.blocks));
				}
				out.push(']');
			},
			Block::Quote(inner) => {
				let _ = write!(out, "quote[{}]", outline(inner));
			},
			other => {
				let _ = write!(out, "{other:?}");
			},
		}
	}
	out
}

#[test]
fn directives_close_flat_or_pandoc_style() {
	let flat_style = ":::tabs\n:::tab A\na\n:::\n:::tab B\nb\n:::\n:::\nafter";
	assert_eq!(outline(&blocks(flat_style)), "tabs[A:a | B:b] after");
	let pandoc = "::::tabs\n:::tab A\na\n:::\n:::tab B\nb\n:::\n::::\nafter";
	assert_eq!(outline(&blocks(pandoc)), "tabs[A:a | B:b] after");
	// `::::` while an inner `:::tab` is open closes both.
	let short = "::::tabs\n:::tab A\na\n:::tab B\nb\n::::\nafter";
	assert_eq!(outline(&blocks(short)), "tabs[A:a tabs[B:b]] after");
	let both = "::::tabs\n:::tab A\na\n::::\nafter";
	assert_eq!(outline(&blocks(both)), "tabs[A:a] after");
	// More colons than any open directive close the innermost.
	assert_eq!(outline(&blocks(":::note\na\n:::::\nb")), "note()[a] b");
	// A closer no directive is open for is text.
	assert_eq!(outline(&blocks("a\n:::\n\n::::")), "a\n::: ::::");
}

#[test]
fn colon_lines_in_code_are_code() {
	assert_eq!(outline(&blocks(":::note\n```\n:::\n```\n:::\nafter")), "note()[code(:::)] after");
	// Four columns in, a line is never a fence.
	assert_eq!(outline(&blocks(":::note\na\n\n    :::\n:::")), "note()[a code(:::)]");
	// An unclosed fence in a directive runs to its end, taking the closer.
	assert_eq!(outline(&blocks(":::note\n```\n:::\n")), "note()[code(:::)]");
}

#[test]
fn unknown_names_stay_text_with_their_closer() {
	assert_eq!(outline(&blocks(":::spoiler\nhidden\n:::")), ":::spoiler\nhidden\n:::");
	assert_eq!(outline(&blocks(":::note:\nx")), ":::note:\nx");
	assert_eq!(outline(&blocks("::note\nx")), "::note\nx");
}

#[test]
fn unclosed_directives_run_to_their_containers_end() {
	assert_eq!(outline(&blocks(":::warning Careful\na\n\nb\n")), "warning(Careful)[a b]");
	assert_eq!(outline(&blocks("> :::tip\n> in\n\nout")), "quote[tip()[in]] out");
	assert_eq!(outline(&blocks("- :::note\n  in\n- next")), "list[note()[in] | next]");
	// A colon-only line continues no paragraph lazily: outside the item, it ends
	// it.
	assert_eq!(
		outline(&blocks("- item\n  :::note\n  text\n:::\nafter")),
		"list[item note()[text]] :::\nafter"
	);
}

#[test]
fn openers_interrupt_paragraphs_and_closers_end_them() {
	assert_eq!(outline(&blocks("para\n:::note\nin\n:::\nout")), "para note()[in] out");
	assert_eq!(
		outline(&blocks(":::note\nline one\nline two\n:::\nout")),
		"note()[line one\nline two] out"
	);
}

#[test]
fn directive_names_aliases_and_titles() {
	let src = ":::info\n:::\n:::HINT Use \
	           *this*\n:::\n:::warn\n:::\n:::danger\n:::\n:::error\n:::\n:::insight\n:::\n::: \
	           important [Read me]\n:::\n:::tip[Bracketed]\n:::\n:::fold\n:::";
	assert_eq!(
		outline(&blocks(src)),
		"note()[] tip(Use <em>this</em>)[] warning()[] caution()[] caution()[] insight()[] \
		 important(Read me)[] tip(Bracketed)[] details()[]"
	);
}

#[test]
fn obsidian_alerts_take_titles_and_aliases() {
	assert_eq!(
		outline(&blocks("> [!warning] Breaking change\n> body")),
		"warning(Breaking change)[body]"
	);
	assert_eq!(outline(&blocks("> [!DANGER]\n> x")), "caution()[x]");
	assert_eq!(outline(&blocks("> [!Insight] Why\n> x")), "insight(Why)[x]");
	// Only callout kinds: folds and groups stay quotes.
	assert_eq!(outline(&blocks("> [!details] x")), "quote[[!details] x]");
	assert_eq!(outline(&blocks("> [!tabs]")), "quote[[!tabs]]");
}

#[test]
fn sibling_tabs_group_without_a_wrapper() {
	let src = ":::tab A\na\n:::\n\n:::tab\nb\n:::\npara\n:::tab C\nc\n:::";
	assert_eq!(outline(&blocks(src)), "tabs[A:a | :b] para tabs[C:c]");
	let cols = ":::column\nl\n:::\n:::column Right\nr\n:::";
	assert_eq!(outline(&blocks(cols)), "columns[:l | Right:r]");
	// Blocks in a group before its first pane lead it, after one join it.
	let lead = "::::tabs\nlead\n:::tab A\na\n:::\ntrail\n::::";
	assert_eq!(outline(&blocks(lead)), "tabs[A:lead a trail]");
	// A group with no panes is its body.
	assert_eq!(outline(&blocks(":::columns\njust text\n:::")), "just text");
}

#[test]
fn inference_pills_except_in_links_and_code() {
	let pill = |nodes: &[Inline<'_>]| {
		nodes
			.iter()
			.filter(|n| matches!(n, Inline::Pill { pill: Pill::Inference, .. }))
			.count()
	};
	assert_eq!(pill(&inlines("A claim [INFERENCE] and [inference].")), 2);
	assert!(
		matches!(&inlines("[Inference]")[..], [Inline::Pill { text, .. }] if text == "[Inference]")
	);
	assert_eq!(pill(&inlines("[INFERENCE](https://x.y)")), 0);
	assert!(matches!(&inlines("[INFERENCE](https://x.y)")[..], [Inline::Link { .. }]));
	assert_eq!(pill(&inlines("[INFERENCE][ref] and [INFERENCE][]")), 0);
	assert_eq!(pill(&inlines("`[INFERENCE]` and \\[INFERENCE]")), 0);
	assert_eq!(pill(&inlines("[INFERENCES] [ INFERENCE]")), 0);
	match &blocks("[INFERENCE]\n\n[inference]: /why")[..] {
		[Block::Paragraph(c)] => assert!(matches!(&c[..], [Inline::Link { .. }])),
		other => panic!("{other:?}"),
	}
	match &blocks("```\n[INFERENCE]\n```")[..] {
		[Block::Code { text, .. }] => assert_eq!(text, "[INFERENCE]"),
		other => panic!("{other:?}"),
	}
}

#[test]
fn inference_notes_hold_their_markup_up_to_their_bracket() {
	for (src, want) in [
		("So [INFERENCE: jobs *agree*].", "So <note>[INFERENCE: jobs <em>agree</em>]</note>."),
		(
			"[inference: per [docs](/d) and a[0]] x",
			"<note>[inference: per <a /d>docs</a> and a[0]]</note> x",
		),
		// Emphasis pairs inside the note or around it, never across its edge.
		("*[INFERENCE: x]* y", "<em><note>[INFERENCE: x]</note></em> y"),
		("*a [INFERENCE: x* y] b", "*a <note>[INFERENCE: x* y]</note> b"),
		// One still open runs to the end of its text, one inside it is text.
		("a [INFERENCE: b **c** d", "a <note>[INFERENCE: b <strong>c</strong> d</note>"),
		("[INFERENCE: a [INFERENCE: b] c] d", "<note>[INFERENCE: a [INFERENCE: b] c]</note> d"),
		// A link takes the tag as its text.
		("[INFERENCE: docs](/d)", "<a /d>INFERENCE: docs</a>"),
		("[INFERENCE:8080]", "[INFERENCE:8080]"),
		("[INFERENCES: x]", "[INFERENCES: x]"),
		("\\[INFERENCE: x]", "[INFERENCE: x]"),
		("`[INFERENCE: x]`", "<code>[INFERENCE: x]</code>"),
	] {
		assert_eq!(render(src), want, "{src}");
	}
}

#[test]
fn chunked_parse_equals_a_whole_parse_across_directives() {
	let src = "intro\n\n:::details Why\nfirst\n\n```\n:::\n```\n\n::::tabs\n:::tab \
	           A\n\na\n:::\n:::tab B\n\nb\n::::\n\nlast in fold\n:::\n\nafter\n";
	let parts = chunks(src);
	assert_eq!(parts.len(), 3, "{parts:?}");
	let opts = Options::default();
	let defs = Definitions::default();
	let chunked: Vec<_> = parts
		.iter()
		.flat_map(|p| parse_with(&src[p.clone()], &opts, &defs).blocks)
		.collect();
	assert_eq!(chunked, blocks(src));
	assert_eq!(
		outline(&chunked),
		"intro details(Why)[first code(:::) tabs[A:a | B:b] last in fold] after"
	);
}

#[test]
fn step_markers_set_the_status_and_leave_the_content() {
	let src = ":::steps\nBefore.\n\n1. ✓ a\n2. ✔ b\n3. [x] c\n4. ✗ d\n5. ✘ e\n6. [!] f\n7. ○ g\n8. \
	           [ ] h\n9. i\n- ✓x\n\nAfter.\n:::";
	let [Block::Steps(parts)] = &blocks(src)[..] else {
		panic!("{:?}", blocks(src));
	};
	use StepStatus::{Done, Failed, Pending};
	// Every list in it is steps; the blocks between draw as written.
	let mut got = Vec::new();
	for part in parts {
		match part {
			StepsPart::Block(b) => got.push(format!("block {}", outline(std::slice::from_ref(b)))),
			StepsPart::Steps(steps) => {
				got.push("list".to_owned());
				got.extend(
					steps
						.iter()
						.map(|s| format!("{:?} {}", s.status, outline(&s.blocks))),
				);
			},
		}
	}
	let want: Vec<String> = ["block Before.".to_owned(), "list".to_owned()]
		.into_iter()
		.chain(
			[
				(Done, "a"),
				(Done, "b"),
				(Done, "c"),
				(Failed, "d"),
				(Failed, "e"),
				(Failed, "f"),
				(Pending, "g"),
				(Pending, "h"),
				(Pending, "i"),
			]
			.map(|(s, t)| format!("{s:?} {t}")),
		)
		// A marker must be followed by whitespace.
		.chain(["list".to_owned(), "Pending ✓x".to_owned(), "block After.".to_owned()])
		.collect();
	assert_eq!(got, want);
	assert!(matches!(&blocks(":::timeline\n- ✓ x\n:::")[..], [Block::Steps(_)]));
}

/// The tiles of `src`, as `(before, value, label, delta)`.
fn tiles(src: &str) -> Vec<(String, String, String, Option<i64>)> {
	match &blocks(src)[..] {
		[Block::Stats { tiles, .. }] => tiles
			.iter()
			.map(|t| {
				let text = |p: &Option<Vec<Inline<'_>>>| p.as_deref().map(flat).unwrap_or_default();
				(text(&t.from), text(&t.value), text(&t.label), t.delta)
			})
			.collect(),
		other => panic!("{other:?}"),
	}
}

#[test]
fn stats_split_at_the_last_dot_and_compute_deltas() {
	let t =
		|a: &str, b: &str, c: &str, d: Option<i64>| (a.to_owned(), b.to_owned(), c.to_owned(), d);
	assert_eq!(tiles(":::stats\n- 40 ms → 2 ms · p50 latency\n- 3 · x · y\n- 682\n:::"), [
		t("40 ms", "2 ms", "p50 latency", Some(-95)),
		t("", "3 · x", "y", None),
		t("", "682", "", None),
	]);
	assert_eq!(
		tiles(
			":::metrics\n- 1.2 GB -> 300 MB · peak\n- 0 → 5 · zero\n- 1000 → 1001 · tiny\n- 8 → 9 · \
			 half\n- 200 → 199 · down half\n- -4 → +2 · signs\n:::"
		),
		[
			// Unit mismatch, before 0, rounds to 0: no delta.
			t("1.2 GB", "300 MB", "peak", None),
			t("0", "5", "zero", None),
			t("1000", "1001", "tiny", None),
			// 12.5 rounds up, -0.5 to 0 (as JavaScript's `Math.round`).
			t("8", "9", "half", Some(13)),
			t("200", "199", "down half", None),
			t("-4", "+2", "signs", Some(-150)),
		]
	);
	// Grouping commas are no number.
	assert_eq!(tiles(":::stats\n- 1,000 → 2,000 · n\n:::")[0].3, None);
}

#[test]
fn trees_nest_their_lists() {
	fn shape(nodes: &[TreeNode<'_>]) -> String {
		nodes
			.iter()
			.map(|n| {
				let label = n.label.as_deref().map(flat).unwrap_or_default();
				let dir = if n.dir { "/" } else { "" };
				let kids = if n.children.is_empty() {
					String::new()
				} else {
					format!("({})", shape(&n.children))
				};
				format!("{label}{dir}{kids}[{}]", outline(&n.blocks))
			})
			.collect::<Vec<_>>()
			.join(" ")
	}
	let src = ":::tree\n- src/\n  - main.rs: entry\n  - parse\n\n    notes\n\n    - block.rs\n- \
	           Cargo.toml\n:::";
	match &blocks(src)[..] {
		[Block::Tree { nodes, .. }] => {
			assert_eq!(
				shape(nodes),
				"src//(main.rs: entry[] parse/(block.rs[])[notes])[] Cargo.toml[]"
			);
		},
		other => panic!("{other:?}"),
	}
}

#[test]
fn cards_group_like_tabs_and_chunk_whole() {
	let src = ":::card A\none\n:::\n\n:::card\ntwo\n:::\n\npara\n\n::::grid\nlead\n:::card \
	           C\nc\n:::\n::::\n";
	assert_eq!(outline(&blocks(src)), "cards[A:one | :two] para cards[C:lead c]");
	let parts = chunks(src);
	let chunked: Vec<_> = parts
		.iter()
		.flat_map(|p| {
			parse_with(&src[p.clone()], &Options::default(), &Definitions::default()).blocks
		})
		.collect();
	assert_eq!(chunked, blocks(src));
	assert_eq!(&src[parts[0].clone()], ":::card A\none\n:::\n\n:::card\ntwo\n:::\n\n");
}

/// The in-app links and chips of paragraph `src`: `(text, href)` of each
/// internal link, `(text, "code")` of each in-app code span.
fn in_app(src: &str) -> Vec<(String, String)> {
	fn walk(nodes: &[Inline<'_>], out: &mut Vec<(String, String)>) {
		for n in nodes {
			match n {
				Inline::Link { content, href, internal: true, .. } => {
					out.push((flat(content), href.to_string()));
				},
				Inline::Code { text, path: true, .. } => {
					out.push((text.to_string(), "code".to_owned()))
				},
				Inline::Link { content, .. } | Inline::Strong(content) | Inline::Em(content) => {
					walk(content, out);
				},
				_ => {},
			}
		}
	}
	let mut out = Vec::new();
	walk(&inlines(src), &mut out);
	out
}

#[test]
fn file_locations_link_in_text_and_code() {
	let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
	assert_eq!(in_app("See src/foo.ts:42, foo.ts:7 and ./a/b.rs:3:7."), [
		pair("src/foo.ts:42", "src/foo.ts#L42"),
		pair("foo.ts:7", "foo.ts#L7"),
		pair("./a/b.rs:3:7", "./a/b.rs#L3C7"),
	]);
	assert_eq!(in_app("(src/foo.ts:42-50) \"x.rs:1–2\" ~/n.md:9!"), [
		pair("src/foo.ts:42-50", "src/foo.ts#L42-L50"),
		pair("x.rs:1–2", "x.rs#L1-L2"),
		pair("~/n.md:9", "~/n.md#L9"),
	]);
	assert_eq!(in_app("`src/foo.ts:42` and `docs/a.md`"), [
		pair("src/foo.ts:42", "code"),
		pair("docs/a.md", "code")
	]);
	// Not locations, or not where they may stand.
	for no in [
		"Makefile:3 localhost:8080 0.0.0.0:3000 foo.ts:0",
		"a=src/a.rs:3 and src/a.rs:3x",
		"[src/a.rs:3](https://x.dev) and <https://x.dev/a.rs:3>",
		"https://x.dev/src/a.rs:3 and www.x.dev/a.rs:3",
		"`see src/a.rs:3` and $a.rs:3$",
	] {
		assert_eq!(in_app(no), [], "{no}");
	}
	match &blocks("```\nsrc/a.rs:3\n```")[..] {
		[Block::Code { .. }] => {},
		other => panic!("{other:?}"),
	}
}

#[test]
fn diff_fences_name_their_file() {
	match &blocks("```diff src/a.rs\n-a\n+b\n```\n\n```patch\n+x\n```")[..] {
		[Block::Diff { path: Some("src/a.rs"), .. }, Block::Diff { path: None, text, .. }] => {
			let files = stencil_markdown::diff_files(None, text);
			assert_eq!(files.len(), 1);
		},
		other => panic!("{other:?}"),
	}
}
