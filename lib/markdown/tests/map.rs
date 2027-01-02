//! Source maps, chunks and definitions: over every oracle fixture (and a
//! corpus of constructs the fixtures lack) the mapped parse equals the plain
//! one, each leaf's runs tile its span and draw exactly the text a view
//! draws for it, caret positions round-trip, and chunked parsing with the
//! document's definitions equals a whole parse.

use std::{fs, path::PathBuf};

use serde_json::Value;
use stencil_markdown::{
	Block, BlockKind, Cell, Definitions, Document, Inline, ListItem, Marks, Options, Pos, RunKind,
	SourceMap, StepsPart, TreeNode, chunk_iter, chunks, definitions, parse, parse_mapped,
	parse_with,
};

/// Constructs worth mapping that the fixtures do not all cover.
const CORPUS: &[&str] = &[
	"# Title #\n\nSome *em*, **strong**, ***both*** and ~~del~~ text.  \nHard\\\nbreaks.\n",
	"***a** b*\n",
	"a\r\nb\r\n\r\n```rs\r\nfn a() {}\r\n```\r\n",
	"lone\rcr\r\r```\rx\ry\r```\r",
	"-\tcode:\n\n\t\tindented\tcode\n\n  ```\n\t  fenced\n  ```\n",
	"> quoted `code\n> span` and *em\n> phasis*\n>\n> - item\n>   more\n",
	"| a | b \\| c |\n|:-|-:|\n| `x|y` | &amp; \\* |\n| high | 1 | extra |\n",
	"[link](http://x.y \"t\") [ref][r] [r] ![img *alt*](a.png) <https://q.r> <a@b.co> www.x.com \
	 [bad](javascript:x)\n\n[r]: /u 'T'\n",
	"Inline $x^2$ and \\(y\\), #1e90ff swatch, <b>html</b> <!-- c --> <br> <span>s</span> \
	 <code>a\\*b</code> &copy; &#x41;\n",
	"$$\nx = 1\n$$\n\n\\begin{align}\na &= b\n\\end{align}\n\n<div>\nraw\n</div>\n\n---\n",
	"Setext\n===\n\nTwo\nlines\n---\n\n* [ ] task\n* [x] done\n  - nested\n\n1. one\n\n2. two\n",
	"> [!NOTE]\n> Callout *body*\n\n```mermaid\ngraph TD\nA-->B\n```\n\n    indented\n\n    more\n",
	":::warning Breaking *change*\nFirst.\n\n```sh\n:::\n```\n\nSecond.\n:::\n\nafter\n",
	":::::tabs\n::::columns\nlead\n\n:::column Inner\nbody\n:::\n::::\n\n:::tab \
	 **Outer**\n:::\n:::::",
	"::::tabs\n:::tab One\n# a\n\nbody\n:::\n:::tab Two\n\n- x\n\n  \
	 y\n::::\n\n:::column\nl\n:::\n\n:::column Right\nr\n:::\n",
	"> [!tip] Obsidian *title*\n> body\n\n:::details\nfolded\n\n:::insight\nnested\n:::\n\nPill \
	 [INFERENCE] here.\n\nNoted [INFERENCE: a *note* with `code`], `[INFERENCE]`, [INFERENCE: \
	 x](/y) and [INFERENCE: *open\n",
	"- item\n  :::note\n  in a list\n\n  still\n  :::\n- next\n\n:::fold Unclosed\ntext\n\nmore\n",
	":::steps\nDone so far:\n\n1. ✓ Reproduced with `bun test`\n2. [!] Suite: *two* failures\n3. [ \
	 ] Benchmark\n   not run\n\nThat's all.\n:::\n",
	":::stats\n- 40 ms → 2 ms · p50 *latency*\n- 1.2 GB -> 300 MB · peak · memory\n- 682 · \
	 tests\n- just a value\n\n  more\n:::\n",
	":::tree\n- src/\n  - main.rs: *entry*\n  - parse/\n    - block.rs\n- Cargo.toml\n\n  \
	 notes\n:::\n\n:::card A\none\n:::\n\n:::card\ntwo\n:::\n",
	"See src/foo.ts:42, `./a/b.rs:3:7` and [x.rs:1](y). Not Makefile:3.\n\n```diff src/a.rs\n@@ -1 \
	 +1 @@\n-a\n+b\n```\n",
	"Text with trailing   \nspaces and `` ` `` ticks, `  padded  `, [a *b* c](</x y>)\n",
	"<!--\n\ncomment with blank lines\n\n-->\n\nafter\n",
	"para\n\n```\norphan fence\n\n# Heading\n\n| a | b |\n|---|---|\n",
	"# Title  \n\nEnds \nsoft\t\nhard  \nlast  \n\n- item \n\n> quote \n\n## Closed ## \n\nSetext \
	 \n===\n",
	// A review's diff: indented fences in its context lines are code, and
	// so are the `- ` lines after them.
	"## Diff\n\n```diff\n@@ -1,8 +1,8 @@\n 1. step\n \n     ```sh\n-    old\n+    new\n     \
	 ```\n\n- removed bullet\n+ added bullet\n```\n\n## Verdict\n\n| a | b |\n|---|---|\n| 1 | 2 \
	 |\n",
	"## Diff\n\n````diff\n ```sh\n-npm i\n+bun i\n ```\n\n- old\n+ new\n````\n\n~~~diff\n- \
	 a\n\n```\n- c\n~~~\n\nafter\n",
	// Fences in list items: on the item's line, closed deeper than their
	// item allows, closed outside their item.
	"- ```\n  - a\n\n  + b\n  ```\n\n```\nx\n\n- y\n```\n\nend\n",
	"1. item\n\n   ```diff\n   - a\n\n   + b\n      ```\n\nafter\n\n- x\n",
	"- a\n  - b\n\n    ```diff\n         ```\n    - c\n\n    + d\n    ```\n\npara\n\n- e\n",
	"1. x\n\n   ```\n   code\n\n   more\n```\n\n- a\n\n  b\n",
	// `<img>` tags: inline, and a block of them that is a paragraph.
	"see <img src='a.png' height=2em> and <img alt=x>\n\n<img src=\"b.png\" width=\"50%\">\n  <IMG \
	 SRC=c.png />\n\n> <img src=d.png\n> alt=\"multi line\">\n",
];

/// Every fixture's source and options.
fn fixtures() -> Vec<(String, String, Options)> {
	let dir = PathBuf::from("tests/fixtures");
	let mut out: Vec<_> = fs::read_dir(dir)
		.expect("fixtures dir")
		.map(|e| e.expect("dir entry").path())
		.filter(|p| p.extension().is_some_and(|e| e == "json"))
		.map(|path| {
			let fx: Value = serde_json::from_str(&fs::read_to_string(&path).expect("read fixture"))
				.expect("fixture JSON");
			let opts = Options {
				skip_title: fx["skipTitle"].as_bool().unwrap_or(false),
				..Options::default()
			};
			let name = path
				.file_stem()
				.and_then(|s| s.to_str())
				.unwrap_or_default()
				.to_owned();
			(name, fx["src"].as_str().expect("src").to_owned(), opts)
		})
		.collect();
	out.sort_by(|a, b| a.0.cmp(&b.0));
	assert!(!out.is_empty(), "no fixtures");
	// The editor's parse too: line-end spaces kept as text.
	let spaces = Options { trailing_spaces: true, ..Options::default() };
	// omp's dialect: every line ending a hard break.
	let breaks = Options { breaks: true, ..Options::default() };
	for (i, src) in CORPUS.iter().enumerate() {
		out.push((format!("corpus-{i}"), (*src).to_owned(), Options::default()));
		out.push((format!("spaces-{i}"), (*src).to_owned(), spaces));
		out.push((format!("breaks-{i}"), (*src).to_owned(), breaks));
	}
	out
}

/// What a view draws for one block of the pre-order walk: the text of a
/// leaf (atoms and markers draw none of their own), `None` for a container.
fn drawn(doc: &Document<'_>) -> Vec<(&'static str, Option<String>)> {
	fn inlines(out: &mut String, nodes: &[Inline<'_>]) {
		for node in nodes {
			match node {
				Inline::Text(t) => out.push_str(t),
				Inline::SoftBreak => out.push(' '),
				Inline::Code { text, .. } => out.push_str(&text.replace('\n', " ")),
				Inline::Link { content, .. }
				| Inline::Strong(content)
				| Inline::Em(content)
				| Inline::Del(content) => inlines(out, content),
				Inline::Note { tag, content, closed, .. } => {
					out.push_str(tag);
					inlines(out, content);
					if *closed {
						out.push(']');
					}
				},
				Inline::Break
				| Inline::Html(_)
				| Inline::Image { .. }
				| Inline::Swatch { .. }
				| Inline::Pill { .. }
				| Inline::Math { .. } => {},
			}
		}
	}
	fn leaf(
		out: &mut Vec<(&'static str, Option<String>)>,
		kind: &'static str,
		nodes: &[Inline<'_>],
	) {
		let mut s = String::new();
		inlines(&mut s, nodes);
		out.push((kind, Some(s)));
	}
	fn blocks(out: &mut Vec<(&'static str, Option<String>)>, list: &[Block<'_>]) {
		for b in list {
			match b {
				Block::Heading { content, .. } => leaf(out, "heading", content),
				Block::Paragraph(content) => leaf(out, "paragraph", content),
				Block::List { items, .. } => {
					out.push(("list", None));
					for ListItem { blocks: body, .. } in items {
						out.push(("item", None));
						blocks(out, body);
					}
				},
				Block::Callout { title, blocks: body, .. }
				| Block::Details { summary: title, blocks: body } => {
					let kind = if matches!(b, Block::Callout { .. }) {
						"callout"
					} else {
						"details"
					};
					out.push((kind, None));
					if !title.is_empty() {
						leaf(out, "title", title);
					}
					blocks(out, body);
				},
				Block::Steps(parts) => {
					out.push(("steps", None));
					for part in parts {
						match part {
							StepsPart::Block(b) => blocks(out, std::slice::from_ref(b)),
							StepsPart::Steps(steps) => {
								out.push(("list", None));
								for step in steps {
									out.push(("item", None));
									blocks(out, &step.blocks);
								}
							},
						}
					}
				},
				Block::Stats { before, tiles, after } => {
					out.push(("stats", None));
					blocks(out, before);
					if !tiles.is_empty() {
						out.push(("list", None));
						for tile in tiles {
							out.push(("item", None));
							for piece in [&tile.from, &tile.value, &tile.label].into_iter().flatten() {
								leaf(out, "title", piece);
							}
							blocks(out, &tile.blocks);
						}
					}
					blocks(out, after);
				},
				Block::Tree { before, nodes, after } => {
					fn tree(out: &mut Vec<(&'static str, Option<String>)>, nodes: &[TreeNode<'_>]) {
						if nodes.is_empty() {
							return;
						}
						out.push(("list", None));
						for node in nodes {
							out.push(("item", None));
							if let Some(label) = &node.label {
								leaf(out, "paragraph", label);
							}
							blocks(out, &node.blocks);
							tree(out, &node.children);
							blocks(out, &node.after);
						}
					}
					out.push(("tree", None));
					blocks(out, before);
					tree(out, nodes);
					blocks(out, after);
				},
				Block::Diff { text, .. } => out.push(("code", Some(text.to_string()))),
				Block::Tabs(panes) | Block::Columns(panes) | Block::Cards(panes) => {
					out.push((
						match b {
							Block::Tabs(_) => "tabs",
							Block::Columns(_) => "columns",
							_ => "cards",
						},
						None,
					));
					for pane in panes {
						out.push(("pane", None));
						if !pane.title.is_empty() {
							leaf(out, "title", &pane.title);
						}
						blocks(out, &pane.blocks);
					}
				},
				Block::Quote(body) => {
					out.push(("quote", None));
					blocks(out, body);
				},
				Block::Table { head, rows, .. } => {
					let mut s = String::new();
					for cell in head {
						inlines(&mut s, cell);
					}
					for row in rows {
						for cell in row {
							match cell {
								Cell::Inline(c) => inlines(&mut s, c),
								Cell::Severity { text, .. } => s.push_str(text),
							}
						}
					}
					out.push(("table", Some(s)));
				},
				Block::Code { text, .. } | Block::Svg { source: text, .. } => {
					out.push(("code", Some(text.to_string())));
				},
				Block::Mermaid { .. } => out.push(("mermaid", Some(String::new()))),
				Block::Math { .. } => out.push(("math", Some(String::new()))),
				Block::Html(_) => out.push(("html", Some(String::new()))),
				Block::Rule => out.push(("rule", Some(String::new()))),
			}
		}
	}
	let mut out = Vec::new();
	blocks(&mut out, &doc.blocks);
	out
}

/// The walk name of a mapped block kind.
const fn kind_name(kind: &BlockKind) -> &'static str {
	match kind {
		BlockKind::Heading { .. } => "heading",
		BlockKind::Paragraph => "paragraph",
		BlockKind::ListItem { .. } => "item",
		BlockKind::Quote => "quote",
		BlockKind::Callout => "callout",
		BlockKind::Details => "details",
		BlockKind::Tabs => "tabs",
		BlockKind::Columns => "columns",
		BlockKind::Cards => "cards",
		BlockKind::Steps => "steps",
		BlockKind::Stats => "stats",
		BlockKind::Tree => "tree",
		BlockKind::Pane => "pane",
		BlockKind::Title => "title",
		BlockKind::Code { .. } => "code",
		BlockKind::Table { .. } => "table",
		BlockKind::Math => "math",
		BlockKind::Mermaid => "mermaid",
		BlockKind::Html => "html",
		BlockKind::Rule => "rule",
		BlockKind::List { .. } => "list",
	}
}

/// Checks every structural invariant of `map` for `src` (see the module
/// docs); returns the first violation.
fn check(src: &str, doc: &Document<'_>, map: &SourceMap) -> Result<(), String> {
	let walk = drawn(doc);
	if walk.len() != map.blocks.len() {
		return Err(format!("{} blocks walked, {} mapped", walk.len(), map.blocks.len()));
	}
	let mut next_run = 0;
	for (i, (block, (name, text))) in map.blocks.iter().zip(&walk).enumerate() {
		if kind_name(&block.kind) != *name {
			return Err(format!("block {i}: mapped {:?}, walked {name}", block.kind));
		}
		if block.span.end as usize > src.len() || block.span.start > block.span.end {
			return Err(format!("block {i}: span {:?} out of range", block.span));
		}
		if block.parent != stencil_markdown::BlockSpan::ROOT {
			let parent = &map.blocks[block.parent as usize];
			if block.parent as usize >= i
				|| parent.kind.is_leaf()
				|| parent.span.start > block.span.start
				|| parent.span.end < block.span.end
				|| parent.runs.start > block.runs.start
				|| parent.runs.end < block.runs.end
			{
				return Err(format!("block {i} is not inside its parent {}", block.parent));
			}
		}
		let Some(text) = text else {
			continue;
		};
		if block.runs.start != next_run {
			return Err(format!("block {i}: runs start at {}, expected {next_run}", block.runs.start));
		}
		next_run = block.runs.end;
		let runs = &map.runs[block.runs.start as usize..block.runs.end as usize];
		let mut at = block.span.start;
		for run in runs {
			if run.src.start != at || run.src.is_empty() {
				return Err(format!("block {i}: run {:?} does not continue at {at}", run.src));
			}
			at = run.src.end;
		}
		if at != block.span.end {
			return Err(format!("block {i}: runs end at {at}, span at {}", block.span.end));
		}
		let visible: String = runs
			.iter()
			.filter(|r| r.is_text())
			.map(|r| r.visible(src))
			.collect();
		if visible != *text {
			return Err(format!("block {i} ({name}): runs draw {visible:?}, view draws {text:?}"));
		}
	}
	if next_run as usize != map.runs.len() {
		return Err("runs outside every leaf".into());
	}
	for pair in &map.pairs {
		let (open, close) = (&map.runs[pair.open as usize], &map.runs[pair.close as usize]);
		if pair.open >= pair.close
			|| open.kind != RunKind::Marker
			|| close.kind != RunKind::Marker
			|| map.leaf_of(pair.open) != map.leaf_of(pair.close)
		{
			return Err(format!("bad pair {pair:?}"));
		}
	}
	if !map.pairs.is_sorted_by_key(|p| p.open) {
		return Err("pairs not sorted".into());
	}
	Ok(())
}

#[test]
fn source_maps_tile_leaves_and_draw_the_rendered_text() {
	let mut failures = Vec::new();
	for (name, src, opts) in fixtures() {
		let (doc, map) = parse_mapped(&src, &opts, &Definitions::default());
		if doc != parse(&src, &opts) {
			failures.push(format!("{name}: mapped parse differs from parse"));
			continue;
		}
		if let Err(e) = check(&src, &doc, &map) {
			failures.push(format!("{name}: {e}"));
		}
	}
	assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Every caret stop of `map`: each stop run's positions.
fn stops(src: &str, map: &SourceMap) -> Vec<Pos> {
	let mut out = Vec::new();
	for (i, run) in map.runs.iter().enumerate() {
		if !run.is_stop() {
			continue;
		}
		let run_index = u32::try_from(i).expect("few runs");
		let block = map.leaf_of(run_index);
		let width = run.width(src);
		let ats: Vec<u32> = match run.kind {
			RunKind::Text(_) => (0..=width)
				.filter(|&a| src.is_char_boundary((run.src.start + a) as usize))
				.collect(),
			RunKind::Break => vec![0],
			_ => vec![0, width],
		};
		out.extend(ats.into_iter().map(|at| Pos { block, run: run_index, at }));
	}
	out
}

#[test]
fn caret_offsets_round_trip_and_snap_right_out_of_hidden_syntax() {
	for (name, src, opts) in fixtures() {
		let (_, map) = parse_mapped(&src, &opts, &Definitions::default());
		let stops = stops(&src, &map);
		let offsets: Vec<u32> = stops.iter().map(|&p| map.offset(p)).collect();
		for (&pos, &offset) in stops.iter().zip(&offsets) {
			let back = map.locate(&src, offset).expect("a stop exists");
			assert_eq!(map.offset(back), offset, "{name}: {pos:?} at {offset} came back as {back:?}");
		}
		let len = u32::try_from(src.len()).expect("small fixture");
		let last = offsets.iter().copied().max();
		for offset in 0..=len {
			let Some(pos) = map.locate(&src, offset) else {
				assert!(stops.is_empty(), "{name}: no stop for {offset}");
				continue;
			};
			let to = map.offset(pos);
			if to < offset {
				assert_eq!(Some(to), last, "{name}: {offset} snapped left to {to}, not the last stop");
				continue;
			}
			assert!(
				!offsets.iter().any(|&o| o > offset && o < to),
				"{name}: {offset} snapped past a visible position to {to}"
			);
			assert_eq!(
				map.locate(&src, to).map(|p| map.offset(p)),
				Some(to),
				"{name}: {to} is stable"
			);
		}
	}
}

#[test]
fn locate_prefers_the_run_on_the_left_and_skips_delimiters() {
	let src = "a **bold** c";
	let (_, map) = parse_mapped(src, &Options::default(), &Definitions::default());
	let text_at = |offset: u32| {
		let pos = map.locate(src, offset).expect("stop");
		let run = &map.runs[pos.run as usize];
		(run.visible(src).into_owned(), run.kind, pos.at)
	};
	let strong = RunKind::Text(Marks::STRONG);
	// Inside the opening `**`: the caret moves on to the bold text.
	assert_eq!(text_at(3), ("bold".into(), strong, 0));
	// At the end of `bold`, before `**`: stays in the bold run.
	assert_eq!(text_at(8), ("bold".into(), strong, 4));
	// Inside the closing `**`: on to the next visible text.
	assert_eq!(text_at(9), (" c".into(), RunKind::Text(Marks::NONE), 0));
	assert_eq!(map.walk(src, 1, 2).map(|p| map.offset(p)), Some(6));
}

#[test]
fn walking_past_the_last_text_run_stops_at_its_end() {
	// Inline HTML after the text: the last run is no text run, and a
	// rendered node can draw more than the text runs left (a click there
	// used to index past the runs).
	let src = "a <b>";
	let (_, map) = parse_mapped(src, &Options::default(), &Definitions::default());
	assert!(!map.runs.last().expect("runs").is_text(), "{:?}", map.runs);
	assert_eq!(map.walk(src, 0, 99).map(|p| map.offset(p)), Some(2));
	assert_eq!(map.walk(src, u32::try_from(map.runs.len()).unwrap(), 0), None);
}

#[test]
fn delimiters_split_per_construct_and_pair_up() {
	let src = "***a** b* `c` [d](e)";
	let (_, map) = parse_mapped(src, &Options::default(), &Definitions::default());
	let text = |run: u32| {
		&src[map.runs[run as usize].src.start as usize..map.runs[run as usize].src.end as usize]
	};
	let pairs: Vec<(&str, &str, Marks)> = map
		.pairs
		.iter()
		.map(|p| (text(p.open), text(p.close), p.mark))
		.collect();
	assert_eq!(pairs, [
		("*", "*", Marks::EM),
		("**", "**", Marks::STRONG),
		("`", "`", Marks::CODE),
		("[", "](e)", Marks::LINK),
	]);
	let a = map
		.runs
		.iter()
		.find(|r| &src[r.src.start as usize..r.src.end as usize] == "a");
	assert_eq!(a.map(|r| r.kind), Some(RunKind::Text(Marks::EM | Marks::STRONG)));
}

/// What a copy of the text drawn from the start of `from` to the end of
/// `to` (its first occurrence from there) takes of `src`.
fn copy<'s>(src: &'s str, from: &str, to: &str) -> &'s str {
	let (_, map) = parse_mapped(src, &Options::default(), &Definitions::default());
	let a = src.find(from).expect("selection start");
	let b = a + src[a..].find(to).expect("selection end") + to.len();
	let offset = |at: usize| u32::try_from(at).expect("short source");
	let range = map.copied(src, offset(a)..offset(b));
	&src[range.start as usize..range.end as usize]
}

#[test]
fn text_before_the_first_pane_keeps_its_copy_and_caret_positions() {
	for pane in ["tab", "column", "card"] {
		let src = format!("# Skip\n\n:::{pane}s\n开头\n\n:::{pane} Title\nbody\n:::\n:::");
		let opts = Options { skip_title: true, ..Options::default() };
		let (doc, map) = parse_mapped(&src, &opts, &Definitions::default());
		check(&src, &doc, &map).expect("map follows drawing order");
		assert_eq!(copy(&src, "开头", "开头"), "开头");
		let at = u32::try_from(src.find('头').expect("lead")).expect("short source");
		assert_eq!(map.locate(&src, at).map(|pos| map.offset(pos)), Some(at));
	}
}

#[test]
fn a_copy_takes_whole_the_constructs_it_cuts() {
	let link = "See [the docs](https://x.io/a \"T\") now.";
	assert_eq!(copy(link, "docs", "now"), "[the docs](https://x.io/a \"T\") now");
	assert_eq!(copy(link, "the docs", "the docs"), "[the docs](https://x.io/a \"T\")");
	// Within the link's text it is that text.
	assert_eq!(copy(link, "he", "do"), "he do");
	let prose = "Use **bold** and `code_span` here.";
	assert_eq!(copy(prose, "ld", "co"), "**bold** and `code_span`");
	assert_eq!(copy(prose, "ode", "spa"), "ode_spa");
}

#[test]
fn a_copy_takes_the_syntax_of_the_blocks_it_starts_or_ends() {
	assert_eq!(copy("## Title\n\nText\n", "Title", "Title"), "## Title");
	assert_eq!(copy("## Title\n\nText\n", "Title", "Te"), "## Title\n\nTe");
	let list = "- one\n- **two** items\n  - nested\n- three\n";
	assert_eq!(copy(list, "one", "nested"), "- one\n- **two** items\n  - nested");
	assert_eq!(copy(list, "ne", "three"), "ne\n- **two** items\n  - nested\n- three");
	// Bold taken whole within the item's text leaves its marker.
	assert_eq!(copy(list, "wo", "ite"), "**two** ite");
}

#[test]
fn a_copy_takes_a_fence_or_table_whole_unless_within_it() {
	let fence = "Run:\n\n```rust\nfn main() {}\nlet x = 1;\n```\n\nDone.\n";
	let whole = "```rust\nfn main() {}\nlet x = 1;\n```";
	assert_eq!(copy(fence, "main", "let x"), "main() {}\nlet x");
	assert_eq!(copy(fence, "fn main", "= 1;"), whole);
	assert_eq!(copy(fence, "Run", "main"), format!("Run:\n\n{whole}"));
	assert_eq!(copy(fence, "x = 1", "Done"), format!("{whole}\n\nDone"));
	let table = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
	assert_eq!(copy(table, "2", "3"), table.trim_end());
	assert_eq!(copy(table, "1", "1"), "1");
}

#[test]
fn chunked_parses_with_definitions_equal_a_whole_parse() {
	/// `doc` with every mermaid index zeroed (chunks number their own).
	fn unnumbered(mut blocks: Vec<Block<'_>>) -> Vec<Block<'_>> {
		fn walk(blocks: &mut [Block<'_>]) {
			for b in blocks {
				match b {
					Block::Mermaid { index, .. } => *index = 0,
					Block::List { items, .. } => items.iter_mut().for_each(|i| walk(&mut i.blocks)),
					Block::Callout { blocks, .. }
					| Block::Details { blocks, .. }
					| Block::Quote(blocks) => walk(blocks),
					Block::Tabs(panes) | Block::Columns(panes) => {
						for p in panes.iter_mut() {
							walk(&mut p.blocks);
						}
					},
					_ => {},
				}
			}
		}
		walk(&mut blocks);
		blocks
	}
	let mut failures = Vec::new();
	for (name, src, opts) in fixtures() {
		let parts = chunks(&src);
		let tiled = parts.first().is_none_or(|p| p.start == 0)
			&& parts
				.array_windows()
				.all(|[a, b]| !a.is_empty() && a.end == b.start)
			&& parts.last().is_none_or(|p| p.end == src.len());
		assert!(tiled, "{name}: chunks do not tile the source: {parts:?}");
		let defs = definitions(&src);
		let mut merged = Definitions::default();
		for part in &parts {
			merged.append(definitions(&src[part.clone()]));
		}
		assert_eq!(defs, merged, "{name}: definitions differ from the chunks' in order");
		let mut chunked = Vec::new();
		for (i, part) in parts.iter().enumerate() {
			let o = Options { skip_title: opts.skip_title && i == 0, ..opts };
			chunked.extend(parse_with(&src[part.clone()], &o, &defs).blocks);
		}
		if unnumbered(chunked) != unnumbered(parse(&src, &opts).blocks) {
			failures.push(format!("{name}: chunked parse differs ({} chunks)", parts.len()));
		}
		for part in &parts {
			let rest: Vec<_> = chunk_iter(&src[part.start..])
				.map(|r| r.start + part.start..r.end + part.start)
				.collect();
			let tail: Vec<_> = parts
				.iter()
				.filter(|p| p.start >= part.start)
				.cloned()
				.collect();
			assert_eq!(rest, tail, "{name}: chunk start {} is not a sync point", part.start);
		}
	}
	assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn chunks_split_at_blank_lines_outside_multiline_blocks() {
	let pieces =
		|src: &str| -> Vec<String> { chunks(src).into_iter().map(|r| src[r].to_owned()).collect() };
	assert_eq!(pieces("# T\n\npara one\nstill\n\n```rs\nfn a() {\n\n}\n```\n\ntail\n"), [
		"# T\n\n",
		"para one\nstill\n\n",
		"```rs\nfn a() {\n\n}\n```\n\n",
		"tail\n"
	]);
	assert_eq!(pieces("para\n\nnext"), ["para\n\nnext"]);
	assert_eq!(pieces("para\n\nnext\n"), ["para\n\n", "next\n"]);
	assert_eq!(pieces("- a\n\n- b\n  more\n\n  cont\n\n1. x\n\nafter\n"), [
		"- a\n\n- b\n  more\n\n  cont\n\n1. x\n\n",
		"after\n"
	]);
	assert_eq!(
		pieces("$$\na\n\nb\n$$\n\n| a | b |\n| - | - |\n| 1 | 2 |\n\n    code\n\n    more\n\nend\n"),
		[
			"$$\na\n\nb\n$$\n\n",
			"| a | b |\n| - | - |\n| 1 | 2 |\n\n",
			"    code\n\n    more\n\n",
			"end\n"
		]
	);
	assert_eq!(pieces("<!--\n\nc\n\n-->\n\nafter\n"), ["<!--\n\nc\n\n-->\n\n", "after\n"]);
	// A directive holding blank lines is one chunk, a fenced colon line in it no
	// closer; an unclosed one runs to the end.
	assert_eq!(pieces(":::note\na\n\n```\n:::\n```\n\nb\n:::\n\nafter\n"), [
		":::note\na\n\n```\n:::\n```\n\nb\n:::\n\n",
		"after\n"
	]);
	assert_eq!(pieces("::::tabs\n:::tab A\n\nx\n::::\n\nafter\n"), [
		"::::tabs\n:::tab A\n\nx\n::::\n\n",
		"after\n"
	]);
	assert_eq!(pieces(":::tip\na\n\nb\n"), [":::tip\na\n\nb\n"]);
	// An unknown name opens nothing.
	assert_eq!(pieces(":::spoiler\n\nb\n"), [":::spoiler\n\n", "b\n"]);
	// A definition no longer keeps the document in one chunk.
	assert_eq!(pieces("see [x]\n\n[x]: https://example.com\n"), [
		"see [x]\n\n",
		"[x]: https://example.com\n"
	]);
}

#[test]
fn a_line_leaving_a_list_item_closes_its_fence() {
	let pieces =
		|src: &str| -> Vec<String> { chunks(src).into_iter().map(|r| src[r].to_owned()).collect() };
	// `b` leaves the item and its fence; the second fence opens at the top
	// level and runs to the end: no chunk starts after it.
	let src = "1. x\n   ```ts\n   a\nb\n   ```\n\n| t |\n| - |\n\n# h\n";
	assert_eq!(pieces(src), [src]);
	let opts = Options::default();
	let whole = parse(src, &opts).blocks;
	assert!(matches!(whole.last(), Some(Block::Code { .. })), "{whole:?}");
	// The fence of an item the next item follows is closed there.
	assert_eq!(pieces("- a\n  ```\n  code\n- b\n\nafter\n"), [
		"- a\n  ```\n  code\n- b\n\n",
		"after\n"
	]);
}

#[test]
fn a_fence_indented_less_than_its_list_stays_whole_across_blank_lines() {
	// Too shallow for any open item, the fence is the document's own.
	for src in ["- item\n ~~~sh\none\n\ntwo\n", "1. x\n  ~~~sh\none\n\ntwo\n~~~\n"] {
		assert_eq!(chunks(src).len(), 1, "{src:?}");
		let blocks = parse(src, &Options::default()).blocks;
		assert!(matches!(blocks[..], [Block::List { .. }, Block::Code { .. }]), "{blocks:?}");
	}
	// Deep enough for the outer item: a line leaving that item ends it.
	let src = "- a\n  - b\n  ~~~\n  code\nout\n\nafter\n";
	assert_eq!(chunks(src), [0..src.len() - 6, src.len() - 6..src.len()]);
}

#[test]
fn reply_chunks_resume_after_svg_without_retracting_settled_paragraphs() {
	let svg = "```svg\n<svg>\n<!-- </svg> -->\n<svg/>\n<text><![CDATA[</svg>]]></text>\n</svg>\n\n";
	let reply = format!("{svg}Between\n\n{svg}After\n\n```\nplain\n```\n");
	let opts = Options { recover_svg: true, ..Options::default() };
	let parts: Vec<_> = opts.chunk_iter(&reply).collect();
	assert_eq!(parts.iter().map(|r| &reply[r.clone()]).collect::<Vec<_>>(), [
		svg,
		"Between\n\n",
		svg,
		"After\n\n```\nplain\n```\n",
	]);
	let closed = reply.replace("</svg>\n\n", "</svg>\n```\n\n");
	assert_eq!(parse(&reply, &opts), parse(&closed, &Options::default()));
	for tail in [
		"\nAfter",
		"\n\nAfter",
		"\r\n\r\nAfter\r\n",
		"\n[more]: /next\n\n[more]",
		"\n\n    ~~~",
		"\n\n< 5 ms",
	] {
		let src = format!("~~~SVG title=x\n<svg/>{tail}");
		let valid = format!("~~~SVG title=x\n<svg/>\n~~~{tail}");
		assert_eq!(parse(&src, &opts), parse(&valid, &Options::default()));
		assert_eq!(opts.definitions(&src), definitions(&valid));
		assert_eq!(opts.chunk_iter(&src).count(), chunks(&valid).len());
	}
	let valid = "```svg\n<svg/>\n\n<!--\n```txt\n-->\n  ````\n\nAfter\n";
	let siblings = "```svg\n<svg><circle r=\"1\"/></svg>\n<svg><rect/></svg>\n```\n\nAfter\n";
	for src in [reply.as_str(), valid, siblings] {
		let whole = opts.chunk_iter(src).collect::<Vec<_>>();
		for end in 0..=src.len() {
			let prefix = opts.chunk_iter(&src[..end]).collect::<Vec<_>>();
			let settled = prefix.len().saturating_sub(1);
			assert_eq!(prefix[..settled], whole[..settled], "prefix {end}");
		}
	}
	for src in [
		valid,
		siblings,
		"```svg\n<svg/>\n\n  <svg/>\n```\n\nAfter\n",
		"```xml\n<svg/>\n\nAfter\n",
		"```svg\n<svg>\n<svg></svg>\n\nStill drawing\n",
		"~~~SVG title=x\r\n<svg/>\r\n\r\n~~~\r\n\r\nAfter\r\n",
	] {
		assert_eq!(opts.chunk_iter(src).collect::<Vec<_>>(), chunks(src));
		assert_eq!(parse(src, &opts), parse(src, &Options::default()));
	}
}

#[test]
fn a_streaming_xml_epilogue_stays_inside_the_svg_fence() {
	let opts = Options { recover_svg: true, ..Options::default() };
	for xml in ["\t<!-- note -->", "\t<?pi?>"] {
		let src = format!("```svg\n<svg/>\n\n{xml}\n```");
		for end in 0..=src.len() {
			let prefix = &src[..end];
			assert_eq!(opts.chunk_iter(prefix).eager().count(), usize::from(end > 0), "{prefix:?}");
		}
		assert_eq!(parse(&src, &opts), parse(&src, &Options::default()));
	}
}

#[test]
fn appending_changes_only_the_last_chunk() {
	let full = "# Title\n\nSome *prose* here.\n\n- one\n\n- two\n  cont\n\n```py\nx = 1\n\ny = \
	            2\n```\n\n1. a\n\n2) b\n\nDone.\n";
	let whole = chunks(full);
	for end in (0..=full.len()).filter(|&i| full.is_char_boundary(i)) {
		let part = chunks(&full[..end]);
		let settled = part.len().saturating_sub(1);
		assert!(part.len() <= whole.len(), "prefix {end}");
		assert_eq!(part[..settled], whole[..settled], "prefix {end}");
	}
}

#[test]
fn an_eager_split_reads_an_unfinished_paragraph_as_its_own_chunk() {
	let src = "Still writing.\n\nStill writ";
	let pieces = |eager: bool| -> Vec<&str> {
		let iter = chunk_iter(src);
		let iter = if eager { iter.eager() } else { iter };
		iter.map(|r| &src[r]).collect()
	};
	assert_eq!(pieces(false), ["Still writing.\n\nStill writ"]);
	assert_eq!(pieces(true), ["Still writing.\n\n", "Still writ"]);
}

#[test]
fn chunk_parses_resolve_references_defined_in_other_chunks() {
	let src = "see [x] and [y]\n\n[x]: /first\n\n[x]: /second\n[y]: /why 'T'\n";
	let defs = definitions(src);
	assert_eq!(defs.len(), 2);
	let first = chunks(src)[0].clone();
	let doc = parse_with(&src[first.clone()], &Options::default(), &defs);
	let Block::Paragraph(content) = &doc.blocks[0] else {
		panic!("paragraph expected");
	};
	let hrefs: Vec<_> = content
		.iter()
		.filter_map(|n| match n {
			Inline::Link { href, title, .. } => {
				Some((href.to_string(), title.as_deref().map(str::to_owned)))
			},
			_ => None,
		})
		.collect();
	assert_eq!(hrefs, [("/first".to_owned(), None), ("/why".to_owned(), Some("T".to_owned()))]);
	let alone = parse(&src[first], &Options::default());
	assert!(
		matches!(&alone.blocks[0], Block::Paragraph(c) if c.iter().all(|n| !matches!(n, Inline::Link { .. }))),
		"without the document's definitions the chunk has no links"
	);
}
