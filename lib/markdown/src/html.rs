//! The HTML flavor of copied Markdown.
//!
//! The copied source rendered as plain
//! semantic HTML, so pasting into mail or a document keeps headings,
//! emphasis, lists, links, tables and code. Math keeps its TeX (in a `code`
//! element with the delimiters), diagrams their source; raw HTML stays
//! escaped text, as the views show it, but for `<img>` tags, which are images
//! (their `width` / `height` kept).

use std::fmt::Write as _;

use crate::{
	Align, Block, Cell, Inline, LengthUnit, Options, StepStatus, StepsPart, TreeNode, parse,
};

/// The HTML rendering of Markdown `src`.
pub fn render(src: &str) -> String {
	let doc = parse(src, &Options::default());
	let mut out = String::with_capacity(src.len() * 2);
	blocks(&mut out, &doc.blocks);
	out
}

/// The HTML rendering of one parsed block (a table a view copies alone).
pub fn render_block(b: &Block<'_>) -> String {
	let mut out = String::new();
	block(&mut out, b);
	out
}

/// Appends `text` escaped.
fn esc(out: &mut String, text: &str) {
	for c in text.chars() {
		match c {
			'&' => out.push_str("&amp;"),
			'<' => out.push_str("&lt;"),
			'>' => out.push_str("&gt;"),
			'"' => out.push_str("&quot;"),
			c => out.push(c),
		}
	}
}

/// Appends a sequence of blocks in document order.
fn blocks(out: &mut String, body: &[Block<'_>]) {
	for b in body {
		block(out, b);
	}
}

/// Appends one block.
fn block(out: &mut String, b: &Block) {
	match b {
		Block::Heading { level, content, .. } => {
			let _ = write!(out, "<h{level}>");
			inlines(out, content);
			let _ = write!(out, "</h{level}>");
		},
		Block::Paragraph(content) => {
			out.push_str("<p>");
			inlines(out, content);
			out.push_str("</p>");
		},
		Block::List { start, items, tight, .. } => {
			let tag = if start.is_some() { "ol" } else { "ul" };
			match start {
				Some(n) if *n != 1 => {
					let _ = write!(out, "<ol start=\"{n}\">");
				},
				_ => {
					let _ = write!(out, "<{tag}>");
				},
			}
			for item in items {
				out.push_str("<li>");
				match item.task {
					Some(true) => out.push_str("<input type=\"checkbox\" checked disabled> "),
					Some(false) => out.push_str("<input type=\"checkbox\" disabled> "),
					None => {},
				}
				for (k, b) in item.blocks.iter().enumerate() {
					// A tight item's leading paragraph is inline text.
					match b {
						Block::Paragraph(content) if *tight && k == 0 => inlines(out, content),
						b => block(out, b),
					}
				}
				out.push_str("</li>");
			}
			let _ = write!(out, "</{tag}>");
		},
		Block::Callout { blocks: body, kind, title } => {
			let _ = write!(out, "<blockquote data-callout=\"{}\">", kind.class());
			out.push_str("<p><strong>");
			if title.is_empty() {
				esc(out, &kind.label());
			} else {
				inlines(out, title);
			}
			out.push_str("</strong></p>");
			blocks(out, body);
			out.push_str("</blockquote>");
		},
		Block::Details { summary, blocks: body } => {
			out.push_str("<details><summary>");
			if summary.is_empty() {
				esc(out, &crate::details_label());
			} else {
				inlines(out, summary);
			}
			out.push_str("</summary>");
			blocks(out, body);
			out.push_str("</details>");
		},
		// A static copy shows every panel in reading order, each under an
		// `<h4>` of its label; columns stack, a titled one under its title.
		Block::Tabs(panes) | Block::Columns(panes) | Block::Cards(panes) => {
			let tabs = matches!(b, Block::Tabs(_));
			for (i, pane) in panes.iter().enumerate() {
				if tabs || !pane.title.is_empty() {
					out.push_str("<h4>");
					if pane.title.is_empty() {
						esc(out, &crate::tab_label(i + 1));
					} else {
						inlines(out, &pane.title);
					}
					out.push_str("</h4>");
				}
				blocks(out, &pane.blocks);
			}
		},
		// Steps: an ordered list, each item led by its status glyph.
		Block::Steps(parts) => {
			let mut n = 0;
			for part in parts {
				let steps = match part {
					StepsPart::Block(b) => {
						block(out, b);
						continue;
					},
					StepsPart::Steps(steps) => steps,
				};
				let _ = write!(out, "<ol start=\"{}\">", n + 1);
				n += steps.len();
				for step in steps {
					let glyph = match step.status {
						StepStatus::Done => "✓",
						StepStatus::Failed => "✗",
						StepStatus::Pending => "○",
					};
					let _ = write!(out, "<li>{glyph} ");
					item_blocks(out, &step.blocks);
					out.push_str("</li>");
				}
				out.push_str("</ol>");
			}
		},
		// Stats: a list of `before → <strong>value</strong> (delta) label`.
		Block::Stats { before, tiles, after } => {
			blocks(out, before);
			if !tiles.is_empty() {
				out.push_str("<ul>");
				for tile in tiles {
					out.push_str("<li>");
					if let Some(from) = &tile.from {
						out.push_str("<s>");
						inlines(out, from);
						out.push_str("</s> → ");
					}
					if let Some(value) = &tile.value {
						out.push_str("<strong>");
						inlines(out, value);
						out.push_str("</strong>");
					}
					if let Some(delta) = tile.delta {
						let _ = write!(out, " ({})", delta_text(delta));
					}
					if let Some(label) = &tile.label {
						out.push(' ');
						inlines(out, label);
					}
					blocks(out, &tile.blocks);
					out.push_str("</li>");
				}
				out.push_str("</ul>");
			}
			blocks(out, after);
		},
		// A tree: nested lists.
		Block::Tree { before, nodes, after } => {
			blocks(out, before);
			tree(out, nodes);
			blocks(out, after);
		},
		// Copied as its source.
		Block::Diff { text, .. } => {
			out.push_str("<pre><code class=\"language-diff\">");
			esc(out, text);
			out.push_str("</code></pre>");
		},
		Block::Quote(body) => {
			out.push_str("<blockquote>");
			blocks(out, body);
			out.push_str("</blockquote>");
		},
		Block::Table { align, head, rows } => {
			out.push_str("<table>");
			if !head.is_empty() {
				out.push_str("<thead><tr>");
				for (k, cell) in head.iter().enumerate() {
					open_cell(out, "th", align.get(k).copied());
					inlines(out, cell);
					out.push_str("</th>");
				}
				out.push_str("</tr></thead>");
			}
			out.push_str("<tbody>");
			for row in rows {
				out.push_str("<tr>");
				for (k, cell) in row.iter().enumerate() {
					open_cell(out, "td", align.get(k).copied());
					match cell {
						Cell::Inline(content) => inlines(out, content),
						Cell::Severity { text, .. } => esc(out, text),
					}
					out.push_str("</td>");
				}
				out.push_str("</tr>");
			}
			out.push_str("</tbody></table>");
		},
		Block::Code { lang, text, .. } => {
			if lang.is_empty() {
				out.push_str("<pre><code>");
			} else {
				out.push_str("<pre><code class=\"language-");
				esc(out, lang);
				out.push_str("\">");
			}
			esc(out, text);
			out.push_str("</code></pre>");
		},
		Block::Mermaid { source, .. } => {
			out.push_str("<pre><code class=\"language-mermaid\">");
			esc(out, source);
			out.push_str("</code></pre>");
		},
		// Copied as its source, never as live markup.
		Block::Svg { source, .. } => {
			out.push_str("<pre><code class=\"language-svg\">");
			esc(out, source);
			out.push_str("</code></pre>");
		},
		Block::Math { tex } => {
			out.push_str("<pre><code class=\"language-math\">");
			esc(out, tex);
			out.push_str("</code></pre>");
		},
		Block::Html(html) => {
			out.push_str("<pre>");
			esc(out, html);
			out.push_str("</pre>");
		},
		Block::Rule => out.push_str("<hr>"),
	}
}

/// A list item's blocks: a leading paragraph inline.
fn item_blocks(out: &mut String, body: &[Block<'_>]) {
	for (k, b) in body.iter().enumerate() {
		match b {
			Block::Paragraph(content) if k == 0 => inlines(out, content),
			b => block(out, b),
		}
	}
}

/// Tree `nodes` as a nested list.
fn tree(out: &mut String, nodes: &[TreeNode<'_>]) {
	if nodes.is_empty() {
		return;
	}
	out.push_str("<ul>");
	for node in nodes {
		out.push_str("<li>");
		if let Some(label) = &node.label {
			inlines(out, label);
		}
		blocks(out, &node.blocks);
		tree(out, &node.children);
		blocks(out, &node.after);
		out.push_str("</li>");
	}
	out.push_str("</ul>");
}

/// A tile's change as drawn: `−95%` (U+2212) or `+12%`.
pub fn delta_text(pct: i64) -> String {
	if pct < 0 {
		format!("\u{2212}{}%", pct.unsigned_abs())
	} else {
		format!("+{pct}%")
	}
}

/// Opens a table cell with its column's alignment.
fn open_cell(out: &mut String, tag: &str, align: Option<Align>) {
	match align {
		Some(Align::Center) => {
			let _ = write!(out, "<{tag} style=\"text-align:center\">");
		},
		Some(Align::Right) => {
			let _ = write!(out, "<{tag} style=\"text-align:right\">");
		},
		_ => {
			let _ = write!(out, "<{tag}>");
		},
	}
}

/// Appends inline content.
fn inlines(out: &mut String, nodes: &[Inline]) {
	for n in nodes {
		match n {
			Inline::Text(t) => esc(out, t),
			Inline::SoftBreak => out.push(' '),
			Inline::Break => out.push_str("<br>"),
			Inline::Code { text, .. } => {
				out.push_str("<code>");
				esc(out, text);
				out.push_str("</code>");
			},
			Inline::Swatch { text, .. } => esc(out, text),
			Inline::Pill { pill, .. } => {
				let _ = write!(out, "<mark data-pill=\"{}\">", pill.name());
				esc(out, pill.label());
				out.push_str("</mark>");
			},
			Inline::Note { pill, content, .. } => {
				let _ = write!(out, "<mark data-pill=\"{}\"><b>", pill.name());
				esc(out, pill.label());
				out.push_str("</b>");
				inlines(out, content);
				out.push_str("</mark>");
			},
			Inline::Link { content, href, title, .. } => {
				out.push_str("<a href=\"");
				esc(out, href);
				out.push('"');
				if let Some(t) = title {
					out.push_str(" title=\"");
					esc(out, t);
					out.push('"');
				}
				out.push('>');
				inlines(out, content);
				out.push_str("</a>");
			},
			Inline::Image { alt, src, title, size, .. } => {
				out.push_str("<img src=\"");
				esc(out, src);
				out.push_str("\" alt=\"");
				esc(out, alt);
				out.push('"');
				if let Some(t) = title {
					out.push_str(" title=\"");
					esc(out, t);
					out.push('"');
				}
				// A px length as a bare number (HTML's own form), any other
				// with its CSS unit.
				for (name, len) in [("width", size.width), ("height", size.height)] {
					if let Some(len) = len {
						let _ = write!(out, " {name}=\"{}", len.value);
						if len.unit != LengthUnit::Px {
							out.push_str(len.unit.suffix());
						}
						out.push('"');
					}
				}
				out.push('>');
			},
			Inline::Strong(c) => wrap(out, "strong", c),
			Inline::Em(c) => wrap(out, "em", c),
			Inline::Del(c) => wrap(out, "del", c),
			Inline::Math { tex, display } => {
				out.push_str("<code class=\"math\">");
				out.push_str(if *display { "$$" } else { "$" });
				esc(out, tex);
				out.push_str(if *display { "$$" } else { "$" });
				out.push_str("</code>");
			},
			Inline::Html(h) => esc(out, h),
		}
	}
}

/// Appends `content` inside `tag`.
fn wrap(out: &mut String, tag: &str, content: &[Inline]) {
	let _ = write!(out, "<{tag}>");
	inlines(out, content);
	let _ = write!(out, "</{tag}>");
}

#[cfg(test)]
mod tests {
	use super::render;

	#[test]
	fn copied_markdown_keeps_its_structure_as_html() {
		assert_eq!(render("# A *b*"), "<h1>A <em>b</em></h1>");
		assert_eq!(
			render("- [x] **done** <tag>"),
			"<ul><li><input type=\"checkbox\" checked disabled> <strong>done</strong> \
			 &lt;tag&gt;</li></ul>"
		);
		assert_eq!(render("[l](http://x \"t\")"), "<p><a href=\"http://x\" title=\"t\">l</a></p>");
		assert_eq!(
			render("| a |\n|--:|\n| 1 |"),
			"<table><thead><tr><th style=\"text-align:right\">a</th></tr></thead><tbody><tr><td \
			 style=\"text-align:right\">1</td></tr></tbody></table>"
		);
	}

	#[test]
	fn copied_links_check_the_decoded_scheme() {
		assert_eq!(render("[a](f&#9;tp:x) [b](< ftp:x>) [c](&#1;ftp:x)"), "<p>a b c</p>");
		assert_eq!(render("[d](docs/a:b)"), "<p><a href=\"docs/a:b\">d</a></p>");
	}

	#[test]
	fn img_tags_copy_as_images_with_their_size() {
		assert_eq!(
			render("<img src=\"a.png\" alt=\"A\" width=\"50%\" HEIGHT=40px>"),
			"<p><img src=\"a.png\" alt=\"A\" width=\"50%\" height=\"40\"></p>"
		);
		assert_eq!(render("a <img src=b.png width=x> c"), "<p>a <img src=\"b.png\" alt=\"\"> c</p>");
	}
}
