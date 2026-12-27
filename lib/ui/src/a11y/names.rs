//! Accessible names and descriptions (accname 1.2, as browsers compute them
//! for the elements stencil-ui supports).

use std::borrow::Cow;

use super::Names;
use crate::{
	AttrValue, Document, Node, NodeId, NodeKind, SvgElement, Tag,
	css::{Keyword, Property},
};

/// The same nonempty element ID used by [`Document::get_element_by_id`].
pub(super) fn id_of<'a>(n: &'a Node, names: &Names) -> Option<Cow<'a, str>> {
	n.tag()?;
	n.attr(names.id)?.text().filter(|id| !id.is_empty())
}

/// The `for` value of `<label>` `n`.
pub(super) fn label_for<'a>(n: &'a Node, names: &Names) -> Option<&'a str> {
	(n.tag() == Some(Tag::Label))
		.then(|| n.attr(names.for_).and_then(str_value))
		.flatten()
}

/// Whether `n`'s name or description reads other elements by id
/// (`aria-labelledby`, `aria-describedby`).
pub(super) fn refers(n: &Node, names: &Names) -> bool {
	n.attr(names.aria_labelledby).is_some() || n.attr(names.aria_describedby).is_some()
}

/// Scans `n`'s attributes once for an `id`, a `<label for>` target, and
/// whether it refers to other elements (`aria-labelledby`,
/// `aria-describedby`).
pub(super) fn scan_node_refs<'a>(
	n: &'a Node,
	names: &Names,
) -> (Option<Cow<'a, str>>, Option<&'a str>, bool) {
	let mut id = None;
	let mut label_for = None;
	let mut refers = false;
	let is_label = n.tag() == Some(Tag::Label);
	for (attr, value) in &n.attrs {
		if *value == AttrValue::Bool(false) {
			continue;
		}
		if *attr == names.id && n.tag().is_some() {
			id = value.text().filter(|id| !id.is_empty());
		} else if is_label && *attr == names.for_ {
			label_for = str_value(value);
		} else if *attr == names.aria_labelledby || *attr == names.aria_describedby {
			refers = true;
		}
	}
	(id, label_for, refers)
}

/// Whether `n`'s `aria-labelledby` or `aria-describedby` lists an id `hit`
/// accepts.
pub(super) fn refers_to(n: &Node, names: &Names, hit: impl Fn(&str) -> bool) -> bool {
	[names.aria_labelledby, names.aria_describedby]
		.into_iter()
		.filter_map(|attr| n.attr(attr).and_then(AttrValue::text))
		.any(|list| list.split_ascii_whitespace().any(&hit))
}

/// A `<label for>` names a field only with a nonempty string.
fn str_value(value: &AttrValue) -> Option<&str> {
	match value {
		AttrValue::Str(s) if !s.is_empty() => Some(s),
		_ => None,
	}
}

/// The trimmed attribute text, when non-empty.
pub(super) fn attr_text(n: &Node, name: crate::Atom) -> Option<Cow<'_, str>> {
	n.attr(name)
		.and_then(AttrValue::text)
		.filter(|text| !text.trim().is_empty())
}

/// Accname's flat string, normalized as its parts arrive. An inline child
/// needn't start a word, and whitespace at the very end isn't part of the name.
#[derive(Default)]
struct FlatText {
	value: String,
	space: bool,
}

impl FlatText {
	fn push(&mut self, text: &str) {
		if text.is_empty() {
			return;
		}
		let mut words = text.split_whitespace();
		if let Some(first) = words.next() {
			if !self.value.is_empty() && (self.space || text.starts_with(char::is_whitespace)) {
				self.value.push(' ');
			}
			self.value.push_str(first);
			for word in words {
				self.value.push(' ');
				self.value.push_str(word);
			}
		}
		self.space = text.ends_with(char::is_whitespace);
	}

	fn finish(self) -> Option<String> {
		(!self.value.is_empty()).then_some(self.value)
	}
}

/// `text` with whitespace runs collapsed to single spaces and trimmed.
pub(super) fn collapse(text: &str) -> String {
	let mut out = FlatText { value: String::with_capacity(text.len()), space: false };
	out.push(text);
	out.value
}

/// Whether element `n` and its subtree are hidden from the accessibility
/// tree (`display: none`, `visibility: hidden`, `aria-hidden`, `inert`).
pub(super) fn hidden(n: &Node, names: &Names) -> bool {
	let style = &n.style.computed;
	style.is(Property::Display, Keyword::None)
		|| matches!(style.keyword(Property::Visibility), Some(Keyword::Hidden | Keyword::Collapse))
		|| n.attr(names.inert).is_some()
		|| super::build::is_true(n.attr(names.aria_hidden))
}

/// The accessible name of `id`, optionally falling back to its subtree.
pub(super) fn name(
	doc: &Document,
	names: &Names,
	id: NodeId,
	from_content: bool,
) -> Option<String> {
	let n = doc.node(id);
	if let Some(name) = referenced(doc, names, n, names.aria_labelledby) {
		return Some(name);
	}
	if let Some(label) = attr_text(n, names.aria_label) {
		return Some(collapse(&label));
	}
	match n.tag() {
		Some(Tag::Img) => {
			if let Some(alt) = attr_text(n, names.alt) {
				return Some(collapse(&alt));
			}
		},
		Some(Tag::Input | Tag::Textarea) => return field_name(doc, names, id),
		Some(Tag::Svg) => {
			if let Some(title) = svg_metadata(doc, id, SvgElement::Title) {
				return Some(title);
			}
		},
		_ => {},
	}
	if from_content {
		let mut text = FlatText::default();
		content(doc, names, id, id, &mut text);
		if let Some(text) = text.finish() {
			return Some(text);
		}
	}
	attr_text(n, names.title).map(|title| collapse(&title))
}

/// Resolve ID lists as the walk encounters them, including references out
/// of the focused subtree. No other nodes need a reference prepass.
fn referenced(doc: &Document, names: &Names, n: &Node, attr: crate::Atom) -> Option<String> {
	let list = n.attr(attr).and_then(AttrValue::text)?;
	let mut text = FlatText::default();
	for target in list
		.split_ascii_whitespace()
		.filter_map(|id| doc.get_element_by_id(id))
	{
		let t = doc.node(target);
		text.space = true;
		if let Some(label) = attr_text(t, names.aria_label) {
			text.push(&label);
		} else if t.tag().is_some_and(Tag::is_text_field) {
			if !doc.is_secret(target) {
				text.push(&t.input.field().value);
			}
		} else if t.tag() == Some(Tag::Svg) {
			if let Some(title) = svg_metadata(doc, target, SvgElement::Title) {
				text.push(&title);
			}
		} else {
			content(doc, names, target, target, &mut text);
		}
	}
	text.finish()
}

/// A text field's name: its `<label>` (by `for`, else the enclosing one),
/// then `title`, then `placeholder`.
fn field_name(doc: &Document, names: &Names, field: NodeId) -> Option<String> {
	let n = doc.node(field);
	let label = id_of(n, names)
		.and_then(|id| doc.label_for(&id))
		.or_else(|| {
			doc.ancestors(field)
				.find(|&a| doc.node(a).tag() == Some(Tag::Label))
		});
	if let Some(label) = label {
		let mut text = FlatText::default();
		content(doc, names, label, field, &mut text);
		if let Some(text) = text.finish() {
			return Some(text);
		}
	}
	attr_text(n, names.title)
		.or_else(|| attr_text(n, names.placeholder))
		.map(|text| collapse(&text))
}

/// Appends the text of `node`'s visible content to `out` (accname's name
/// from content): text nodes, embedded names (`aria-label`, `alt`, a
/// field's value), a space around block-level elements; skips `skip` (the
/// field a `<label>` names).
fn content(doc: &Document, names: &Names, node: NodeId, skip: NodeId, out: &mut FlatText) {
	for &child in &doc.node(node).children {
		let c = doc.node(child);
		if c.pseudo.is_some() || child == skip {
			continue;
		}
		let tag = match &c.kind {
			NodeKind::Text(text) => {
				out.push(text);
				continue;
			},
			NodeKind::Element(tag) => *tag,
		};
		if doc.is_svg_content(child) || hidden(c, names) {
			continue;
		}
		let block = !matches!(
			c.style.computed.keyword(Property::Display),
			Some(Keyword::Inline | Keyword::InlineBlock | Keyword::Contents)
		);
		if block {
			out.space = true;
		}
		if let Some(label) = attr_text(c, names.aria_label) {
			out.push(&label);
		} else if tag == Tag::Img {
			if let Some(alt) = attr_text(c, names.alt) {
				out.push(&alt);
			}
		} else if tag.is_text_field() {
			if !doc.is_secret(child) {
				out.push(&c.input.field().value);
			}
		} else if tag == Tag::Svg {
			if let Some(title) = svg_metadata(doc, child, SvgElement::Title) {
				out.push(&title);
			}
		} else {
			content(doc, names, child, skip, out);
		}
		if block {
			out.space = true;
		}
	}
}

/// Text of the first matching direct descriptive child of an SVG element.
pub(super) fn svg_metadata(doc: &Document, id: NodeId, element: SvgElement) -> Option<String> {
	let child = doc
		.children(id)
		.iter()
		.copied()
		.find(|&child| doc.node(child).tag() == Some(Tag::SvgElement(element)))?;
	let text = collapse(&doc.text_content(child));
	(!text.is_empty()).then_some(text)
}

/// Accessible description: ARIA references and text before native metadata.
pub(super) fn description(
	doc: &Document,
	names: &Names,
	id: NodeId,
	name: Option<&str>,
) -> Option<String> {
	let n = doc.node(id);
	if let Some(text) = referenced(doc, names, n, names.aria_describedby) {
		return Some(text);
	}
	if let Some(text) = attr_text(n, names.aria_description) {
		return Some(collapse(&text));
	}
	if n.tag() == Some(Tag::Svg) {
		if let Some(desc) = svg_metadata(doc, id, SvgElement::Desc) {
			return Some(desc);
		}
		if let Some(title) =
			svg_metadata(doc, id, SvgElement::Title).filter(|title| Some(title.as_str()) != name)
		{
			return Some(title);
		}
	}
	attr_text(n, names.title)
		.map(|title| collapse(&title))
		.filter(|title| Some(title.as_str()) != name)
}

/// Whether `n` has an author-provided name (`aria-label`,
/// `aria-labelledby`, `title`).
pub(super) fn author_named(n: &Node, names: &Names) -> bool {
	attr_text(n, names.aria_label).is_some()
		|| n.attr(names.aria_labelledby).is_some()
		|| attr_text(n, names.title).is_some()
}
