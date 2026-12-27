//! Which way Markdown reads: the first strong letter of its prose, taken from
//! the source tree rather than from what a view draws around it. The reader
//! and the editor both ask here, so a list hangs its markers on the same side
//! in either.

use unicode_bidi::{BidiClass, bidi_class};

#[cfg(feature = "editor")]
use crate::edit::model::{MarkAttrs, MarkType, Node};
use crate::{Block, Cell, Inline, location};

/// A host using `skip_bare_locations` draws the same locations out of plain
/// text.
fn text(s: &str, bare: bool) -> Option<bool> {
	let mut at = 0;
	while at < s.len() {
		if bare && let Some((_, end)) = location::bare(s, at) {
			at = end;
			continue;
		}
		let c = s[at..].chars().next()?;
		match bidi_class(c) {
			BidiClass::L => return Some(false),
			BidiClass::R | BidiClass::AL => return Some(true),
			_ => at += c.len_utf8(),
		}
	}
	None
}

/// Whether `block`'s prose reads right to left; `None` when it has none.
pub fn block(block: &Block<'_>) -> Option<bool> {
	let own = match block {
		Block::Heading { content, .. } | Block::Paragraph(content) => inlines(content),
		Block::Callout { title, .. } => inlines(title),
		Block::Details { summary, .. } => inlines(summary),
		Block::Table { head, rows, .. } => head
			.iter()
			.map(Vec::as_slice)
			.chain(rows.iter().flatten().filter_map(|cell| match cell {
				Cell::Inline(content) => Some(content.as_slice()),
				Cell::Severity { .. } => None,
			}))
			.find_map(inlines),
		_ => None,
	};
	own.or_else(|| {
		let mut found = None;
		block.for_each_nested(&mut |blocks| {
			found = found.or_else(|| blocks.iter().find_map(self::block));
		});
		found
	})
}

/// Whether the prose of `content` reads right to left.
fn inlines(content: &[Inline<'_>]) -> Option<bool> {
	content.iter().find_map(|inline| match inline {
		Inline::Text(t) => text(t, true),
		// A bare file location draws as code does.
		Inline::Link { content, internal: true, .. }
			if matches!(content.as_slice(), [Inline::Text(t)] if location(t).is_some()) =>
		{
			None
		},
		Inline::Link { content, .. } => match content.as_slice() {
			[Inline::Text(t)] => text(t, false),
			_ => inlines(content),
		},
		Inline::Note { content, .. }
		| Inline::Strong(content)
		| Inline::Em(content)
		| Inline::Del(content) => inlines(content),
		_ => None,
	})
}

/// The editor keeps a bare location as text with a link mark, not a code mark.
#[cfg(feature = "editor")]
pub fn linked_location(node: &Node) -> bool {
	let Some(mark) = node.marks().get(MarkType::Link) else {
		return false;
	};
	let MarkAttrs::Link { href, .. } = &mark.attrs else {
		return false;
	};
	href.split_once("#L").is_some_and(|(path, _)| {
		location(node.text_str()).is_some_and(|loc| &node.text_str()[loc.path] == path)
	})
}

/// Whether the prose of the editor's `node` reads right to left; `None` when
/// it has none.
#[cfg(feature = "editor")]
pub fn node(node: &Node) -> Option<bool> {
	if node.kind().is_code() || node.marks().has(MarkType::Code) || linked_location(node) {
		return None;
	}
	text(node.text_str(), false).or_else(|| node.content().iter().find_map(self::node))
}
