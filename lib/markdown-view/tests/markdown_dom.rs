//! `MarkdownView` builds the same DOM as the page's `renderMarkdown` HTML: for
//! every oracle fixture (`lib/markdown/tests/fixtures`), the mounted `.md`
//! subtree equals the fixture's `html` parsed as a tree (tags, class sets,
//! attributes, inline styles, text), ignoring the `\n` text between blocks,
//! icon SVG internals, the diagram content of `.mmd` hosts (the page fills
//! those asynchronously), their `.mfig-zoom` mark (kit's drawing that opens on
//! a click), accessibility attributes (`role`, `aria-*`: kit's own semantics
//! on top of the page's markup), a heading's GitHub anchor (`data-anchor`,
//! which `#fragment` links find it by) and the lazy-layout hints kit puts on
//! top-level blocks (`content-visibility`, `contain-intrinsic-height`). Code
//! blocks (`pre > code`)
//! compare by text only: kit wraps each line in a `span` that its background
//! highlighter fills with `tk-*` runs, while the fixtures record the page's
//! blocks as plain code.
//!
//! The constructs the page does not render (math, swatches, images, …) are
//! checked against their documented kit markup.

use std::{
	cell::{Cell, RefCell},
	fmt::Write as _,
	fs,
	path::PathBuf,
	rc::Rc,
};

use serde_json::Value;
use stencil_color::Rgba;
use stencil_diagram_view::figure::settle_figures;
use stencil_markdown_view::{MarkdownAction, MarkdownHandle, MarkdownView};
use stencil_ui::{
	Document, InlineStyle, InputEvent, Key, Modifiers, NodeId, NodeKind, Pointer, PointerButton,
	ScrollBlock, css,
	gfx::{Gpu, Renderer},
	input::selection_text,
};

/// A normalized DOM node.
#[derive(Debug, PartialEq)]
enum N {
	/// Element: tag, sorted classes, sorted other attributes, inline style
	/// declarations (debug-printed), children.
	El {
		tag:      String,
		classes:  Vec<String>,
		attrs:    Vec<(String, String)>,
		style:    String,
		children: Vec<Self>,
	},
	/// Text.
	Text(String),
}

impl N {
	/// Builds an element, applying the comparison rules: `role` / `aria-*`
	/// attributes go, `svg` keeps only its classes, `.mmd` hosts lose their
	/// content and `.mfig-zoom`, a `code` in a `pre` keeps only its text,
	/// adjacent texts merge, and whitespace-only texts containing a newline
	/// outside `pre` go.
	fn element(
		tag: String,
		mut classes: Vec<String>,
		mut attrs: Vec<(String, String)>,
		style: String,
		children: Vec<Self>,
		in_pre: bool,
	) -> Self {
		classes.sort();
		attrs
			.retain(|(name, _)| name != "role" && !name.starts_with("aria-") && name != "data-anchor");
		attrs.sort();
		let opaque = tag == "svg" || classes.iter().any(|c| c == "mmd");
		if opaque {
			// `.failed` is the page's post-render state of a rejected diagram;
			// `.mfig-zoom` marks kit's drawing that opens on a click, `.turns`
			// a flowchart kit lays out the other way when that fits better.
			classes.retain(|c| c != "failed" && c != "mfig-zoom" && c != "turns");
		}
		if tag == "svg" {
			attrs.clear();
		}
		if tag == "code" && in_pre {
			let mut text = String::new();
			for child in &children {
				child.push_text(&mut text);
			}
			return Self::El { tag, classes, attrs, style, children: vec![Self::Text(text)] };
		}
		let mut merged: Vec<Self> = Vec::new();
		if !opaque {
			for child in children {
				match (merged.last_mut(), child) {
					(Some(Self::Text(prev)), Self::Text(t)) => prev.push_str(&t),
					(_, child) => merged.push(child),
				}
			}
			merged.retain(|c| match c {
				Self::Text(t) => {
					!t.is_empty()
						&& (in_pre || tag == "pre" || !(t.contains('\n') && t.trim().is_empty()))
				},
				Self::El { .. } => true,
			});
		}
		Self::El { tag, classes, attrs, style, children: merged }
	}

	/// Appends the node's text content to `out`.
	fn push_text(&self, out: &mut String) {
		match self {
			Self::Text(t) => out.push_str(t),
			Self::El { children, .. } => {
				for c in children {
					c.push_text(out);
				}
			},
		}
	}

	/// Indented dump for failure messages.
	fn dump(&self, out: &mut String, depth: usize) {
		let pad = "  ".repeat(depth);
		match self {
			Self::Text(t) => {
				let _ = writeln!(out, "{pad}{t:?}");
			},
			Self::El { tag, classes, attrs, style, children } => {
				let _ = writeln!(out, "{pad}<{tag} class={classes:?} attrs={attrs:?} style={style}>");
				for c in children {
					c.dump(out, depth + 1);
				}
			},
		}
	}
}

/// Debug text of an inline style's declarations.
fn style_of(css_text: &str) -> String {
	if css_text.is_empty() {
		return String::new();
	}
	let mut errors = Vec::new();
	let decls = css::parse_inline(css_text, Some(&mut errors));
	assert!(errors.is_empty(), "bad inline style {css_text:?}");
	format!("{:?}", InlineStyle::from(decls))
}

/// Decodes the page's `esc()` entities.
fn unescape(s: &str) -> String {
	s.replace("&lt;", "<")
		.replace("&gt;", ">")
		.replace("&quot;", "\"")
		.replace("&#39;", "'")
		.replace("&amp;", "&")
}

/// Parses the renderer's (well-formed) HTML into normalized nodes.
fn parse_html(html: &str) -> Vec<N> {
	/// An open element on the parse stack.
	struct Open {
		tag:      String,
		classes:  Vec<String>,
		attrs:    Vec<(String, String)>,
		style:    String,
		children: Vec<N>,
	}
	let mut stack = vec![Open {
		tag:      "div".into(),
		classes:  vec![],
		attrs:    vec![],
		style:    String::new(),
		children: vec![],
	}];
	let in_pre = |stack: &[Open]| stack.iter().any(|o| o.tag == "pre");
	let mut rest = html;
	while !rest.is_empty() {
		if let Some(after) = rest.strip_prefix("</") {
			let end = after.find('>').expect("closing tag end");
			let open = stack.pop().expect("balanced tags");
			assert_eq!(open.tag, &after[..end], "mismatched close in {html}");
			let pre = in_pre(&stack);
			let node = N::element(open.tag, open.classes, open.attrs, open.style, open.children, pre);
			stack.last_mut().expect("parent").children.push(node);
			rest = &after[end + 1..];
		} else if let Some(after) = rest.strip_prefix('<') {
			let end = after.find('>').expect("tag end");
			let mut inner = &after[..end];
			rest = &after[end + 1..];
			let self_closing = inner.ends_with('/');
			if self_closing {
				inner = &inner[..inner.len() - 1];
			}
			let name_end = inner.find([' ', '/']).unwrap_or(inner.len());
			let tag = inner[..name_end].to_owned();
			let mut a = inner[name_end..].trim_start();
			let mut open =
				Open { tag, classes: vec![], attrs: vec![], style: String::new(), children: vec![] };
			while !a.is_empty() {
				let eq = a.find('=').expect("attribute value");
				let name = a[..eq].trim().to_owned();
				let v = &a[eq + 2..];
				let close = v.find('"').expect("attribute end");
				let value = unescape(&v[..close]);
				a = v[close + 1..].trim_start();
				match name.as_str() {
					"class" => {
						open.classes = value.split_ascii_whitespace().map(str::to_owned).collect();
					},
					"style" => open.style = style_of(&value),
					_ => open.attrs.push((name, value)),
				}
			}
			if self_closing || open.tag == "hr" {
				let pre = in_pre(&stack);
				let node = N::element(open.tag, open.classes, open.attrs, open.style, vec![], pre);
				stack.last_mut().expect("parent").children.push(node);
			} else {
				stack.push(open);
			}
		} else {
			let end = rest.find('<').unwrap_or(rest.len());
			stack
				.last_mut()
				.expect("parent")
				.children
				.push(N::Text(unescape(&rest[..end])));
			rest = &rest[end..];
		}
	}
	assert_eq!(stack.len(), 1, "unclosed tags in {html}");
	let root = stack.pop().expect("root");
	match N::element(root.tag, vec![], vec![], String::new(), root.children, false) {
		N::El { children, .. } => children,
		N::Text(_) => unreachable!(),
	}
}

/// Normalizes the mounted subtree under `id`.
fn from_dom(doc: &Document, id: NodeId, in_pre: bool) -> N {
	let node = doc.node(id);
	match &node.kind {
		NodeKind::Text(t) => N::Text(t.clone()),
		NodeKind::Element(tag) => {
			let name = tag.name().to_owned();
			let pre = in_pre || name == "pre";
			let children = doc
				.children(id)
				.iter()
				.filter(|&&c| doc.node(c).pseudo.is_none())
				.map(|&c| from_dom(doc, c, pre))
				.collect();
			let classes = node.classes.iter().map(|c| c.text().to_string()).collect();
			// A link's tooltip names its target, which the page leaves to the
			// browser's status bar: the page's `title` is the author's alone.
			let target = node
				.attrs
				.iter()
				.find(|(k, _)| matches!(&*k.text(), "href" | "data-go"))
				.and_then(|(_, v)| v.text().map(std::borrow::Cow::into_owned));
			let attrs = node
				.attrs
				.iter()
				.filter_map(|(k, v)| {
					let (k, mut v) = (k.text().to_string(), v.text()?.into_owned());
					// Kit stamps a retained component host with its `data-component`
					// identity; the page's HTML has no notion of one.
					if k == "data-component" {
						return None;
					}
					if let Some(target) = target.as_deref().filter(|_| k == "title") {
						if v == target {
							return None;
						}
						v = v
							.strip_suffix(&format!("\n{target}"))
							.unwrap_or(&v)
							.to_owned();
					}
					Some((k, v))
				})
				.collect();
			let style = node.inline.as_deref().map_or_default(|i| {
				let decls: Vec<_> = i
					.declarations()
					.into_iter()
					.filter(|d| {
						!matches!(
							d.property,
							css::Property::ContentVisibility | css::Property::ContainIntrinsicHeight
						)
					})
					.collect();
				if decls.is_empty() {
					String::new()
				} else {
					format!("{:?}", InlineStyle::from(decls))
				}
			});
			N::element(name, classes, attrs, style, children, in_pre)
		},
	}
}

#[test]
fn markdown_dom_matches_page_html() {
	let dir = PathBuf::from("../markdown/tests/fixtures");
	let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
		.expect("markdown fixtures")
		.map(|e| e.expect("dir entry").path())
		.filter(|p| p.extension().is_some_and(|e| e == "json"))
		.collect();
	paths.sort();
	assert!(paths.len() > 50, "fixtures found: {}", paths.len());

	let mut doc = Document::new();
	stencil_kit::install(&mut doc, &[&stencil_theme_geist::GEIST]);
	stencil_kit::add_sheets(&mut doc, stencil_markdown_view::SHEETS);
	<stencil_markdown_view::Markdown as stencil_ui::Plugin>::register();
	let body = doc.body();
	let mut failures = String::new();
	for path in &paths {
		let name = path
			.file_stem()
			.and_then(|s| s.to_str())
			.unwrap_or_default();
		let fx: Value = serde_json::from_str(&fs::read_to_string(path).expect("read fixture"))
			.expect("fixture JSON");
		let src = fx["src"].as_str().expect("src");
		let skip = fx["skipTitle"].as_bool().unwrap_or(false);
		let want = parse_html(fx["html"].as_str().expect("html"));

		// The page hydrates every figure's Open button.
		let view = MarkdownView::default()
			.source(src)
			.skip_title(skip)
			.on_open(|_, _, _, _| {});
		let handle = view.mount(&mut doc, body);
		let got = match from_dom(&doc, handle.root, false) {
			N::El { tag, classes, children, .. } => {
				assert_eq!((tag.as_str(), classes.as_slice()), ("div", ["md".to_owned()].as_slice()));
				children
			},
			N::Text(_) => unreachable!(),
		};
		if got != want {
			let (mut g, mut w) = (String::new(), String::new());
			for n in &got {
				n.dump(&mut g, 1);
			}
			for n in &want {
				n.dump(&mut w, 1);
			}
			let at = g.lines().zip(w.lines()).take_while(|(a, b)| a == b).count();
			let ctx = |s: &str| {
				s.lines()
					.skip(at.saturating_sub(3))
					.take(8)
					.collect::<Vec<_>>()
					.join("\n")
			};
			let _ = writeln!(
				failures,
				"{name}: DOM differs at line {at}\n--- ours\n{}\n--- page\n{}",
				ctx(&g),
				ctx(&w)
			);
		}
		doc.remove(handle.root);
	}
	assert!(failures.is_empty(), "{failures}");
}

/// Elements under `id` (depth first) with `class`.
fn with_class(doc: &Document, id: NodeId, class: &str) -> Vec<NodeId> {
	let mut out = Vec::new();
	if doc.has_class(id, class) {
		out.push(id);
	}
	for &c in doc.children(id) {
		out.extend(with_class(doc, c, class));
	}
	out
}

/// The element children of `id` as `(tag, id)` (pseudo-elements skipped).
fn elements(doc: &Document, id: NodeId) -> Vec<(&'static str, NodeId)> {
	doc.children(id)
		.iter()
		.filter(|&&c| doc.node(c).pseudo.is_none())
		.filter_map(|&c| match doc.node(c).kind {
			NodeKind::Element(tag) => Some((tag.name(), c)),
			NodeKind::Text(_) => None,
		})
		.collect()
}

/// An attribute's text.
fn attr(doc: &Document, id: NodeId, name: &str) -> Option<String> {
	doc.attr(id, name)
		.and_then(|v| v.text())
		.map(|v| v.into_owned())
}

/// Installs kit and markdown sheets on `doc`.
fn setup(doc: &mut Document) {
	stencil_kit::install(doc, &[&stencil_theme_geist::GEIST]);
	stencil_kit::add_sheets(doc, stencil_markdown_view::SHEETS);
	<stencil_markdown_view::Markdown as stencil_ui::Plugin>::register();
	doc.set_viewport(800.0, 600.0, 1.0);
}

/// Mounts `src` in a laid-out 800px viewport; returns the document and `.md`.
fn mount(src: &str) -> (Document, NodeId) {
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let handle = MarkdownView::default().source(src).mount(&mut doc, body);
	doc.update(0.0);
	(doc, handle.root)
}

/// Mounts `src` in a `Document` with `Markdown` installed.
fn mount_driver(src: &str) -> (Document, NodeId) {
	let mut doc = Document::new();
	setup(&mut doc);
	<stencil_markdown_view::Markdown as stencil_ui::Plugin>::install(&mut doc);
	let body = doc.body();
	let handle = MarkdownView::default().source(src).mount(&mut doc, body);
	doc.update(0.0);
	(doc, handle.root)
}

#[test]
fn math_typesets_to_an_em_sized_svg_or_shows_its_source() {
	let tex = r"\frac{a}{b}+e^{i\pi}";
	let (mut doc, md) = mount(&format!("Inline ${tex}$ and broken $\\frac{{1}}$.\n\n$${tex}$$"));

	let spans = with_class(&doc, md, "math");
	let [inline, broken] = spans[..] else {
		panic!("two math spans: {spans:?}")
	};
	let [("svg", svg)] = elements(&doc, inline)[..] else {
		panic!("an svg in span.math")
	};
	let math = stencil_tex::render(tex, stencil_tex::Style::Inline).expect("typesets");
	let view_box: Vec<f32> = attr(&doc, svg, "viewBox")
		.expect("viewBox")
		.split(' ')
		.map(|n| n.parse().expect("number"))
		.collect();
	let want = [0.0, -math.height, math.width, math.height + math.depth];
	assert!(
		view_box.iter().zip(want).all(|(a, b)| (a - b).abs() < 1e-4),
		"{view_box:?} vs {want:?}"
	);
	// The box keeps the formula's proportions (its size is in em).
	let r = doc.rect(svg).raw();
	let ratio = math.width / (math.height + math.depth);
	assert!((r.w / r.h - ratio).abs() < 0.02, "{}x{} vs ratio {ratio}", r.w, r.h);
	assert_eq!(attr(&doc, svg, "aria-label").as_deref(), Some(tex));

	let [("code", err)] = elements(&doc, broken)[..] else {
		panic!("a code fallback")
	};
	assert!(doc.has_class(err, "math-err"));
	assert_eq!(doc.text_content(err), r"\frac{1}");
	assert!(attr(&doc, err, "title").is_some_and(|t| !t.is_empty()));

	let display = with_class(&doc, md, "math-display");
	let [block] = display[..] else {
		panic!("one display block: {display:?}")
	};
	assert!(matches!(elements(&doc, block)[..], [("svg", _)]));
}

/// A drag across rendered Markdown copies a table as tab-separated rows and
/// each formula as its delimited TeX, in its line.
#[test]
fn selected_tables_and_formulas_copy_as_text() {
	let (mut doc, md) = mount_driver(
		"Area $\\pi r^2$ here.\n\n| a | b |\n|---|---|\n| 1 | $x$ |\n|  | z \
		 |\n\n$$e^{i\\pi}$$\n\nafter",
	);
	let errors = doc.add_sheet("select.css", ".md{user-select:text}");
	assert!(errors.is_empty(), "{errors:?}");
	doc.update(0.0);
	let blocks = elements(&doc, md);
	let (first, last) = (doc.rect(blocks[0].1).raw(), doc.rect(blocks[blocks.len() - 1].1).raw());
	let (pointer, mods) = (Pointer::MOUSE, Modifiers::default());
	let (x, y) = (first.x + 1.0, first.y + first.h / 2.0);
	let button = PointerButton::Primary;
	doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	let (x, y) = (last.x + last.w - 1.0, last.y + last.h / 2.0);
	doc.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
	doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
	assert_eq!(
		selection_text(&doc),
		"Area $\\pi r^2$ here.\n\na\tb\n1\t$x$\n\tz\n\n$$e^{i\\pi}$$\n\nafter"
	);
}

#[test]
fn deep_inline_math_pushes_the_next_line_down() {
	let tex = r"\frac{1}{\frac{1}{\frac{1}{\sqrt{x^2+2}}}}";
	let (mut doc, md) = mount(&format!("Rewrite ${tex}$ first.  \n**Then** switch."));
	let [span] = with_class(&doc, md, "math")[..] else {
		panic!("one math span")
	};
	let [("svg", svg)] = elements(&doc, span)[..] else {
		panic!("an svg in span.math")
	};
	let [("strong", next)] = elements(&doc, elements(&doc, md)[0].1)
		.into_iter()
		.filter(|&(tag, _)| tag == "strong")
		.collect::<Vec<_>>()[..]
	else {
		panic!("one strong")
	};
	let (f, n) = (doc.rect(svg).raw(), doc.rect(next).raw());
	assert!(n.y >= f.y + f.h - 0.5, "formula bottom {} overlaps next line at {}", f.y + f.h, n.y);
}

#[test]
fn an_empty_item_keeps_a_line_under_before_bullets() {
	// A skin drawing bullets as an absolute `::before` (omp's Console and
	// Spine) has no marker to make room for: the item's own line must.
	let (mut doc, md) = mount("- first\n-\n- third");
	let errors = doc.add_sheet(
		"bullets.css",
		".md ul{list-style:none}.md li{position:relative}.md \
		 li::before{content:'-';position:absolute;left:0;top:0}",
	);
	assert!(errors.is_empty(), "{errors:?}");
	doc.update(0.0);
	let [first, empty, third] = with_class(&doc, md, "li-t")[..] else {
		panic!("three items")
	};
	let (f, e, t) = (doc.rect(first).raw(), doc.rect(empty).raw(), doc.rect(third).raw());
	assert_eq!(e.h, f.h, "the empty item is a line tall");
	assert!(t.y >= e.y + e.h, "third at {} under the empty item's line ending {}", t.y, e.y + e.h);
}

/// README HTML draws as GitHub draws it: a centered linked logo, a heading
/// between a lone `<div align="center">` and its `</div>` centered, and a
/// paragraph's inline tags paired around its Markdown.
#[test]
fn readme_html_draws_as_github_draws_it() {
	let src = "<p align=\"center\">\n  <a href=\"https://x.test\"><img src=\"logo.png\" \
	           alt=\"Logo\" width=\"64\"></a>\n</p>\n\n<div align=\"center\">\n\n# \
	           Title\n\n</div>\n\nAfter <b>bold</b> <kbd>K</kbd>";
	let (doc, md) = mount(src);
	let blocks = elements(&doc, md);
	let tags: Vec<&str> = blocks.iter().map(|&(t, _)| t).collect();
	assert_eq!(tags, ["div", "div", "h1", "div", "p"]);

	let logo = blocks[0].1;
	assert!(doc.has_class(logo, "md-markup"));
	let [("div", centered)] = elements(&doc, logo)[..] else {
		panic!("one aligned box");
	};
	assert!(doc.has_class(centered, "md-center"));
	let [("p", p)] = elements(&doc, centered)[..] else {
		panic!("one paragraph");
	};
	let [("a", link)] = elements(&doc, p)[..] else {
		panic!("one link");
	};
	assert_eq!(attr(&doc, link, "href").as_deref(), Some("https://x.test"));
	assert_eq!(with_class(&doc, link, "md-img").len(), 1);

	// The lone tags draw nothing; the heading between them is centered.
	assert!(elements(&doc, blocks[1].1).is_empty());
	assert!(doc.has_class(blocks[2].1, "md-center"));
	assert_eq!(attr(&doc, blocks[2].1, "data-anchor").as_deref(), Some("title"));
	assert!(!doc.has_class(blocks[4].1, "md-center"));

	let inline: Vec<&str> = elements(&doc, blocks[4].1)
		.iter()
		.map(|&(t, _)| t)
		.collect();
	assert_eq!(inline, ["strong", "code"]);
}

#[test]
fn inference_tags_draw_pills_in_prose_and_code_spans() {
	let (doc, md) = mount(
		"Bare [INFERENCE].\n\nNoted [INFERENCE: jobs *agree*].\n\nCode `[INFERENCE]`.\n\nBoth \
		 `[inference: jobs agree]`.\n\nNot `[INFERENCE] x`, `a[INFERENCE]` or `[INFERENCE: x] y`.",
	);
	let drawn: Vec<_> = elements(&doc, md)
		.iter()
		.map(|&(_, p)| {
			let pills: Vec<_> = with_class(&doc, p, "md-pill")
				.iter()
				.map(|&pill| doc.text_content(pill))
				.collect();
			(doc.text_content(p), pills.join("|"))
		})
		.collect();
	let want = [
		("Bare inference.", "inference"),
		("Noted inference jobs agree.", "inference jobs agree"),
		("Code inference.", "inference"),
		("Both inference jobs agree.", "inference jobs agree"),
		("Not [INFERENCE] x, a[INFERENCE] or [INFERENCE: x] y.", ""),
	]
	.map(|(text, pills)| (text.to_owned(), pills.to_owned()));
	assert_eq!(drawn, want);
}

#[test]
fn a_note_broken_over_lines_stays_one_pill() {
	let (doc, md) = mount("So **[INFERENCE: one  \n*two  \nthree*]** on.");
	let pills = with_class(&doc, md, "md-pill");
	assert_eq!(pills.len(), 1);
	assert_eq!(doc.text_content(pills[0]), "inference one two three");
	assert!(with_class(&doc, md, "br").is_empty());
}

#[test]
fn extensions_render_their_documented_markup() {
	let src = "\
3. three\n4. four\n\n- loose one\n\n- loose two\n\nColor #1e90ff and `#ff000080`.\n\n![a \
	           logo](https://example.com/logo.png \"The logo\")\n\n**bold  \nbreak**\n\n##### \
	           Fifth\n\n<div><x-raw>raw</x-raw></div>\n\n```Rust\nfn main() {}\n```";
	let (doc, md) = mount(src);
	let blocks = elements(&doc, md);
	let tags: Vec<&str> = blocks.iter().map(|&(t, _)| t).collect();
	assert_eq!(tags, ["ol", "ul", "p", "p", "p", "h4", "div", "div"]);

	let ol = blocks[0].1;
	assert_eq!(attr(&doc, ol, "start").as_deref(), Some("3"));
	// Loose items hold paragraphs; tight items inline text.
	let tight = elements(&doc, elements(&doc, ol)[0].1)[0].1;
	assert!(elements(&doc, tight).is_empty());
	let loose = elements(&doc, elements(&doc, blocks[1].1)[0].1)[0].1;
	assert!(matches!(elements(&doc, loose)[..], [("p", _)]));

	let swatch = with_class(&doc, blocks[2].1, "swatch");
	assert_eq!(doc.text_content(swatch[0]), "#1e90ff");
	assert_eq!(with_class(&doc, swatch[0], "chip").len(), 1);
	let code = elements(&doc, blocks[2].1)
		.iter()
		.find(|&&(t, _)| t == "code")
		.expect("code")
		.1;
	assert!(matches!(elements(&doc, code)[..], [("span", chip)] if doc.has_class(chip, "chip")));

	let img = with_class(&doc, blocks[3].1, "md-img")[0];
	assert_eq!(doc.text_content(img), "a logo");
	assert_eq!(attr(&doc, img, "title").as_deref(), Some("The logo"));

	// A break inside `**…**` splits the strong around a block break.
	let lines: Vec<&str> = elements(&doc, blocks[4].1)
		.iter()
		.map(|&(t, _)| t)
		.collect();
	assert_eq!(lines, ["strong", "span", "strong"]);

	assert!(doc.has_class(blocks[5].1, "h5"));
	assert!(doc.has_class(blocks[6].1, "md-html"));
	assert_eq!(doc.text_content(blocks[6].1), "<div><x-raw>raw</x-raw></div>");

	let code = blocks[7].1;
	assert_eq!(
		doc.text_content(with_class(&doc, code, "code-head")[0])
			.trim_end_matches("Copy"),
		"rust"
	);
	let [("pre", pre)] = elements(&doc, code)[1..] else {
		panic!("pre")
	};
	assert_eq!(doc.text_content(pre), "fn main() {}");
}

/// A code span naming a commit is a link chip that opens it, its icon before
/// its hash, on the line's baseline as a file location chip is; numbers,
/// words, capitals, short or overlong runs and link labels stay plain code.
#[test]
fn commit_hashes_in_code_spans_are_chips_that_open_the_commit() {
	let long = "a1".repeat(20) + "b";
	let src = format!(
		"Fixed in `f474651040` at `src/a.rs:4`; not `deadbeef`, `1234567`, `abc12`, \
		 `F474651040`, `{long}`, `#c0ffee1` or [`cce6fa1490`](https://example.com)."
	);
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let opened = Rc::new(RefCell::new(Vec::new()));
	let handle = MarkdownView::default()
		.source(src.as_str())
		.copy_code(true)
		.on_commit({
			let opened = Rc::clone(&opened);
			move |_, hash: &str| opened.borrow_mut().push(hash.to_owned())
		})
		.mount(&mut doc, body);
	doc.update(0.0);
	let chips = with_class(&doc, handle.root, "md-commit");
	let [chip] = chips[..] else {
		panic!("one commit chip: {chips:?}")
	};
	assert_eq!(attr(&doc, chip, "data-commit").as_deref(), Some("f474651040"));
	assert_eq!(attr(&doc, chip, "role").as_deref(), Some("link"));
	assert_eq!(attr(&doc, chip, "tabindex").as_deref(), Some("0"));
	assert_eq!(doc.text_content(chip), "f474651040");
	assert!(doc.attr(chip, "href").is_none());
	let [("svg", icon)] = elements(&doc, chip)[..] else {
		panic!("its icon first")
	};
	assert!(doc.has_class(icon, "ico") && doc.has_class(icon, "md-commit-ic"));
	assert!(elements(&doc, doc.parent(chip).unwrap()).contains(&("a", chip)), "a link, not code");

	// Both chips' text sits on the baseline of the prose around them (a
	// leading glyph has no baseline of its own to lend the chip).
	let p = doc.parent(chip).unwrap();
	let prose = doc.children(p)[0];
	let loc = with_class(&doc, handle.root, "md-loc")[0];
	let glyphs = doc.glyph_info(p);
	let baseline = |node: NodeId| {
		glyphs
			.iter()
			.find(|g| g.node == node)
			.map(|g| g.position.y)
			.expect("drawn")
	};
	for chip in [chip, loc] {
		let text = *doc.children(chip).last().unwrap();
		assert!(
			(baseline(text) - baseline(prose)).abs() < 0.01,
			"{} on {} beside prose on {}",
			doc.text_content(chip),
			baseline(text),
			baseline(prose)
		);
	}
	assert!(!doc.has_class(chip, "copyable"), "a click opens it rather than copying");
	assert_eq!(with_class(&doc, handle.root, "copyable").len(), 7, "the rest stay code");

	doc.set_state(body, Vec::<MarkdownAction>::new());
	doc.receive_action::<MarkdownAction>(body, |doc, node, action| {
		doc.state_mut::<Vec<MarkdownAction>>(node)
			.unwrap()
			.push(action.clone());
		true
	});
	click(&mut doc, chip);
	doc.focus(chip);
	doc.handle_input(InputEvent::KeyDown {
		key:      Key::Enter,
		mods:     Modifiers::default(),
		repeat:   false,
		physical: Default::default(),
	});
	let commit = || MarkdownAction::Commit(String::from("f474651040"));
	assert_eq!(doc.state::<Vec<MarkdownAction>>(body).unwrap().as_slice(), [commit(), commit()]);
	assert_eq!(*opened.borrow(), ["f474651040", "f474651040"]);
}

#[test]
fn diff_lines_drop_shared_indentation_and_unknown_numbers() {
	let src = "```diff a.rs\n@@ -1,4 +1,4 @@\n \t\tfn f() {\n-\t\t\told();\n+\t\t\tnew();\n \n \
	           \t\t}\n```\n\n```diff b.rs\n-\t\ttabs();\n+    spaces();\n```";
	let (doc, md) = mount(src);
	// Each unified line's indentation and text, as drawn.
	let lines = |diff: NodeId| -> Vec<String> {
		let unified = with_class(&doc, diff, "md-diff-unified")[0];
		with_class(&doc, unified, "md-dl")
			.into_iter()
			.map(|dl| {
				let part = |class| {
					with_class(&doc, dl, class)
						.first()
						.map_or_default(|&n| doc.text_content(n))
				};
				part("md-di") + &part("md-dt")
			})
			.collect()
	};
	let diffs = with_class(&doc, md, "md-diff");
	assert_eq!(lines(diffs[0]), ["fn f() {", "\told();", "\tnew();", "", "}"]);
	// Tabs against spaces share nothing: both keep their indentation.
	assert_eq!(lines(diffs[1]), ["\t\ttabs();", "    spaces();"]);
	// Without an `@@` header there are no numbers to give a column.
	let nonum: Vec<bool> = with_class(&doc, md, "md-diff-file")
		.into_iter()
		.map(|f| doc.has_class(f, "nonum"))
		.collect();
	assert_eq!(nonum, [false, true]);
}

/// A diff's line numbers stay on one line however many digits they have, in
/// both layouts, and side by side each half shows its own side's numbers.
#[test]
fn diff_line_numbers_of_any_width_stay_on_one_line() {
	for (old, new) in [(8, 9), (998, 1365), (99_998, 100_002)] {
		let src = format!("```diff a.rs\n@@ -{old},3 +{new},3 @@\n a();\n-b();\n+c();\n d();\n```");
		for (width, layout) in [(400.0, "md-diff-unified"), (1200.0, "md-diff-split")] {
			let (mut doc, md) = mount(&src);
			doc.set_viewport(width, 600.0, 1.0);
			doc.update(0.0);
			let shown = with_class(&doc, md, layout)[0];
			let numbers = with_class(&doc, shown, "md-dn");
			let one_line = doc.rect(with_class(&doc, shown, "md-dt")[0]).raw().h;
			assert!(one_line > 0.0, "{layout} is drawn at {width}px");
			for &n in &numbers {
				let text = doc.text_content(n);
				assert_eq!(doc.rect(n).raw().h, one_line, "{text} in {layout}");
			}
			let texts: Vec<_> = numbers.iter().map(|&n| doc.text_content(n)).collect();
			let expected = if layout == "md-diff-split" {
				vec![old, new, old + 1, new + 1, old + 2, new + 2]
			} else {
				vec![new, old + 1, new + 1, new + 2]
			};
			let expected: Vec<_> = expected.iter().map(ToString::to_string).collect();
			assert_eq!(texts, expected, "{layout}");
		}
	}
}

/// A diff of a file with a path colors both layouts' lines in its language:
/// a token a changed word cuts keeps its color on both sides of the cut,
/// a comment left open ends with its hunk, and no text changes.
#[test]
fn diffs_highlight_in_their_files_language() {
	let src = "```diff\n+++ b/dir/a b.rs\n@@ -1,2 +1,2 @@\n-let s = \"one two\";\n+let s = \"one \
	           six\";\n /* open\n@@ -40,1 +40,1 @@\n let y = 2;\n```\n\n```diff\n@@ -1 +1 @@\n-let \
	           a;\n+let b;\n```";
	let (mut doc, md) = mount_driver(src);
	let texts = |doc: &Document| -> Vec<String> {
		with_class(doc, md, "md-dt")
			.into_iter()
			.map(|n| doc.text_content(n))
			.collect()
	};
	let plain = texts(&doc);
	while stencil_highlight::settle() {
		doc.update(0.0);
		doc.run_callbacks();
	}
	assert_eq!(texts(&doc), plain, "colors change no text");
	let diffs = with_class(&doc, md, "md-diff");
	for layout in ["md-diff-unified", "md-diff-split"] {
		let shown = with_class(&doc, diffs[0], layout)[0];
		let strings: Vec<_> = with_class(&doc, shown, "md-dl")
			.into_iter()
			.filter(|&dl| !with_class(&doc, dl, "md-dw").is_empty())
			.map(|dl| {
				with_class(&doc, dl, "tk-string")
					.into_iter()
					.map(|n| doc.text_content(n))
					.collect::<String>()
			})
			.collect();
		assert_eq!(strings, ["one two", "one six"], "{layout}");
		let changed: Vec<_> = with_class(&doc, shown, "md-dw")
			.into_iter()
			.map(|n| doc.text_content(n))
			.collect();
		assert_eq!(changed, ["two", "six"], "{layout}");
		let after = *with_class(&doc, shown, "md-dt")
			.last()
			.expect("the last line");
		assert!(with_class(&doc, after, "tk-comment").is_empty(), "{layout}: hunks lex apart");
		assert!(!with_class(&doc, after, "tk-keyword").is_empty(), "{layout}");
	}
	assert!(
		with_class(&doc, diffs[1], "tk-keyword").is_empty(),
		"a diff without a path names no language"
	);
}

/// Copies a drag across the diff in `src` drawn `width` wide, from the
/// start of the first line's text in `layout` (`md-diff-unified` or
/// `md-diff-split`) to the end of the last's.
fn copied_diff(src: &str, width: f32, layout: &str) -> String {
	let (mut doc, md) = mount_driver(src);
	let errors = doc.add_sheet("select.css", ".md{user-select:text}");
	assert!(errors.is_empty(), "{errors:?}");
	doc.set_viewport(width, 600.0, 1.0);
	doc.update(0.0);
	let shown = with_class(&doc, md, layout)[0];
	let lines = with_class(&doc, shown, "md-dt");
	let (first, last) = (doc.rect(lines[0]).raw(), doc.rect(lines[lines.len() - 1]).raw());
	assert!(first.w > 0.0 && last.w > 0.0, "{layout} is drawn at {width}px");
	let (pointer, mods, button) = (Pointer::MOUSE, Modifiers::default(), PointerButton::Primary);
	let (x, y) = (first.x + 1.0, first.y + first.h / 2.0);
	doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	let (x, y) = (last.x + last.w - 1.0, last.y + last.h / 2.0);
	doc.handle_input(InputEvent::PointerMove { x, y, pointer, mods });
	doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
	selection_text(&doc)
}

/// A drag across a diff's lines copies their code: no line numbers and no
/// `+`/`-` signs, each line's indentation kept on its line and a blank line
/// kept as one.
#[test]
fn selected_diff_lines_copy_without_numbers_or_signs() {
	let src = "```diff a.rs\n@@ -1,4 +1,4 @@\n fn f() {\n-\told();\n+\tnew();\n \n }\n```";
	assert_eq!(copied_diff(src, 400.0, "md-diff-unified"), "fn f() {\n\told();\n\tnew();\n\n}");
}

/// Side by side, each side of a row copies as a line of its own, a blank
/// context line kept and a side without a line adding none.
#[test]
fn selected_split_diff_lines_copy_each_side_as_a_line() {
	let src =
		"```diff a.rs\n@@ -1,4 +1,5 @@\n a();\n-\told();\n+\tnew();\n \n+\tmore();\n b();\n```";
	assert_eq!(
		copied_diff(src, 1200.0, "md-diff-split"),
		"a();\na();\n\told();\n\tnew();\n\n\n\tmore();\nb();\nb();"
	);
}

#[test]
fn diff_layout_toggles_only_the_file_under_its_header() {
	let src = "```diff a.rs\n-a\n+b\n```\n\n```diff b.rs\n-c\n+d\n```";
	let (doc, md) = mount(src);
	assert!(with_class(&doc, md, "md-lay").is_empty());

	let mut doc = Document::new();
	setup(&mut doc);
	doc.set_viewport(1200.0, 600.0, 1.0);
	let body = doc.body();
	let view = MarkdownView::default()
		.source(src)
		.diff_layout_toggle(true)
		.mount(&mut doc, body);
	doc.update(0.0);
	let visible = |doc: &Document, class| {
		with_class(doc, view.root, class)
			.into_iter()
			.map(|el| {
				let style = &doc.node(el).style().computed;
				style.keyword(css::Property::Display) != Some(css::Keyword::None)
			})
			.collect::<Vec<_>>()
	};
	assert_eq!(visible(&doc, "md-diff-split"), [true, true]);
	assert_eq!(visible(&doc, "md-diff-unified"), [false, false]);

	let unified = with_class(&doc, view.root, "md-lay-u")[1];
	let split = with_class(&doc, view.root, "md-lay-s")[1];
	click(&mut doc, unified);
	assert_eq!(attr(&doc, unified, "aria-pressed").as_deref(), Some("true"));
	assert_eq!(visible(&doc, "md-diff-split"), [true, false]);
	assert_eq!(visible(&doc, "md-diff-unified"), [false, true]);

	click(&mut doc, split);
	assert_eq!(visible(&doc, "md-diff-split"), [true, true]);
	assert_eq!(visible(&doc, "md-diff-unified"), [false, false]);

	doc.set_viewport(600.0, 600.0, 1.0);
	doc.update(0.0);
	assert_eq!(visible(&doc, "md-diff-unified"), [true, true]);
	assert_eq!(visible(&doc, "md-lay"), [false, false]);
}

/// A file that only adds or only removes lines starts unified where side by
/// side fits, its toggle on unified; switching shows side by side.
#[test]
fn one_sided_diff_files_start_unified() {
	let src = "```diff a.rs\n a\n+b\n```\n\n```diff b.rs\n a\n-b\n```\n\n```diff c.rs\n-a\n+b\n```";
	let mut doc = Document::new();
	setup(&mut doc);
	doc.set_viewport(1200.0, 600.0, 1.0);
	let body = doc.body();
	let view = MarkdownView::default()
		.source(src)
		.diff_layout_toggle(true)
		.mount(&mut doc, body);
	doc.update(0.0);
	let visible = |doc: &Document, class| {
		with_class(doc, view.root, class)
			.into_iter()
			.map(|el| {
				let style = &doc.node(el).style().computed;
				style.keyword(css::Property::Display) != Some(css::Keyword::None)
			})
			.collect::<Vec<_>>()
	};
	assert_eq!(visible(&doc, "md-diff-split"), [false, false, true]);
	assert_eq!(
		visible(&doc, "md-lay"),
		[true, true, true],
		"side by side fits, so each file can switch"
	);
	let pressed = |doc: &Document, class| {
		with_class(doc, view.root, class)
			.into_iter()
			.map(|el| attr(doc, el, "aria-pressed").as_deref() == Some("true"))
			.collect::<Vec<_>>()
	};
	assert_eq!(pressed(&doc, "md-lay-u"), [true, true, false]);

	let split = with_class(&doc, view.root, "md-lay-s")[0];
	click(&mut doc, split);
	assert_eq!(visible(&doc, "md-diff-split"), [true, false, true]);
	assert_eq!(pressed(&doc, "md-lay-s"), [true, false, true]);
}

/// A file shows side by side only while each half holds its widest line
/// unwrapped, its tabs counted at the tab width (`--md-tab`).
#[test]
fn diff_files_split_only_while_their_lines_fit_a_half() {
	let src = format!(
		"```diff a.rs\n-a\n+b\n```\n\n```diff b.rs\n-{}\n+b\n```\n\n```diff c.rs\n-{}\n+{}y\n```",
		"x".repeat(100),
		"z".repeat(40),
		"\t".repeat(10),
	);
	let mut doc = Document::new();
	setup(&mut doc);
	doc.set_viewport(1200.0, 600.0, 1.0);
	let body = doc.body();
	let view = MarkdownView::default()
		.source(&src)
		.diff_layout_toggle(true)
		.mount(&mut doc, body);
	doc.update(0.0);
	let visible = |doc: &Document, class| {
		with_class(doc, view.root, class)
			.into_iter()
			.map(|el| {
				let style = &doc.node(el).style().computed;
				style.keyword(css::Property::Display) != Some(css::Keyword::None)
			})
			.collect::<Vec<_>>()
	};
	assert_eq!(visible(&doc, "md-diff-split"), [true, false, true]);
	assert_eq!(visible(&doc, "md-lay"), [true, false, true], "no toggle where only unified fits");

	let c = with_class(&doc, view.root, "md-diff")[2];
	doc.set_style(c, "--md-tab: 16");
	doc.update(0.0);
	assert_eq!(visible(&doc, "md-diff-split"), [true, false, false], "wider tabs outgrow a half");
}

/// A fence still streaming in shows unified with no toggle, whatever its
/// lines so far; once it closes it takes side by side where that fits.
#[test]
fn an_arriving_diff_fence_shows_unified_until_it_closes() {
	let streamed = |src: &str| {
		let mut doc = Document::new();
		setup(&mut doc);
		doc.set_viewport(1200.0, 600.0, 1.0);
		let body = doc.body();
		let root = MarkdownView::default()
			.source(src)
			.streaming(true)
			.diff_layout_toggle(true)
			.mount(&mut doc, body)
			.root;
		doc.update(0.0);
		(doc, root)
	};
	let shown = |(doc, root): &(Document, NodeId), class| {
		with_class(doc, *root, class).into_iter().any(|el| {
			doc.node(el)
				.style()
				.computed
				.keyword(css::Property::Display)
				!= Some(css::Keyword::None)
		})
	};
	let open = "```diff a.rs\n-a\n+b";
	let arriving = streamed(open);
	assert!(shown(&arriving, "md-diff-unified"));
	assert!(!shown(&arriving, "md-diff-split"), "no side by side while arriving");
	assert!(!shown(&arriving, "md-lay"), "no toggle while arriving");

	let closed = streamed(&format!("{open}\n```"));
	assert!(shown(&closed, "md-diff-split"), "side by side once closed");
	assert!(!shown(&closed, "md-diff-unified"));
}

#[test]
fn links_are_titled_with_their_target_under_their_own_title() {
	let (doc, root) = mount("[a](https://x.dev/a) [b](https://x.dev/b \"Bee\") [c](docs/c.md)");
	let titles: Vec<_> = elements(&doc, elements(&doc, root)[0].1)
		.into_iter()
		.map(|(_, n)| attr(&doc, n, "title"))
		.collect();
	assert_eq!(titles, [
		Some("https://x.dev/a".to_owned()),
		Some("Bee\nhttps://x.dev/b".to_owned()),
		Some("docs/c.md".to_owned())
	]);
}

#[test]
fn figures_open_only_when_handled_and_wait_for_their_closing_fence() {
	let src = "```mermaid\ngraph LR\nA-->B\n```\n\n```mermaid\ngraph LR\nC-->";
	let (doc, md) = mount(src);
	assert_eq!(with_class(&doc, md, "mfig").len(), 2);
	assert!(with_class(&doc, md, "mfig-open").is_empty(), "no handler, no Open button");

	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let view = MarkdownView::default().source(src).streaming(true);
	let mut handle = view.mount(&mut doc, body);
	assert_eq!(with_class(&doc, handle.root, "mfig").len(), 1, "the closed fence is a figure");
	let [code] = with_class(&doc, handle.root, "code")[..] else {
		panic!("the open fence is one code block")
	};
	assert_eq!(
		doc.text_content(with_class(&doc, code, "code-head")[0])
			.trim_end_matches("Copy"),
		"mermaid"
	);
	assert!(handle.holds_diagram());

	handle.set_streaming(false);
	handle.set_source(&mut doc, src);
	assert_eq!(with_class(&doc, handle.root, "mfig").len(), 2, "streaming over: a figure");
	assert!(!handle.holds_diagram());
}

#[test]
fn math_and_tikz_fences_draw_and_other_latex_stays_code() {
	let src = r"```math
a^2+b^2
```

```latex
d(x,x) = 0 \\
d(x,y) = d(y,x)
```

```latex
\documentclass{article}
\section{Intro}
```

```tikz
\draw[->] (0,0) -- (1,1) node[right] {$x$};
```

```tikz
\begin{axis}\addplot {x};\end{axis}
```";
	let (doc, md) = mount(src);
	assert_eq!(
		with_class(&doc, md, "math-display").len(),
		2,
		"the math fence and the LaTeX one of math"
	);
	let heads: Vec<String> = with_class(&doc, md, "code")
		.into_iter()
		.map(|code| {
			doc.text_content(with_class(&doc, code, "code-head")[0])
				.trim_end_matches("Copy")
				.to_owned()
		})
		.collect();
	assert_eq!(heads, ["latex", "tikz"], "document LaTeX and an axis picture stay code");
	let [fig] = with_class(&doc, md, "sfig")[..] else {
		panic!("one TikZ figure")
	};
	assert_eq!(doc.text_content(with_class(&doc, fig, "mfig-head")[0]), "tikz");
	let body = with_class(&doc, fig, "sfig-body")[0];
	assert!(elements(&doc, body).iter().any(|&(tag, _)| tag == "svg"), "the picture is drawn");

	// A fence still arriving is its code until it closes.
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let open = "```tikz\n\\draw (0,0) -- (1,1);";
	let view = MarkdownView::default().source(open).streaming(true);
	let mut handle = view.mount(&mut doc, body);
	assert!(with_class(&doc, handle.root, "sfig").is_empty());
	assert_eq!(with_class(&doc, handle.root, "code").len(), 1);
	assert!(handle.holds_diagram());
	handle.set_streaming(false);
	handle.set_source(&mut doc, &format!("{open}\n```"));
	assert_eq!(with_class(&doc, handle.root, "sfig").len(), 1, "closed: a figure");
}

#[test]
fn streamed_svg_keeps_its_ink_through_new_lines_cards_and_the_final_frame() {
	let gpu = Gpu::new().expect("GPU");
	let mut renderer = Renderer::new(&gpu);
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let mut source = String::from(
		"::::cards\n:::card First\n  ```svg\n  <svg viewBox=\"0 0 80 40\"><rect x=\"5\" y=\"15\" \
		 width=\"70\" height=\"10\" fill=\"lime\"/>",
	);
	let mut view = MarkdownView::default()
		.streaming(true)
		.source(&source)
		.mount(&mut doc, body);
	// Get the first line on screen. The next indented line forces Markdown
	// to join slices instead of borrowing the entire SVG from its source.
	for now in [0.0, 16.0] {
		doc.update(now);
		doc.scene(&gpu, &mut renderer);
		settle_figures();
	}
	let mut now = 500.0;
	for delta in [
		"\n",
		"  <line x1=\"5\" y1=\"30\"",
		" x2=\"75\" y2=\"30\" stroke=\"blue\" stroke-width=\"4\"/>",
		"\n  <rect width=\"50\"",
		" height=\"10\"/>",
		"\n</svg>\n```\n:::\n:::card Second\n```svg\n<svg viewBox=\"0 0 80 40\">",
		"<rect wid",
		"th=\"40\" height=\"40\"/>",
		"</svg>\n```\n:::\n::::",
		"",
	] {
		source.push_str(delta);
		view.set_streaming(!delta.is_empty());
		view.set_source(&mut doc, &source);
		// Check the first paint after each append, not a settled capture.
		now += 100.0;
		doc.update(now);
		let first = with_class(&doc, view.root, "md-card")[0];
		let center = doc
			.rect(with_class(&doc, first, "sfig-body")[0])
			.raw()
			.center();
		doc.scene(&gpu, &mut renderer);
		let (scene, fonts) = doc.last_frame();
		let image = renderer.render_to_image(&gpu, scene, fonts, 800, 600, 1.0, Rgba::WHITE);
		let pixel = image.pixel(center.x as u32, center.y as u32);
		assert!(pixel.0[1] > 240 && pixel.0[0] < 15, "after {delta:?}: {pixel:?}");
		settle_figures();
	}
}

#[test]
fn svg_fences_draw_as_they_stream_and_repair_a_broken_finish() {
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let drawing = |doc: &Document, root: NodeId| {
		let [fig] = with_class(doc, root, "sfig")[..] else {
			panic!("one figure")
		};
		let [body] = with_class(doc, fig, "sfig-body")[..] else {
			panic!("one figure body")
		};
		elements(doc, body)
			.into_iter()
			.find_map(|(tag, el)| (tag == "svg").then_some(el))
	};
	let open = "Look:\n\n```svg\n<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 300 100\"";
	let view = MarkdownView::default().source(open).streaming(true);
	let mut handle = view.mount(&mut doc, body);
	assert_eq!(drawing(&doc, handle.root), None, "nothing to draw before the root tag ends");

	let partial =
		format!("{open}>\n<rect width=\"30\" height=\"40\" fill=\"var(--accent)\"/>\n<g><ci");
	handle.set_source(&mut doc, &partial);
	doc.update(0.0);
	let svg = drawing(&doc, handle.root).expect("the partial figure draws");
	assert_eq!(
		doc.box_size(svg),
		stencil_ui::gfx::Size::new(300.0, 100.0),
		"sized by the root tag, as written"
	);

	// A finished source that does not parse as written draws from what its
	// repair makes of it: the tag the writer left open is closed.
	handle.set_streaming(false);
	handle.set_source(&mut doc, &format!("{partial}\n```"));
	doc.update(0.0);
	let svg = drawing(&doc, handle.root).expect("the repaired figure draws");
	assert_eq!(
		doc.box_size(svg),
		stencil_ui::gfx::Size::new(300.0, 100.0),
		"sized by the root tag, as written"
	);

	// A stray end tag is dropped, not turned into code.
	handle.set_source(
		&mut doc,
		"```svg\n<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 300 100\"><rect \
		 width=\"30\" height=\"40\"/></g></svg>\n```",
	);
	doc.update(0.0);
	assert!(with_class(&doc, handle.root, "code").is_empty(), "not code");
	let svg = drawing(&doc, handle.root).expect("the figure draws without its stray end tag");
	assert_eq!(doc.box_size(svg), stencil_ui::gfx::Size::new(300.0, 100.0));

	// What repair cannot make parse is still its code.
	handle.set_source(
		&mut doc,
		"```svg\n<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 300 100\"><g><rect \
		 width=\"30\"/></svg>\n```",
	);
	doc.update(0.0);
	assert!(with_class(&doc, handle.root, "sfig").is_empty());
	let [code] = with_class(&doc, handle.root, "code")[..] else {
		panic!("a source repair cannot make parse is one code block")
	};
	assert_eq!(
		doc.text_content(with_class(&doc, code, "code-head")[0])
			.trim_end_matches("Copy"),
		"svg"
	);

	// A wide figure shrinks to the column, keeping its aspect.
	let wide =
		"```svg\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"3000\" height=\"300\"/>\n```";
	handle.set_source(&mut doc, wide);
	doc.update(0.0);
	let svg = drawing(&doc, handle.root).expect("the finished figure draws");
	let stencil_ui::gfx::Size { w, h } = doc.box_size(svg);
	assert!(w < 800.0 && (w / h - 10.0).abs() < 0.01, "{w}×{h}");
}

/// Clicks the middle of laid-out element `el`.
fn click(doc: &mut Document, el: NodeId) {
	let rect = doc.rect(el).raw();
	let (x, y) = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
	let (button, pointer, mods) = (PointerButton::Primary, Pointer::MOUSE, Modifiers::default());
	doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
	doc.update(0.0);
}

/// A clicked code span's "Copied" chip stands 6px above the span's start,
/// wherever in its block the span is, positioned list items included.
#[test]
fn the_copied_chip_stands_above_the_clicked_code_span() {
	for i in 0..3 {
		let mut doc = Document::new();
		setup(&mut doc);
		let body = doc.body();
		let handle = MarkdownView::default()
			.source("Some words before `response` here.\n\n- A list item with `page/` and `x` in it")
			.copy_code(true)
			.mount(&mut doc, body);
		doc.update(0.0);
		let code = with_class(&doc, handle.root, "copyable")[i];
		click(&mut doc, code);
		// Past the chip's rise into place.
		doc.update(500.0);
		let chip = doc
			.children(code)
			.iter()
			.copied()
			.find(|&c| doc.node(c).pseudo.is_some())
			.expect("a chip");
		let (code, chip) = (doc.rect(code).raw(), doc.rect(chip).raw());
		assert!((chip.x - code.x).abs() <= 1.0, "{chip:?} over {code:?}");
		assert!((chip.y + chip.h + 6.0 - code.y).abs() <= 1.0, "{chip:?} over {code:?}");
	}
}

/// The Markdown a `<details>` folds can still be arriving: the summary
/// opens it over the paragraph as last drawn, not the ones it replaced.
#[test]
fn a_details_opens_while_the_paragraph_in_it_streams() {
	let mut doc = Document::new();
	setup(&mut doc);
	<stencil_markdown_view::Markdown as stencil_ui::Plugin>::install(&mut doc);
	let body = doc.body();
	let mut handle = MarkdownView::default()
		.source("<details>\n<summary>More</summary>\n\nHidden")
		.streaming(true)
		.mount(&mut doc, body);
	let details = handle.sections()[0].1;
	handle.append(&mut doc, " content");
	handle.append(&mut doc, " here");
	doc.update(0.0);
	assert_eq!(handle.sections()[0].1, details, "the details stays while its text streams");
	let [summary] = with_class(&doc, details, "md-summary")[..] else {
		panic!("one summary line");
	};
	click(&mut doc, summary);
	assert!(!doc.has_class(handle.sections()[1].1, "md-shut"), "the summary opens it");
}

/// GitHub's `<details><summary>…</summary>`, Markdown, `</details>` starts
/// closed, the Markdown between folded with it; its summary opens it and
/// shows that Markdown, and closes it again.
#[test]
fn details_spanning_blocks_fold_them_until_the_summary_opens_it() {
	let src = "<details>\n<summary>Click to expand</summary>\n\nHidden **content** \
	           here.\n\n</details>\n\nAfter.";
	let (mut doc, md) = mount_driver(src);
	let blocks = elements(&doc, md);
	let tags: Vec<&str> = blocks.iter().map(|&(t, _)| t).collect();
	assert_eq!(tags, ["div", "p", "div", "p"]);
	let (hidden, after) = (blocks[1].1, blocks[3].1);
	let [summary] = with_class(&doc, blocks[0].1, "md-summary")[..] else {
		panic!("one summary line");
	};
	assert_eq!(doc.text_content(summary), "Click to expand");
	assert!(doc.has_class(hidden, "md-shut"), "closed, as GitHub starts it");
	assert!(!doc.has_class(after, "md-shut"), "past its </details>");
	click(&mut doc, summary);
	assert!(!doc.has_class(hidden, "md-shut"), "the summary opens it");
	assert_eq!(attr(&doc, summary, "aria-expanded").as_deref(), Some("true"));
	click(&mut doc, summary);
	assert!(doc.has_class(hidden, "md-shut"), "and closes it");
}

/// A table with two prose columns draws each row as a record: the short
/// columns stay in the grid under their heads, the prose lists under the row
/// by its head, open until the row's first cell folds it. A table with one
/// prose column stays a grid.
/// A tab group shows its first panel; a click on another tab shows that
/// one instead, and the choice holds while the message streams on. A fold
/// starts closed and its summary opens it.
#[test]
fn tabs_switch_on_a_click_and_keep_the_choice_while_streaming() {
	// The group is the stream's last chunk: its closer re-renders it.
	let src = ":::details\nfolded\n:::\n\n:::tabs\n:::tab First\none\n:::\n:::tab\ntwo\n:::\n";
	let mut doc = Document::new();
	setup(&mut doc);
	<stencil_markdown_view::Markdown as stencil_ui::Plugin>::install(&mut doc);
	let body = doc.body();
	let mut handle = MarkdownView::default()
		.source(src)
		.streaming(true)
		.mount(&mut doc, body);
	doc.update(0.0);
	let shown = |doc: &Document| -> Vec<String> {
		with_class(doc, handle_root(doc), "md-tab-panel")
			.into_iter()
			.filter(|&p| doc.has_class(p, "on"))
			.map(|p| doc.text_content(p))
			.collect()
	};
	let tabs = with_class(&doc, handle.root, "md-tab");
	let labels: Vec<String> = tabs.iter().map(|&t| doc.text_content(t)).collect();
	assert_eq!(labels, ["First", "Tab 2"]);
	assert_eq!(shown(&doc), ["one"]);
	click(&mut doc, tabs[1]);
	assert_eq!(shown(&doc), ["two"]);
	assert_eq!(attr(&doc, tabs[1], "aria-selected").as_deref(), Some("true"));
	handle.append(&mut doc, ":::\n");
	doc.update(0.0);
	assert_eq!(shown(&doc), ["two"], "a re-render keeps the chosen tab");
	let [fold] = with_class(&doc, handle.root, "md-details")[..] else {
		panic!("one fold");
	};
	assert!(!doc.has_class(fold, "open"), "a fold starts closed");
	let [summary] = with_class(&doc, fold, "md-summary")[..] else {
		panic!("one summary line");
	};
	assert_eq!(doc.text_content(summary), "Details");
	click(&mut doc, summary);
	assert!(doc.has_class(fold, "open"), "its summary opens it");
}

/// The `.md` root of the only view mounted in `doc`.
fn handle_root(doc: &Document) -> NodeId {
	with_class(doc, doc.body(), "md")[0]
}

#[test]
fn prose_columns_fold_under_their_row() {
	let long = "word ".repeat(40);
	let src = format!(
		"| Class | Files | Cause | Fix |\n|---|---:|---|---|\n| Real | 2 | {long}| {long}|\n| \
		 Artifact | 1 | short | short |\n\n| Name | Notes |\n|---|---|\n| a | {long}|"
	);
	let (mut doc, md) = mount_driver(&src);
	let tables = with_class(&doc, md, "tbl");
	let [records, grid] = tables[..] else {
		panic!("two tables");
	};
	let texts = |doc: &Document, els: &[(&str, NodeId)]| {
		els.iter()
			.map(|&(_, el)| doc.text_content(el).trim().to_owned())
			.collect::<Vec<_>>()
	};
	let table = elements(&doc, records)[0].1;
	let groups = elements(&doc, table);
	let head = elements(&doc, groups[0].1)[0].1;
	assert_eq!(texts(&doc, &elements(&doc, head)), ["Class", "Files"]);
	assert_eq!(with_class(&doc, table, "md-rec").len(), 2, "a record per row");
	let rows = elements(&doc, groups[1].1);
	let [(_, sum), (_, det)] = rows[..] else {
		panic!("a summary row over a details row");
	};
	assert_eq!(texts(&doc, &elements(&doc, sum)), ["Real", "2"]);
	let list = elements(&doc, elements(&doc, det)[0].1)[0].1;
	let items = elements(&doc, list);
	let labels: Vec<_> = items
		.iter()
		.filter(|&&(tag, _)| tag == "dt")
		.copied()
		.collect();
	assert_eq!(texts(&doc, &labels), ["Cause", "Fix"]);
	assert!(doc.node(det).layout().has_box, "open at first");
	let first = elements(&doc, sum)[0].1;
	let grid_rows = with_class(&doc, grid, "md-rec");
	assert!(grid_rows.is_empty(), "one prose column keeps the grid");

	click(&mut doc, first);
	assert!(!doc.node(det).layout().has_box, "the first cell folds the details");
	assert_eq!(attr(&doc, sum, "aria-expanded").as_deref(), Some("false"));
	click(&mut doc, first);
	assert!(doc.node(det).layout().has_box, "and opens them again");
}

/// With sources on, a complete figure's Source toggle swaps its drawing for
/// its fence's code and back, its Copy copies that code and a click on its
/// drawing reports the figure; a figure still streaming offers none of them.
#[test]
fn complete_figures_toggle_copy_and_zoom() {
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 300 100\">\n<rect \
	           width=\"30\" height=\"40\"/>\n</svg>";
	let open = format!("```svg\n{svg}");
	let copied = Rc::new(RefCell::new(None));
	let zoomed = Rc::new(Cell::new(None));
	let view = MarkdownView::default()
		.source(open.as_str())
		.streaming(true)
		.sources(true)
		.on_copy({
			let copied = Rc::clone(&copied);
			move |_, text: &str| *copied.borrow_mut() = Some(text.to_owned())
		})
		.on_zoom({
			let zoomed = Rc::clone(&zoomed);
			move |_, fig| zoomed.set(Some(fig))
		});
	let mut handle = view.mount(&mut doc, body);
	for class in ["mfig-source", "mfig-copy", "mfig-zoom"] {
		assert!(with_class(&doc, handle.root, class).is_empty(), "no {class} while streaming");
	}

	handle.set_streaming(false);
	handle.set_source(&mut doc, &format!("{open}\n```"));
	doc.update(0.0);
	let [fig] = with_class(&doc, handle.root, "sfig")[..] else {
		panic!("one figure")
	};
	let [drawing] = with_class(&doc, fig, "sfig-body")[..] else {
		panic!("one drawing")
	};
	let [toggle] = with_class(&doc, fig, "mfig-source")[..] else {
		panic!("one Source toggle")
	};
	let [copy] = with_class(&doc, fig, "mfig-copy")[..] else {
		panic!("one Copy")
	};
	click(&mut doc, copy);
	assert_eq!(copied.borrow().as_deref(), Some(svg), "the fence's code, no closing newline");
	click(&mut doc, drawing);
	assert_eq!(zoomed.get(), Some(fig));

	click(&mut doc, toggle);
	assert_eq!(attr(&doc, toggle, "aria-pressed").as_deref(), Some("true"));
	let [code] = with_class(&doc, fig, "mfig-src")[..] else {
		panic!("the source view")
	};
	assert_eq!(doc.text_content(code), svg);
	assert!(doc.rect(code).raw().h > 0.0 && doc.rect(drawing).raw().h == 0.0, "the code stands in");

	click(&mut doc, toggle);
	assert_eq!(attr(&doc, toggle, "aria-pressed").as_deref(), Some("false"));
	assert!(doc.rect(code).raw().h == 0.0 && doc.rect(drawing).raw().h > 0.0, "the drawing is back");
}

/// Configures `doc` with a 600px-tall scroller in an 800×600 viewport.
fn init_scroller(doc: &mut Document) -> NodeId {
	setup(doc);
	let errors = doc.add_sheet("scroller.css", ".scroller{height:600px;overflow:auto}");
	assert!(errors.is_empty(), "{errors:?}");
	let scroller = doc.create(stencil_ui::Tag::Div);
	doc.add_class(scroller, "scroller");
	let body = doc.body();
	doc.append(body, scroller);
	scroller
}

/// A document with a 600px-tall scroller in an 800×600 viewport, to mount a
/// view in.
fn scrolled_doc() -> (Document, NodeId) {
	let mut doc = Document::new();
	let scroller = init_scroller(&mut doc);
	(doc, scroller)
}

/// Whether code line `line` (an inline span in a `span.md-lines` group) is
/// laid out: its group is not skipped, so it holds inline layout.
fn laid_out(doc: &Document, line: NodeId) -> bool {
	doc.parent(line)
		.is_some_and(|group| group_laid_out(doc, group))
}

/// Whether line group `group` lays its lines out (a skipped
/// `content-visibility: auto` box is a leaf without inline layout).
fn group_laid_out(doc: &Document, group: NodeId) -> bool {
	doc.node(group).layout().inline.is_some()
}

/// The code lines laid out under every line group.
fn laid_out_lines(doc: &Document) -> usize {
	doc.query_all(".md-lines")
		.expect("group selector")
		.into_iter()
		.filter(|&group| group_laid_out(doc, group))
		.map(|group| {
			doc.children(group)
				.iter()
				.filter(|&&c| matches!(doc.node(c).kind, NodeKind::Element(_)))
				.count()
		})
		.sum()
}

#[test]
fn streaming_code_keeps_its_colors_between_highlight_batches() {
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let mut source = String::from("```ts\nconst first = 1;\nconst second = 2");
	let mut handle = MarkdownView::default()
		.source(&source)
		.streaming(true)
		.mount(&mut doc, body);
	stencil_highlight::settle();
	doc.update(0.0);
	doc.run_callbacks();
	let root = handle.root;
	let keywords = |doc: &Document| {
		with_class(doc, root, "tk-keyword")
			.into_iter()
			.map(|el| doc.text_content(el))
			.filter(|text| text == "const")
			.collect::<Vec<_>>()
	};
	let before = keywords(&doc);
	assert_eq!(before, ["const", "const"]);
	for delta in ["0", ";\n", "const third = 3;", "\n```"] {
		source.push_str(delta);
		handle.set_source(&mut doc, &source);
		assert_eq!(
			keywords(&doc).get(..before.len()),
			Some(before.as_slice()),
			"visible keywords must not flash back to plain text on {delta:?}"
		);
	}
	stencil_highlight::settle();
	doc.update(0.0);
	doc.run_callbacks();
	assert_eq!(keywords(&doc), ["const", "const", "const"]);
	let code = with_class(&doc, handle.root, "code")[0];
	let pre = elements(&doc, code)[1].1;
	assert_eq!(doc.text_content(pre), "const first = 1;\nconst second = 20;\nconst third = 3;");
}

#[test]
fn streaming_code_updates_context_and_discards_obsolete_highlights() {
	let mut doc = Document::new();
	setup(&mut doc);
	let body = doc.body();
	let mut handle = MarkdownView::default()
		.source("```ts\n/*\nconst value = \"é\";")
		.streaming(true)
		.mount(&mut doc, body);
	let settle = |doc: &mut Document| {
		stencil_highlight::settle();
		doc.update(0.0);
		doc.run_callbacks();
	};
	settle(&mut doc);
	assert!(
		with_class(&doc, handle.root, "tk-comment")
			.iter()
			.any(|&el| doc.text_content(el).contains("const value"))
	);

	handle.set_source(&mut doc, "```ts\n// closed\nconst value = \"é\";");
	handle.set_source(&mut doc, "```ts\n// closed\nconst value = \"ê\";");
	settle(&mut doc);
	assert!(
		with_class(&doc, handle.root, "tk-keyword")
			.iter()
			.any(|&el| doc.text_content(el) == "const"),
		"changing an earlier line must re-highlight the unchanged following code"
	);
	handle.set_source(&mut doc, "```ts\n// closed\nconst value = \"ë\";");
	handle.set_source(&mut doc, "```text\n// closed\nconst value = \"latest\";");
	settle(&mut doc);
	let code = with_class(&doc, handle.root, "code")[0];
	let pre = elements(&doc, code)[1].1;
	assert_eq!(doc.text_content(pre), "// closed\nconst value = \"latest\";");
	assert!(with_class(&doc, handle.root, "tk-keyword").is_empty());
	assert!(with_class(&doc, handle.root, "tk-comment").is_empty());
	assert!(with_class(&doc, handle.root, "tk-string").is_empty());
}

/// Lines of a long code block.
fn numbered(prefix: &str, n: usize, sep: &str) -> String {
	(0..n)
		.map(|i| format!("{prefix}-{i:05}"))
		.collect::<Vec<_>>()
		.join(sep)
}

/// Reveals source byte `at` of `handle` as a find would: scrolls its source
/// element into view and lays out, again while that lays out a closer box
/// (a list item in a list that was skipped); returns the last element.
fn reveal(doc: &mut Document, handle: &MarkdownHandle, at: usize) -> NodeId {
	let mut el = handle.source_element(doc, at).expect("drawn source");
	for _ in 0..3 {
		doc.scroll_into_view(el, ScrollBlock::Start);
		doc.update(0.0);
		let next = handle.source_element(doc, at).expect("drawn source");
		if next == el {
			break;
		}
		el = next;
	}
	el
}

/// Whether the clip viewport shows part of `el` (an inline code line: of
/// its line group).
fn shown(doc: &Document, el: NodeId) -> bool {
	doc.inclusive_ancestors(el)
		.find(|&n| doc.node(n).layout().has_box)
		.and_then(|n| doc.visible_part(n))
		.is_some_and(|[top, bottom]| bottom > top)
}

#[test]
fn a_long_code_block_lays_out_only_the_line_groups_near_view() {
	let source = format!("```text\n{}\n```", numbered("line", 10_500, "\n"));
	let (mut doc, scroller) = scrolled_doc();
	let handle = MarkdownView::default()
		.source(&source)
		.mount(&mut doc, scroller);
	doc.update(0.0);
	let cold = laid_out_lines(&doc);
	assert!(cold > 0 && cold < 300, "bounded cold lines: {cold}");
	let groups = doc.query_all(".md-lines").expect("groups");
	assert_eq!(groups.len(), 10_500_usize.div_ceil(stencil_markdown_view::FENCE_GROUP));
	// A group never laid out stands in by its lines at kit's estimated
	// code line (21.25px).
	let far = groups[100];
	assert_eq!(doc.box_size(far).h, 64.0 * 21.25);
	assert!(!group_laid_out(&doc, far), "a far group lays out no lines");

	let at = source.find("line-09000").expect("match");
	let (bytes, line) = handle.source_row(at).expect("the line's row");
	assert!(bytes.contains(&at));
	assert_eq!(doc.text_content(line), "line-09000");
	assert!(!laid_out(&doc, line), "a far line is not laid out");
	assert_eq!(Some(reveal(&mut doc, &handle, at)), doc.parent(line), "its line group");
	assert!(laid_out(&doc, line) && shown(&doc, line), "revealed");
	assert!(laid_out_lines(&doc) < 300, "scrolling keeps the laid-out lines bounded");
	assert!(handle.visible_source(&doc).contains(&at));
	assert_eq!(handle.source(), source, "find/copy keep the complete source");
}

#[test]
fn list_items_and_table_rows_reveal_their_source() {
	let list = (0..10_500).fold(String::new(), |mut s, i| {
		writeln!(s, "- item-{i:05}").unwrap();
		s
	});
	let table = format!(
		"| Name | Value |\n|---|---|\n{}",
		(0..10_500).fold(String::new(), |mut s, i| {
			writeln!(s, "| row-{i:05} | {i} |").unwrap();
			s
		})
	);
	let nested = format!(
		"- outer\n{}",
		(0..10_500).fold(String::new(), |mut s, i| {
			writeln!(s, "  - nested-{i:05} **strong** [link](https://example.com/{i})").unwrap();
			s
		})
	);
	let lead = "Words.\n\n".repeat(40);
	for (source, tag, needle) in
		[(list, "li", "item-09000"), (table, "tr", "row-09000"), (nested, "li", "nested-09000")]
	{
		let source = format!("{lead}{source}");
		let (mut doc, scroller) = scrolled_doc();
		let handle = MarkdownView::default()
			.source(&source)
			.mount(&mut doc, scroller);
		doc.update(0.0);
		let at = source.find(needle).expect("match");
		let (bytes, row) = handle.source_row(at).expect("the row drawing the match");
		assert!(bytes.contains(&at));
		assert_eq!(doc.node(row).tag().map(|t| t.name()), Some(tag));
		assert!(doc.text_content(row).contains(needle));
		assert!(!doc.text_content(row).contains("outer"), "the innermost row");
		assert!(!shown(&doc, row));
		assert!(!handle.visible_source(&doc).contains(&at));
		assert_eq!(reveal(&mut doc, &handle, at), row);
		assert!(shown(&doc, row), "{needle} revealed");
		assert!(handle.visible_source(&doc).contains(&at));
	}
}

#[test]
fn fence_source_rows_stay_exact_after_crlf_normalization() {
	let source = format!("```text\r\n{}\r\n```", numbered("crlf", 10_500, "\r\n"));
	let (mut doc, scroller) = scrolled_doc();
	let handle = MarkdownView::default()
		.source(&source)
		.mount(&mut doc, scroller);
	doc.update(0.0);
	let at = source.find("crlf-09000").expect("match");
	let group = reveal(&mut doc, &handle, at);
	let (bytes, line) = handle
		.source_row(at)
		.expect("normalized row source mapping");
	assert_eq!(doc.parent(line), Some(group));
	assert!(bytes.contains(&at));
	assert!(doc.text_content(line).contains("crlf-09000"));
	assert!(laid_out(&doc, line));
	assert!(handle.visible_source(&doc).contains(&at));
	assert!(laid_out_lines(&doc) < 300);
}

#[test]
fn long_lists_keep_reference_links_and_task_positions() {
	let source: String = format!(
		"{}{}",
		(0..10_500).fold(String::new(), |mut s, i| {
			writeln!(s, "- [ ] [task-{i:05}][target]").unwrap();
			s
		}),
		"\n[target]: https://example.com/full \"Resolved\"\n"
	);
	let (mut doc, scroller) = scrolled_doc();
	let handle = MarkdownView::default()
		.source(&source)
		.mount(&mut doc, scroller);
	doc.update(0.0);
	let links = doc.query_all("li a").expect("links");
	assert_eq!(links.len(), 10_500);
	assert!(links.iter().all(|&node| {
		doc.attr(node, "href")
			.and_then(|v| v.text())
			.is_some_and(|v| v == "https://example.com/full")
	}));
	let row = reveal(&mut doc, &handle, source.find("task-09000").expect("match"));
	assert!(shown(&doc, row));
	assert!(doc.text_content(row).contains("task-09000"));
}

#[test]
fn code_copy_hands_over_the_complete_source() {
	use std::{cell::RefCell, rc::Rc};
	let code = numbered("line", 10_500, "\n");
	let copied = Rc::new(RefCell::new(String::new()));
	let capture = Rc::clone(&copied);
	let (mut doc, scroller) = scrolled_doc();
	let handle = MarkdownView::default()
		.source(format!("```text\n{code}\n```"))
		.on_copy(move |_, text| *capture.borrow_mut() = text.to_owned())
		.mount(&mut doc, scroller);
	doc.update(0.0);
	let button = with_class(&doc, handle.root, "code-copy")[0];
	let rect = doc.rect(button).raw();
	let (x, y) = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
	let pointer = Pointer::MOUSE;
	let mods = Modifiers::default();
	let button = PointerButton::Primary;
	doc.handle_input(InputEvent::PointerDown { x, y, button, clicks: 1, pointer, mods });
	doc.handle_input(InputEvent::PointerUp { x, y, button, pointer, mods });
	assert_eq!(*copied.borrow(), code);
}

#[test]
fn grouped_code_lines_stack_one_per_row_across_groups() {
	let code = (0..100)
		.map(|i| format!("let x{i} = {i};"))
		.collect::<Vec<_>>()
		.join("\n");
	let (mut doc, scroller) = scrolled_doc();
	let handle = MarkdownView::default()
		.source(format!("```rust\n{code}\n```"))
		.mount(&mut doc, scroller);
	doc.update(0.0);
	let groups = doc.query_all(".md-lines").expect("groups");
	assert_eq!(groups.len(), 2);
	let pre = doc.query_all("pre").expect("pre")[0];
	assert_eq!(doc.text_content(pre), code, "copy reads one line per row");
	// Where the groups meet, both are near the viewport.
	doc.set_scroll(scroller, 0.0, 1000.0);
	doc.update(0.0);
	assert!(
		groups.iter().all(|&group| group_laid_out(&doc, group)),
		"both groups are near the viewport"
	);
	// 64 lines then 36: the newline ending a group adds no row.
	let [a, b] = [groups[0], groups[1]].map(|group| doc.box_size(group).h);
	assert!(a > 0.0 && (a / 64.0 - b / 36.0).abs() < 0.5, "one row per line: {a} {b}");
	assert!(
		(doc.rect(groups[1]).raw().y - (doc.rect(groups[0]).raw().y + a)).abs() < 0.5,
		"the groups stack"
	);
	let _ = handle;
}

#[test]
fn a_streamed_fence_keeps_its_far_tail_lazy() {
	let source = format!(
		"```text\n{}",
		(0..10_500).fold(String::new(), |mut s, i| {
			writeln!(s, "stream-{i:05}").unwrap();
			s
		})
	);
	let (mut doc, scroller) = scrolled_doc();
	let mut handle = MarkdownView::default()
		.source(&source)
		.streaming(true)
		.mount(&mut doc, scroller);
	let appended = format!("{source}new-tail\n```");
	handle.set_source(&mut doc, &appended);
	doc.update(0.0);
	let at = appended.find("new-tail").expect("tail");
	let (_, tail) = handle.source_row(at).expect("the tail line");
	assert!(!laid_out(&doc, tail));
	assert_eq!(Some(reveal(&mut doc, &handle, at)), doc.parent(tail));
	assert!(laid_out(&doc, tail) && shown(&doc, tail));
	assert!(laid_out_lines(&doc) < 300);
}

#[test]
fn far_code_highlighting_keeps_multiline_context() {
	let source = format!(
		"```ts\n/*\n{}tail-comment\n*/\nconst after = 1;\n```",
		"comment line\n".repeat(10_500)
	);
	let (mut doc, scroller) = scrolled_doc();
	let mut handle = MarkdownView::default()
		.source(&source)
		.mount(&mut doc, scroller);
	let settle = |doc: &mut Document| {
		while stencil_highlight::settle() {
			doc.update(0.0);
			doc.run_callbacks();
		}
		doc.update(0.0);
		doc.run_callbacks();
	};
	settle(&mut doc);
	reveal(&mut doc, &handle, source.find("tail-comment").expect("match"));
	settle(&mut doc);
	let root = handle.root;
	let tail_comment = |doc: &Document| {
		with_class(doc, root, "tk-comment")
			.iter()
			.any(|&node| doc.text_content(node).contains("tail-comment"))
	};
	assert!(tail_comment(&doc), "the tail keeps the comment opened lines before");
	handle.set_source(&mut doc, &source.replace("const after = 1;", "const after = 10;"));
	assert!(tail_comment(&doc), "a source update keeps the colors before the new batch");
	assert!(
		with_class(&doc, handle.root, "tk-keyword")
			.iter()
			.any(|&node| doc.text_content(node) == "const")
	);
}

#[test]
fn code_blocks_highlight_in_the_background() {
	let (mut doc, md) =
		mount_driver("```ts\n/* one\ntwo */\nconst x = 1;\n```\n\n```nolang\nplain\n```");
	let pres = |doc: &Document| {
		with_class(doc, md, "code")
			.into_iter()
			.map(|c| elements(doc, c)[1].1)
			.collect::<Vec<_>>()
	};
	let [ts, plain] = pres(&doc)[..] else {
		panic!("two code blocks")
	};
	let lines = |doc: &Document, pre: NodeId| elements(doc, elements(doc, pre)[0].1);
	// Plain at mount: every line is a text-only span.
	assert!(
		lines(&doc, ts)
			.iter()
			.all(|&(_, l)| elements(&doc, l).is_empty())
	);
	assert!(stencil_highlight::settle(), "fills wait to apply");
	let now = doc.now;
	doc.update(now);
	doc.run_callbacks();
	assert!(!stencil_highlight::settle(), "one callback run applies every fill");
	let doc: &Document = &doc;
	assert_eq!(doc.text_content(ts), "/* one\ntwo */\nconst x = 1;");
	let [one, two, three] = lines(doc, ts)[..] else {
		panic!("three lines")
	};
	// The comment continues across lines: they parse as one text.
	for (_, line) in [one, two] {
		assert_eq!(with_class(doc, line, "tk-comment").len(), 1, "comment line");
	}
	assert!(!with_class(doc, three.1, "tk-keyword").is_empty(), "keyword line");
	assert!(
		lines(doc, plain)
			.iter()
			.all(|&(_, l)| elements(doc, l).is_empty()),
		"an unknown language stays plain"
	);
}

/// How far right of the document's left edge its leftmost glyph starts.
fn leftmost_glyph(src: &str) -> f32 {
	let (mut doc, md) = mount(src);
	doc.glyph_info(md)
		.iter()
		.map(|glyph| glyph.position.x)
		.reduce(f32::min)
		.expect("a drawn glyph")
}

/// Numbers of several digits start no further left than a single digit does,
/// so they stay inside whatever box holds the list.
#[test]
fn wide_list_numbers_stay_inside_the_list() {
	let list = |first: usize, last: usize| {
		(first..=last).fold(String::new(), |mut src, n| {
			let _ = writeln!(src, "{n}. item");
			src
		})
	};
	let single = leftmost_glyph(&list(1, 9));
	for (first, last) in [(1, 10), (98, 100), (9999, 10000)] {
		let wide = leftmost_glyph(&list(first, last));
		assert!(wide >= single - 0.5, "{last} starts at {wide}, a single digit at {single}");
	}
}

/// A list hangs its markers on the side its source prose reads from: code
/// blocks with their headers, inline code and commit chips do not decide.
#[test]
fn list_direction_comes_from_its_prose() {
	let rtl = |src: &str| {
		let (doc, md) = mount(src);
		!with_class(&doc, md, "rtl").is_empty()
	};
	assert!(rtl("- שלום abc"));
	assert!(rtl("- `f474651040` שלום."));
	assert!(rtl("1. ```sh\n   ls\n   ```\n\n   שלום."));
	assert!(rtl("- src/a.rs:4 שלום"));
	assert!(!rtl("- abc שלום"));
	assert!(!rtl("- `שלום` 12"));
}

#[test]
fn a_right_to_left_marker_does_not_reverse_a_fenced_command() {
	let (mut doc, md) = mount("1. שלום\n\n   ```text\n   --help\n   ```");
	let item = with_class(&doc, md, "li-t")[0];
	let li = doc.parent(item).unwrap();
	let marker = doc.children(li)[0];
	let pre = doc.query_all(".md pre").unwrap()[0];
	let line = doc.rect(item).raw();
	assert!(doc.rect(marker).raw().x >= line.right() - 1.0, "number on the right");
	let code = doc.glyph_info(pre);
	assert!(code.first().expect("command").position.x < line.w / 2.0);
	assert!(code.iter().map(|g| g.source.start).is_sorted(), "dashes before help");
}

/// Inline code keeps its own order inside a right-to-left list.
#[test]
fn inline_code_reads_left_to_right_in_a_right_to_left_list() {
	let (mut doc, md) = mount("- הריצו `--help` עכשיו");
	doc.add_sheet("markdown.css", stencil_markdown_view::SHEET.css);
	doc.update(0.0);
	let list = with_class(&doc, md, "rtl")[0];
	let glyphs = doc.glyph_info(list);
	let code: Vec<usize> = glyphs
		.iter()
		.filter(|g| doc.text_content(g.node) == "--help")
		.map(|g| g.source.start)
		.collect();
	assert_eq!(code, [0, 1, 2, 3, 4, 5], "source bytes in visual order");
}
