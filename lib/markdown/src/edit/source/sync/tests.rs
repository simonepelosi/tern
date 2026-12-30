use std::{fmt::Write as _, fs, ops::Range, path::PathBuf};

use super::{Reach, Source, TextEdit};
use crate::edit::{
	model::{Attrs, Fragment, Mark, MarkSet, MarkType, Node, NodeType},
	source::{parse, write},
	transform::{Mappable, MarkRemoval, Step, Transform, can_split, find_wrapping, lift_target},
};

/// A small deterministic random generator (xorshift).
struct Rng(u64);

impl Rng {
	fn next(&mut self) -> u64 {
		let mut x = self.0;
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		self.0 = x;
		x
	}

	fn below(&mut self, n: usize) -> usize {
		if n == 0 {
			0
		} else {
			(self.next() % n as u64) as usize
		}
	}

	fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
		&items[self.below(items.len())]
	}
}

/// The fixture sources (one per distinct `src`).
fn fixtures() -> Vec<(String, String)> {
	let dir = PathBuf::from("tests/fixtures");
	let mut names: Vec<PathBuf> = fs::read_dir(&dir)
		.expect("fixtures dir")
		.map(|e| e.expect("fixture entry").path())
		.collect();
	names.sort();
	let mut out: Vec<(String, String)> = Vec::new();
	for path in names {
		let text = fs::read_to_string(&path).expect("fixture");
		let v: serde_json::Value = serde_json::from_str(&text).expect("fixture json");
		let src = v["src"].as_str().expect("fixture src").to_owned();
		if !out.iter().any(|(_, s)| *s == src) {
			let name = path
				.file_name()
				.map_or_default(|n| n.to_string_lossy().into_owned());
			out.push((name, src));
		}
	}
	out
}

/// One of every construct the editor reads, `k` varying the text.
fn section(k: usize) -> String {
	let kinds = ["NOTE", "TIP", "IMPORTANT", "WARNING", "CAUTION"];
	let kind = kinds[k % kinds.len()];
	format!(
		"# Section {k}\n\nSome *emphasis*, **strong {k}**, `code`, ~~gone~~ and a [link](https://x.dev/{k}) \
		 in a paragraph\nthat wraps onto a second line.\\\nAfter a hard break.\n\nSetext {k}\n===\n\n\
		 - item one\n- [ ] task two\n  - [x] nested done\n  - nested plain\n- item three\n\n\
		 1. first\n2. second\n\n> A quote with *marks*\n> on two lines\n\n> [!{kind}]\n> Callout {k} body\n\n\
		 ```rust\nfn main() {{\n    println!(\"{k}\");\n}}\n```\n\n```mermaid\ngraph TD\n  A --> B\n```\n\n\
		 | Left | Right |\n| :--- | ---: |\n| a {k} | **b** |\n| c | `d` |\n\n$$\nx^{k} + y\n$$\n\n\n\n\
		 Paragraph after an empty one.\n\n---\n\n> quoted\n>\n>\n>\n> after an empty quoted line\n\n\
		 - a\n\n  \n\n- b\n\n<div>\nhtml {k}\n</div>\n\n"
	)
}

/// A generated document: front matter, then `n` sections.
fn corpus(n: usize) -> String {
	let mut out = String::from("---\ntitle: Corpus\ntags: [a, b]\n---\n\n");
	for k in 0..n {
		out.push_str(&section(k));
	}
	out
}

/// Every document the properties run over.
fn documents() -> Vec<(String, String)> {
	let mut docs = fixtures();
	docs.push(("corpus".to_owned(), corpus(3)));
	docs.push(("no final eol".to_owned(), section(0).trim_end().to_owned()));
	docs.push(("leading gap".to_owned(), "\n\n\n# a\n\nb\n\n\n".to_owned()));
	docs.push(("crlf".to_owned(), section(1).replace('\n', "\r\n")));
	docs.push(("defs".to_owned(), "See [x][ref] here.\n\n[ref]: https://a.dev\n\n# T\n".to_owned()));
	docs.push((
		"img tags".to_owned(),
		"Look <img src=\"a.png\" width=\"50%\"> here\nand <img src='b.png' height=40px>.\n\n<img \
		 src=\"c.png\">\n  <img src=d.png alt=\"D &amp; E\">\n\n- see <img src=e.png>\n\n  <img \
		 src=f.png>\n"
			.to_owned(),
	));
	docs
}

/// `src` with `edits` (ascending ranges of `src`) applied.
fn apply(src: &str, edits: &[TextEdit]) -> String {
	let mut out = src.to_owned();
	for e in edits.iter().rev() {
		out.replace_range(e.range.clone(), &e.text);
	}
	out
}

/// Whether `a` and `b` have the same structure and sources throughout.
fn same_sources(a: &Node, b: &Node) -> bool {
	a == b
		&& a.source() == b.source()
		&& a
			.content()
			.iter()
			.zip(b.content().iter())
			.all(|(x, y)| same_sources(x, y))
}

/// The first top-level child where `a` and `b` differ, sources included.
fn first_diff_sources(a: &Node, b: &Node) -> String {
	let n = a.child_count().max(b.child_count());
	(0..n)
		.find(|&i| match (a.content().maybe_child(i), b.content().maybe_child(i)) {
			(Some(x), Some(y)) => !same_sources(x, y),
			_ => true,
		})
		.map_or_default(|i| {
			let show = |n: Option<&Node>| n.map(|n| format!("{n:?} source {:?}", n.source()));
			format!(
				"child {i}:\n  tree  {:?}\n  parse {:?}",
				show(a.content().maybe_child(i)),
				show(b.content().maybe_child(i))
			)
		})
}

/// The first top-level child where `a` and `b` differ.
fn first_diff(a: &Node, b: &Node) -> String {
	let n = a.child_count().max(b.child_count());
	(0..n)
		.find(|&i| a.content().maybe_child(i) != b.content().maybe_child(i))
		.map_or_default(|i| {
			format!(
				"child {i}:\n  tree  {:?}\n  parse {:?}",
				a.content().maybe_child(i),
				b.content().maybe_child(i)
			)
		})
}

/// The source's blocks as (span, what else the index knows of them).
fn layout(source: &Source) -> Vec<(Range<usize>, (bool, Reach, Reach))> {
	(0..source.index.len())
		.map(|i| {
			let e = &source.index.entries[i];
			(source.span(i), (e.sync, e.lead_holds, e.span_holds))
		})
		.collect()
}

/// Every caret position of `doc`: the char boundaries of its textblocks'
/// inline content.
fn carets(doc: &Node) -> Vec<usize> {
	let mut out = Vec::new();
	doc.descendants(&mut |node, pos, _, _| {
		if !node.is_textblock() {
			return true;
		}
		let start = pos + 1;
		out.push(start);
		for (kid, at, _) in node.content().iter_offsets() {
			if let Some(t) = kid.text() {
				for (b, _) in t.char_indices().skip(1) {
					out.push(start + at + b);
				}
			}
			out.push(start + at + kid.node_size());
		}
		false
	});
	out.dedup();
	out
}

/// Checks the index of `source` against a fresh read of `src`: the same
/// blocks, flags and starts; a written block's span may end before or
/// after whitespace the parser's ends after or before (the space of an
/// empty `- ` item, the empty last line of code a list item closes).
#[track_caller]
fn same_index(source: &Source, src: &str, what: &str) {
	let (_, fresh) = Source::open(src);
	let (mine, theirs) = (layout(source), layout(&fresh));
	let same = mine.len() == theirs.len()
		&& source.len() == src.len()
		&& source.lone_cr == fresh.lone_cr
		&& source.style.final_eol == fresh.style.final_eol
		&& source.orphans == fresh.orphans
		&& source.index.tail_holds == fresh.index.tail_holds
		&& mine.iter().zip(&theirs).all(|((m, mf), (t, tf))| {
			mf == tf
				&& m.start == t.start
				&& src[m.end.min(t.end)..m.end.max(t.end)]
					.bytes()
					.all(|b| b.is_ascii_whitespace())
		});
	assert!(same, "{what}: index of {src:?}\n  mine  {mine:?}\n  fresh {theirs:?}");
}

/// Applies a transaction built by `f` to `doc` (described by `source` and
/// `src`): checks its edits and returns the new text and document.
#[track_caller]
fn transact(
	source: &mut Source,
	doc: &Node,
	src: &str,
	f: impl FnOnce(&mut Transform) -> bool,
	what: &str,
) -> Option<(String, Node, Vec<TextEdit>)> {
	let mut tr = Transform::new(doc.clone());
	if !f(&mut tr) || !tr.doc_changed() {
		return None;
	}
	let after = tr.doc().clone();
	let before_spans: Vec<Range<usize>> = (0..source.index.len()).map(|i| source.span(i)).collect();
	let edits = source.write_tr(doc, &after, tr.mapping(), src);
	for [a, b] in edits.array_windows() {
		assert!(a.range.end <= b.range.start, "{what}: edits ascend: {edits:?}");
	}
	let new_src = apply(src, &edits);
	let reread = parse(&new_src).doc;
	// What the tree reads back as, or what the whole-document writer makes
	// of it where Markdown cannot say it (the writer's limits).
	let whole = parse(&write(&after, source.style())).doc;
	assert!(
		reread == after || whole != after,
		"{what}: {edits:?}\nold {src:?}\nnew {new_src:?}\n{}",
		first_diff(&after, &reread)
	);
	// Untouched blocks keep their bytes (but a list a list like it now
	// precedes, which takes the other marker).
	let joins = |j: usize| {
		let kids: Vec<&Node> = after.content().iter().collect();
		let prev = kids[..j]
			.iter()
			.rev()
			.find(|n| !(n.kind() == NodeType::Paragraph && n.child_count() == 0));
		prev.is_some_and(|p| {
			p.kind() == kids[j].kind()
				&& matches!(p.kind(), NodeType::BulletList | NodeType::OrderedList)
		})
	};
	for (i, old) in doc.content().iter().enumerate() {
		if let Some(j) = after.content().iter().position(|n| n.ptr_eq(old))
			&& !joins(j)
			&& super::stands(after.content(), j)
		{
			let span = source.span(j);
			assert_eq!(
				&new_src[span],
				&src[before_spans[i].clone()],
				"{what}: untouched block {i} moved or changed"
			);
		}
	}
	if reread == after {
		same_index(source, &new_src, &format!("{what} {edits:?} from {src:?}"));
	}
	Some((new_src, after, edits))
}

/// A random transaction on `doc` (positions from its carets).
fn random_tr(rng: &mut Rng, tr: &mut Transform) -> bool {
	let doc = tr.doc().clone();
	let cs = carets(&doc);
	if cs.is_empty() {
		return false;
	}
	let pos = *rng.pick(&cs);
	let other = *rng.pick(&cs);
	let (from, to) = (pos.min(other), pos.max(other));
	let rp = doc.resolve(pos);
	let same_block = |a: usize, b: usize| {
		doc.resolve(a).start(doc.resolve(a).depth()) == doc.resolve(b).start(doc.resolve(b).depth())
	};
	match rng.below(12) {
		0 | 1 => {
			let text = *rng.pick(&["x", "ab ", "é", "*", "# ", "[", "|", "\n", "- "]);
			let marks = if rp.parent().kind() == NodeType::CodeBlock
				|| rp.parent().kind() == NodeType::FrontMatter
			{
				MarkSet::none()
			} else {
				rp.marks()
			};
			tr.insert(pos, Fragment::from_node(Node::text_node(text, marks)))
				.is_ok()
		},
		2 => {
			let end = (pos + 1 + rng.below(4)).min(rp.end(rp.depth()));
			let end = cs
				.iter()
				.copied()
				.filter(|&c| c <= end && c > pos)
				.max()
				.unwrap_or(pos);
			end > pos && tr.delete(pos, end).is_ok()
		},
		3 => {
			if !same_block(from, to) || rp.parent().kind() == NodeType::CodeBlock {
				return false;
			}
			let mark = match rng.below(4) {
				0 => Mark::new(MarkType::Strong),
				1 => Mark::new(MarkType::Em),
				2 => Mark::new(MarkType::Code),
				_ => Mark::link("https://e.dev", None),
			};
			to > from && tr.add_mark(from, to, mark).is_ok()
		},
		4 => to > from && tr.remove_mark(from, to, MarkRemoval::All).is_ok(),
		5 => {
			let depth = 1 + usize::from(rp.depth() > 1 && rng.below(2) == 0);
			can_split(&doc, pos, depth, None) && tr.split(pos, depth, None).is_ok()
		},
		6 => to > from && tr.delete(from, to).is_ok(),
		7 => {
			let Some(range) = rp.block_range(&doc.resolve(other.max(pos)), None) else {
				return false;
			};
			let kind = *rng.pick(&[NodeType::BulletList, NodeType::OrderedList, NodeType::Blockquote]);
			match find_wrapping(&range, kind, None, None) {
				Some(w) => tr.wrap(&range, &w).is_ok(),
				None => false,
			}
		},
		8 => {
			let (kind, attrs) = rng
				.pick(&[
					(NodeType::Heading, Some(Attrs::Heading { level: 2, setext: false })),
					(NodeType::Heading, Some(Attrs::Heading { level: 1, setext: false })),
					(NodeType::Paragraph, None),
				])
				.clone();
			tr.set_block_type(pos, pos, kind, attrs).is_ok()
		},
		9 => {
			let Some(range) = rp.block_range(&rp, None) else {
				return false;
			};
			match lift_target(&range) {
				Some(t) => tr.lift(&range, t).is_ok(),
				None => false,
			}
		},
		10 => {
			// Every one of a letter, across blocks.
			let letter = *rng.pick(&["a", "e", "o", "1"]);
			let with = *rng.pick(&["", "x", "*", "- ", "#"]);
			let mut changes = Vec::new();
			doc.descendants(&mut |node, pos, _, _| {
				let found = node
					.text()
					.into_iter()
					.flat_map(|t| t.match_indices(letter));
				changes.extend(found.map(|(at, _)| (pos + at..pos + at + 1, with.into())));
				true
			});
			tr.replace_text(&changes) > 0
		},
		_ => {
			// An empty paragraph or a whole block, at the top level.
			let top = doc.content();
			let i = rng.below(top.child_count() + 1);
			let at = top.offset(i);
			if rng.below(2) == 0 || i == top.child_count() || top.child_count() == 1 {
				let empty = NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none());
				tr.insert(at, Fragment::from_node(empty)).is_ok()
			} else {
				tr.delete(at, top.offset(i + 1)).is_ok()
			}
		},
	}
}

#[test]
fn random_transactions_write_back_locally() {
	let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
	for (name, text) in documents() {
		for round in 0..12 {
			let (mut doc, mut source) = Source::open(&text);
			let mut src = text.clone();
			for step in 0..8 {
				let what = format!("{name} round {round} step {step}");
				let mut seed = Rng(rng.next() | 1);
				if let Some((new_src, after, _)) =
					transact(&mut source, &doc, &src, |tr| random_tr(&mut seed, tr), &what)
				{
					if parse(&new_src).doc == after {
						doc = after;
					} else {
						// The writer cannot express this tree: reload.
						(doc, source) = Source::open(&new_src);
					}
					src = new_src;
				}
			}
		}
	}
}

/// A random text edit of `src`: a range on char boundaries (inside `\r\n`
/// too, leaving lone `\r`s) and its new text.
fn random_edit(rng: &mut Rng, src: &str) -> (Range<usize>, String) {
	let bounds: Vec<usize> = src
		.char_indices()
		.map(|(i, _)| i)
		.chain([src.len()])
		.collect();
	let from = *rng.pick(&bounds);
	let to = bounds
		.iter()
		.copied()
		.filter(|&b| b >= from && b <= from + rng.below(6))
		.max()
		.unwrap_or(from);
	let text = *rng.pick(&[
		"",
		"x",
		"\n",
		"\n\n",
		"# ",
		"- ",
		"> ",
		"```",
		"```\n",
		"|",
		"*",
		"[",
		"]",
		": ",
		"$$\n",
		"<div>\n",
		"---\n",
		" ",
		"é",
		"1. ",
		"[ ] ",
		"> [!TIP]\n",
		"\\",
		"\n\n\n",
	]);
	(from..to, text.to_owned())
}

/// Reads one text edit into `doc`: checks the result against a fresh parse.
#[track_caller]
fn read(
	source: &mut Source,
	doc: &Node,
	src: &str,
	range: Range<usize>,
	text: &str,
	what: &str,
) -> (String, Node) {
	let mut new_src = src.to_owned();
	new_src.replace_range(range.clone(), text);
	let mut tr = Transform::new(doc.clone());
	assert!(
		source
			.read_edits(&mut tr, &[(range, text.len())], &new_src)
			.is_none(),
		"{what}"
	);
	let fresh = parse(&new_src).doc;
	assert!(
		same_sources(tr.doc(), &fresh),
		"{what}: read {new_src:?}\n  steps {:?}\n{}",
		tr.steps(),
		first_diff_sources(tr.doc(), &fresh)
	);
	same_index(source, &new_src, what);
	(new_src, tr.doc().clone())
}

#[test]
fn random_text_edits_read_back_as_a_whole_parse() {
	let mut rng = Rng(0x2545_f491_4f6c_dd1d);
	for (name, text) in documents() {
		let (mut doc, mut source) = Source::open(&text);
		let mut src = text;
		for step in 0..120 {
			let (range, new) = random_edit(&mut rng, &src);
			let what = format!(
				"{name} step {step}: {range:?} → {new:?} (was {:?})",
				&src[src.floor_char_boundary(range.start.saturating_sub(40))
					..src.ceil_char_boundary(range.end + 40)]
			);
			(src, doc) = read(&mut source, &doc, &src, range, &new, &what);
		}
	}
}

#[test]
fn text_edits_read_back_after_transactions() {
	let mut rng = Rng(0x0123_4567_89ab_cdef);
	for (name, text) in documents() {
		let (mut doc, mut source) = Source::open(&text);
		let mut src = text;
		for step in 0..30 {
			let what = format!("{name} step {step}");
			if step % 2 == 0 {
				let mut seed = Rng(rng.next() | 1);
				if let Some((new_src, after, _)) =
					transact(&mut source, &doc, &src, |tr| random_tr(&mut seed, tr), &what)
				{
					if parse(&new_src).doc == after {
						doc = after;
					} else {
						(doc, source) = Source::open(&new_src);
					}
					src = new_src;
				}
			} else {
				let (range, new) = random_edit(&mut rng, &src);
				let what = format!("{what}: {range:?} → {new:?} (was {:?})", &src[range.clone()]);
				// The tree may hold blocks without sources: compare structure.
				let mut new_src = src.clone();
				new_src.replace_range(range.clone(), &new);
				let mut tr = Transform::new(doc);
				assert!(
					source
						.read_edits(&mut tr, &[(range, new.len())], &new_src)
						.is_none(),
					"{what}"
				);
				doc = tr.doc().clone();
				let fresh = parse(&new_src).doc;
				assert!(doc == fresh, "{what}: read {new_src:?}\n{}", first_diff(&doc, &fresh));
				same_index(&source, &new_src, &what);
				src = new_src;
			}
		}
	}
}

/// Checks the caret round trip over every caret of `doc`.
#[track_caller]
fn round_trips(source: &Source, doc: &Node, src: &str, what: &str) {
	let mut last = 0;
	for p in carets(doc) {
		let off = source.offset_of(doc, p);
		assert!(off <= src.len(), "{what}: offset {off} of {p} past the end");
		assert!(src.is_char_boundary(off), "{what}: offset {off} of {p} inside a char");
		let rp = doc.resolve(p);
		if off == last
			&& rp.parent().content().size() == 0
			&& matches!(rp.parent().kind(), NodeType::TableCell | NodeType::TableHeader)
		{
			// Cells a row lacks share the row's end.
			continue;
		}
		let back = source.pos_of(doc, off);
		assert_eq!(
			back,
			p,
			"{what}: {p} → {off} ({:?}) → {back}",
			&src[off..(off + 12).min(src.len())]
		);
		assert!(off >= last, "{what}: offsets ascend ({p} → {off} < {last})");
		last = off;
	}
}

#[test]
fn carets_round_trip_through_offsets() {
	for (name, text) in documents() {
		let (doc, source) = Source::open(&text);
		round_trips(&source, &doc, &text, &name);
	}
}

#[test]
fn carets_round_trip_in_written_blocks() {
	let mut src = section(0);
	let (mut doc, mut source) = Source::open(&src);
	for text in ["Section 0", "Some ", "item one", "A quote"] {
		let at = src.find(text).expect("fixture text");
		let pos = source.pos_of(&doc, at + 1);
		let (new_src, after, _) = transact(
			&mut source,
			&doc,
			&src,
			|tr| {
				tr.insert(pos, Fragment::from_node(Node::text_node("é", MarkSet::none())))
					.is_ok()
			},
			text,
		)
		.expect("an insertion");
		assert_eq!(parse(&new_src).doc, after);
		round_trips(&source, &after, &new_src, text);
		(src, doc) = (new_src, after);
	}
}

#[test]
fn hidden_syntax_maps_to_the_next_caret() {
	let src = "# Title\n\n- **bold** item\n\n```rust\ncode\n```\n";
	let (doc, source) = Source::open(src);
	// `#` and its space: the title's first caret.
	assert_eq!(source.pos_of(&doc, 0), 1);
	assert_eq!(source.pos_of(&doc, 1), 1);
	assert_eq!(source.offset_of(&doc, 1), 2);
	// The blank line: the next block's first caret (inside the list item,
	// past `- ` and `**`).
	let item = source.pos_of(&doc, 8);
	assert_eq!(source.offset_of(&doc, item), src.find("bold").unwrap());
	// The fence line: the code's first caret.
	let code = source.pos_of(&doc, src.find("```rust").unwrap());
	assert_eq!(source.offset_of(&doc, code), src.find("code").unwrap());
	// Past the end: the last caret.
	let end = source.pos_of(&doc, src.len());
	assert_eq!(source.offset_of(&doc, end), src.rfind("code").unwrap() + 4);
}

// Targeted cases.

/// Opens `src`, applies the transaction `f` and returns the edits and the
/// new text.
fn tr_edits(src: &str, f: impl FnOnce(&Node, &Source, &mut Transform)) -> (Vec<TextEdit>, String) {
	let (doc, mut source) = Source::open(src);
	let mut tr = Transform::new(doc.clone());
	f(&doc, &source, &mut tr);
	let edits = source.write_tr(&doc, tr.doc(), tr.mapping(), src);
	let new_src = apply(src, &edits);
	let whole = parse(&write(tr.doc(), source.style())).doc;
	assert_eq!(parse(&new_src).doc, whole, "reads back: {new_src:?}");
	same_index(&source, &new_src, "targeted");
	(edits, new_src)
}

fn edit(range: Range<usize>, text: &str) -> TextEdit {
	TextEdit { range, text: text.to_owned() }
}

#[test]
fn replacing_text_in_neighbours_keeps_what_is_between_them() {
	let src = "# foo\nfoo *x*\n\n[ref]: https://foo.dev\n\n* foo\n\n\n\n\n1) foo\n";
	let (_, new) = tr_edits(src, |doc, _, tr| {
		let mut changes = Vec::new();
		doc.descendants(&mut |node, pos, _, _| {
			if let Some(at) = node.text().and_then(|t| t.find("foo")) {
				changes.push((pos + at..pos + at + 3, "bar".into()));
			}
			true
		});
		assert_eq!(tr.replace_text(&changes), 4);
	});
	assert_eq!(new, "# bar\nbar *x*\n\n[ref]: https://foo.dev\n\n* bar\n\n\n\n\n1) bar\n");
}

#[test]
fn typing_in_a_paragraph_changes_that_byte() {
	let src = "# Title\nIntro line\n\nSome _text_ here\nwrapped.\n\n- a\n";
	let at = src.find("here").unwrap();
	let (edits, _) = tr_edits(src, |doc, source, tr| {
		let pos = source.pos_of(doc, at);
		tr.insert(pos, Fragment::from_node(Node::text_node("x", MarkSet::none())))
			.unwrap();
	});
	assert_eq!(edits, [edit(at..at, "x")]);
}

#[test]
fn paragraph_to_heading_writes_only_the_hashes() {
	let src = "Intro\n\nSome *text*\n\nAfter\n";
	let (edits, new_src) = tr_edits(src, |doc, _, tr| {
		let pos = doc.content().offset(1) + 1;
		tr.set_block_type(
			pos,
			pos,
			NodeType::Heading,
			Some(Attrs::Heading { level: 1, setext: false }),
		)
		.unwrap();
	});
	let at = src.find("Some").unwrap();
	assert_eq!(edits, [edit(at..at, "# ")]);
	assert_eq!(new_src, "Intro\n\n# Some *text*\n\nAfter\n");
}

#[test]
fn heading_to_paragraph_keeps_a_separating_blank_line() {
	// `# a` then `b` on the next line: as paragraphs they would join.
	let src = "# a\nb\n";
	let (_, new_src) = tr_edits(src, |_, _, tr| {
		tr.set_block_type(1, 1, NodeType::Paragraph, None).unwrap();
	});
	assert_eq!(new_src, "a\n\nb\n");
}

#[test]
fn empty_paragraph_between_blocks_writes_the_gap() {
	let src = "a\n\nb\n";
	let (edits, new_src) = tr_edits(src, |doc, _, tr| {
		let at = doc.content().offset(1);
		let empty = NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none());
		tr.insert(at, Fragment::from_node(empty)).unwrap();
	});
	assert_eq!(new_src, "a\n\n\n\nb\n");
	assert_eq!(edits.len(), 1);
	assert_eq!(edits[0].text, "\n\n");
}

#[test]
fn typing_into_an_empty_paragraph_keeps_the_others() {
	// Two empty paragraphs between `a` and `c`; typing into the first.
	let src = "a\n\n\n\n\nc\n";
	let (doc, _) = Source::open(src);
	assert_eq!(doc.child_count(), 4);
	let (_, new_src) = tr_edits(src, |doc, _, tr| {
		let at = doc.content().offset(1) + 1;
		tr.insert(at, Fragment::from_node(Node::text_node("x", MarkSet::none())))
			.unwrap();
	});
	assert_eq!(new_src, "a\n\nx\n\n\n\nc\n");
}

#[test]
fn emptying_a_paragraph_writes_its_empty_line() {
	let src = "a\n\nb\n\nc\n";
	let (_, new_src) = tr_edits(src, |doc, _, tr| {
		let at = doc.content().offset(1);
		tr.delete(at + 1, at + 2).unwrap();
	});
	assert_eq!(new_src, "a\n\n\n\nc\n");
}

#[test]
fn deleting_a_list_item_removes_its_lines_only() {
	let src = "- one\n- two\n- three\n";
	let (edits, new_src) = tr_edits(src, |doc, _, tr| {
		let list = doc.child(0);
		let start = 1 + list.content().offset(1);
		let end = 1 + list.content().offset(2);
		tr.delete(start, end).unwrap();
	});
	assert_eq!(new_src, "- one\n- three\n");
	assert_eq!(edits.len(), 1);
	assert_eq!(edits[0].range.len() - edits[0].text.len(), "- two\n".len());
}

#[test]
fn one_item_of_a_long_todo_list_changes_one_line() {
	let src = (0..500).fold(String::new(), |mut out, i| {
		let mark = if i % 3 == 0 { 'x' } else { ' ' };
		let _ = writeln!(out, "- [{mark}] task {i}");
		out
	});
	let (doc, mut source) = Source::open(&src);
	let list = doc.child(0);
	// Inside item 250's paragraph, after `task`.
	let item = 1 + list.content().offset(250);
	let pos = item + 2 + "task".len();
	let mut tr = Transform::new(doc.clone());
	tr.insert(pos, Fragment::from_node(Node::text_node("!", MarkSet::none())))
		.unwrap();
	let edits = source.write_tr(&doc, tr.doc(), tr.mapping(), &src);
	let new_src = apply(&src, &edits);
	let (old_lines, new_lines): (Vec<&str>, Vec<&str>) =
		(src.lines().collect(), new_src.lines().collect());
	assert_eq!(old_lines.len(), new_lines.len());
	let changed: Vec<usize> = (0..old_lines.len())
		.filter(|&i| old_lines[i] != new_lines[i])
		.collect();
	assert_eq!(changed, [250]);
	assert_eq!(new_lines[250], "- [ ] task! 250");
	assert_eq!(edits.len(), 1);
	assert_eq!(edits[0].text, "!");
}

#[test]
fn toggling_a_task_box_is_one_byte() {
	let src = "- [ ] a\n- [x] b\n";
	let item = 1;
	let (edits, new_src) = tr_edits(src, |_, _, tr| {
		tr.set_node_attrs(item, Attrs::ListItem { checked: Some(true) })
			.unwrap();
	});
	assert_eq!(new_src, "- [x] a\n- [x] b\n");
	assert_eq!(edits, [edit(3..4, "x")]);
}

#[test]
fn a_list_written_before_a_like_list_takes_the_other_marker() {
	// Deleting the paragraph between two `-` lists would join them: the
	// second one is re-written with `*`.
	let src = "- a\n\npara\n\n- b\n";
	let (_, new_src) = tr_edits(src, |doc, _, tr| {
		let start = doc.content().offset(1);
		tr.delete(start, start + doc.child(1).node_size()).unwrap();
	});
	assert_eq!(new_src, "- a\n\n* b\n");
}

/// Reads one edit of `src` and returns the step and the bytes parsed.
fn read_one(src: &str, range: Range<usize>, text: &str) -> (Option<Step>, usize, Node) {
	let (doc, mut source) = Source::open(src);
	let mut new_src = src.to_owned();
	new_src.replace_range(range.clone(), text);
	source.work.set(0);
	let mut tr = Transform::new(doc.clone());
	assert!(
		source
			.read_edits(&mut tr, &[(range, text.len())], &new_src)
			.is_none()
	);
	assert!(same_sources(tr.doc(), &parse(&new_src).doc), "reads {new_src:?}");
	same_index(&source, &new_src, "read_one");
	(tr.steps().first().cloned(), source.work.get(), doc)
}

#[test]
fn an_edit_inside_a_fence_rereads_that_code_block() {
	let src = "# T\n\npara\n\n```rust\nlet a = 1;\n\nlet b = 2;\n```\n\nafter\n\n- x\n";
	let at = src.find("b = 2").unwrap();
	let (step, _, doc) = read_one(src, at..at + 1, "c");
	let Some(Step::Replace(step)) = step else {
		panic!("a replace step")
	};
	// Exactly the code block (child 2) is replaced.
	assert_eq!(step.from, doc.content().offset(2));
	assert_eq!(step.to, doc.content().offset(3));
	assert_eq!(step.slice.content.child_count(), 1);
	assert_eq!(step.slice.content.child(0).kind(), NodeType::CodeBlock);
}

#[test]
fn opening_a_fence_rereads_to_the_end_of_its_chunk() {
	let src = "para one\n\npara two\n\n# heading\n\nlast\n";
	let at = src.find("para two").unwrap();
	let (step, _, doc) = read_one(src, at..at, "```\n");
	let Some(Step::Replace(step)) = step else {
		panic!("a replace step")
	};
	// Everything from the new fence on is code now.
	assert_eq!(step.from, doc.content().offset(1));
	assert_eq!(step.to, doc.content().size());
	assert_eq!(step.slice.content.child_count(), 1);
	assert_eq!(step.slice.content.child(0).kind(), NodeType::CodeBlock);
}

#[test]
fn deleting_the_heading_that_drops_a_stray_fence_keeps_the_fence_out() {
	// The stray fence is dropped while a heading and a table follow it;
	// written locally, deleting the heading would open it over the table.
	let src = "Text\n```\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n\n## H\n\nEnd\n";
	let (doc, mut source) = Source::open(src);
	let heading = (0..doc.child_count())
		.find(|&i| doc.child(i).kind() == NodeType::Heading)
		.expect("the heading");
	let (from, to) = (doc.content().offset(heading), doc.content().offset(heading + 1));
	let (new_src, after, _) =
		transact(&mut source, &doc, src, |tr| tr.delete(from, to).is_ok(), "delete")
			.expect("a change");
	assert_eq!(parse(&new_src).doc, after, "{new_src:?}");
}

#[test]
fn text_loaded_into_an_empty_source_keeps_its_final_line_ending() {
	// An editor opened empty, then given the file (one outside change).
	let (empty, mut source) = Source::open("");
	let src = "# My Title\n\nBody\n".to_owned();
	let mut tr = Transform::new(empty);
	assert!(
		source
			.read_edits(&mut tr, &[(0..0, src.len())], &src)
			.is_none()
	);
	let doc = tr.doc().clone();
	assert_eq!(*source.style(), parse(&src).style);
	// An empty paragraph at the end, then `/` typed into it.
	let end = doc.content().size();
	let mut tr = Transform::new(doc.clone());
	let para = NodeType::Paragraph.create(None, Fragment::empty(), MarkSet::none());
	tr.insert(end, Fragment::from_node(para)).expect("insert");
	let edits = source.write_tr(&doc, tr.doc(), tr.mapping(), &src);
	let src = apply(&src, &edits);
	assert_eq!(src, "# My Title\n\nBody\n\n\n");
	let doc = tr.doc().clone();
	let mut tr = Transform::new(doc.clone());
	tr.insert(end + 1, Fragment::from_node(Node::text_node("/", MarkSet::none())))
		.expect("insert");
	let edits = source.write_tr(&doc, tr.doc(), tr.mapping(), &src);
	assert_eq!(edits, [edit(18..18, "/")]);
	assert_eq!(apply(&src, &edits), "# My Title\n\nBody\n\n/\n");
}

#[test]
fn a_final_line_ending_removed_in_the_text_stays_removed() {
	let src = "a\n\nb\n";
	let (doc, mut source) = Source::open(src);
	let new_src = "a\n\nb";
	let mut read = Transform::new(doc);
	assert!(
		source
			.read_edits(&mut read, &[(4..5, 0)], new_src)
			.is_none()
	);
	let doc = read.doc().clone();
	let mut tr = Transform::new(doc.clone());
	let at = doc.content().offset(1) + 2;
	tr.insert(at, Fragment::from_node(Node::text_node("c", MarkSet::none())))
		.expect("insert");
	let edits = source.write_tr(&doc, tr.doc(), tr.mapping(), new_src);
	assert_eq!(apply(new_src, &edits), "a\n\nbc");
}

#[test]
fn an_unchanged_reread_is_no_step() {
	let src = "a\n\nb\n";
	let (step, ..) = read_one(src, 0..1, "a");
	assert_eq!(step, None);
}

#[test]
fn source_catch_up_rebuilds_mismatched_blocks_and_recovers_the_tail_caret() {
	// The byte edits match the shorter indexed revision, but the tree still
	// has the two extra blocks of the previous revision.
	let indexed = "first\n\nmiddle\n\nlast écho\n";
	let (indexed_doc, mut source) = Source::open(indexed);
	let mut tr =
		Transform::new(parse("first\n\nextra one\n\nextra two\n\nmiddle\n\nlast écho\n").doc);
	let new_src = "first\n\ncenter\n\nlast écho\n";
	let start = indexed.find("middle").unwrap();
	let (doc, reopened) = source
		.read_edits(&mut tr, &[(start..start + "middle".len(), "center".len())], new_src)
		.expect("the old tree and index cannot be incrementally merged");
	assert_eq!(doc, parse(new_src).doc);
	let caret = doc.content().offset(2) + 1 + "last é".len();
	let offset = new_src.find("écho").unwrap() + 'é'.len_utf8();
	assert_eq!(reopened.offset_of(&doc, caret), offset);
	assert_eq!(reopened.pos_of(&doc, offset), caret);
	assert_eq!(source.offset_of(&indexed_doc, caret), offset);
}

#[test]
fn source_catch_up_preserves_the_tail_caret_when_fences_become_blocks() {
	let src = "Intro\n\n```md\n# Chapter\n\nDetails\n```\n\nLast écho\n";
	let new_src = "Intro\n\n# Chapter\n\nDetails\n\nLast écho\n";
	let (doc, mut source) = Source::open(src);
	let old_offset = src.find("écho").unwrap() + 'é'.len_utf8();
	let old_caret = source.pos_of(&doc, old_offset);
	let open = src.find("```md\n").unwrap();
	let close = src.rfind("```\n").unwrap();
	let mut tr = Transform::new(doc);
	assert!(
		source
			.read_edits(&mut tr, &[(open..open + 6, 0), (close..close + 4, 0)], new_src)
			.is_none()
	);
	assert_eq!(tr.doc().child_count(), 4);
	let new_caret = tr.mapping().map(old_caret, 1);
	let new_offset = new_src.find("écho").unwrap() + 'é'.len_utf8();
	assert_eq!(source.offset_of(tr.doc(), new_caret), new_offset);
	assert_eq!(source.pos_of(tr.doc(), new_offset), new_caret);
}

#[test]
fn a_changed_definition_rereads_its_references() {
	let src = "See [x][r].\n\n# T\n\n[r]: https://a.dev\n";
	let at = src.find("a.dev").unwrap();
	let (step, ..) = read_one(src, at..at + 1, "b");
	assert!(step.is_some());
}

// Locality on a large document.

/// A ~1 MB document.
fn big() -> String {
	let mut out = corpus(0);
	let mut k = 0;
	while out.len() < 1 << 20 {
		out.push_str(&section(k));
		k += 1;
	}
	out
}

#[test]
fn one_keystroke_in_a_megabyte_stays_local() {
	let src = big();
	let (doc, mut source) = Source::open(&src);
	let mid = src.len() / 2;
	let at = mid + src[mid..].find("that wraps").unwrap();
	let pos = source.pos_of(&doc, at);
	// Mapping costs one block.
	let work = source.work.get();
	assert_eq!(source.offset_of(&doc, pos), at);
	assert!(source.work.get() - work < 4096, "mapping read {} bytes", source.work.get() - work);
	// Writing: one byte, one block re-written.
	source.work.set(0);
	let mut tr = Transform::new(doc.clone());
	tr.insert(pos, Fragment::from_node(Node::text_node("x", MarkSet::none())))
		.unwrap();
	let edits = source.write_tr(&doc, tr.doc(), tr.mapping(), &src);
	assert_eq!(edits, [edit(at..at, "x")]);
	assert!(source.work.get() < 4096, "writing touched {} bytes", source.work.get());
	let src = apply(&src, &edits);
	let doc = tr.doc().clone();
	// Reading: a keystroke in Source mode re-reads one chunk.
	source.work.set(0);
	let at = at + 3;
	let mut new_src = src;
	new_src.insert(at, 'y');
	let mut tr = Transform::new(doc);
	assert!(
		source
			.read_edits(&mut tr, &[(at..at, 1)], &new_src)
			.is_none()
	);
	assert!(source.work.get() < 4096, "reading touched {} bytes", source.work.get());
	let [Step::Replace(r)] = tr.steps() else {
		panic!("a replace step")
	};
	assert_eq!(r.slice.content.child_count(), 1);
	assert_eq!(source.offset_of(tr.doc(), source.pos_of(tr.doc(), at)), at);
}

/// An empty paragraph split off the block before definitions reads back:
/// the blank lines before them are written anew (they count as empty
/// paragraphs), the definitions kept.
#[test]
fn an_empty_paragraph_before_definitions_reads_back() {
	let src = "a\n\n\n[ref]: x\nb\n";
	let (doc, mut source) = Source::open(src);
	let (new_src, after, _) =
		transact(&mut source, &doc, src, |tr| tr.split(2, 1, None).is_ok(), "split")
			.expect("a split");
	assert_eq!(new_src, "a\n\n\n\n[ref]: x\nb\n");
	assert_eq!(parse(&new_src).doc, after);
}
