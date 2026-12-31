//! What a document points at: the sources of its images and the
//! destinations of its links.

use crate::{Block, Cell, Inline, Options, TreeNode, parse, tag};

/// The sources of the images and the destinations of the links in Markdown
/// `src`, in no particular order and with repeats, escapes and entities
/// decoded. HTML's `<img>` and `<a>` count; code holds none.
pub fn targets(src: &str) -> Vec<String> {
	let mut out = Vec::new();
	blocks(&parse(src, &Options::default()).blocks, &mut out);
	out
}

/// Appends what `body` points at.
fn blocks(body: &[Block<'_>], out: &mut Vec<String>) {
	for block in body {
		match block {
			Block::Heading { content, .. }
			| Block::Paragraph(content)
			| Block::Callout { title: content, .. }
			| Block::Details { summary: content, .. } => inlines(content, out),
			Block::Tabs(panes) | Block::Columns(panes) | Block::Cards(panes) => {
				for pane in panes {
					inlines(&pane.title, out);
				}
			},
			Block::Stats { tiles, .. } => {
				for part in tiles.iter().flat_map(|t| [&t.from, &t.value, &t.label]) {
					inlines(part.as_deref().unwrap_or_default(), out);
				}
			},
			Block::Tree { nodes, .. } => labels(nodes, out),
			Block::Table { head, rows, .. } => {
				for cell in head {
					inlines(cell, out);
				}
				for cell in rows.iter().flatten() {
					if let Cell::Inline(content) = cell {
						inlines(content, out);
					}
				}
			},
			Block::Html(raw) => html(raw, out),
			_ => {},
		}
		block.for_each_nested(&mut |nested| blocks(nested, out));
	}
}

/// Appends what the labels of tree `nodes` point at.
fn labels(nodes: &[TreeNode<'_>], out: &mut Vec<String>) {
	for node in nodes {
		inlines(node.label.as_deref().unwrap_or_default(), out);
		labels(&node.children, out);
	}
}

/// Appends what inline `nodes` point at.
fn inlines(nodes: &[Inline<'_>], out: &mut Vec<String>) {
	for node in nodes {
		match node {
			Inline::Image { src, .. } => out.push(src.to_string()),
			Inline::Link { content, href, .. } => {
				out.push(href.to_string());
				inlines(content, out);
			},
			Inline::Strong(content)
			| Inline::Em(content)
			| Inline::Del(content)
			| Inline::Note { content, .. } => inlines(content, out),
			Inline::Html(raw) => html(raw, out),
			_ => {},
		}
	}
}

/// Appends what the `<img>` and `<a>` tags of `raw` HTML point at.
fn html(raw: &str, out: &mut Vec<String>) {
	let mut rest = raw;
	while let Some(at) = memchr::memchr(b'<', rest.as_bytes()) {
		rest = &rest[at..];
		if let Some(len) = tag::comment_len(rest) {
			rest = &rest[len..];
			continue;
		}
		let Some(len) = tag::tag_len(rest) else {
			rest = &rest[1..];
			continue;
		};
		let markup = &rest[..len];
		if let Some(img) = tag::img(markup) {
			out.push(img.src.into_owned());
		} else if tag::tag_name(markup).eq_ignore_ascii_case("a")
			&& let Some(href) = tag::attr(markup, "href")
		{
			out.push(href.trim().to_owned());
		}
		rest = &rest[len..];
	}
}

#[cfg(test)]
mod tests {
	use super::targets;

	#[test]
	fn every_image_and_link_is_found_and_code_and_comments_are_not() {
		let src = "# ![](head.png)\n\n- > **![](quote.png)** [t](link.png)\n\n![r][ref]\n\n| \
		           ![](th.png) |\n|---|\n| ![](td.png) |\n\n:::details \
		           ![](fold.png)\n![](a\\_b.png)\n:::\n\n<p align=\"center\"><img \
		           src=\"html.png\"></p>\n\n<!-- <img src=\"no.png\"> -->\n\n`![](no.png)` \
		           no.png\n\n```md\n![](no.png)\n```\n\n[ref]: ref.png\n[unused]: no.png\n";
		let mut found = targets(src);
		found.sort_unstable();
		assert_eq!(found, [
			"a_b.png",
			"fold.png",
			"head.png",
			"html.png",
			"link.png",
			"quote.png",
			"ref.png",
			"td.png",
			"th.png",
		]);
	}
}
