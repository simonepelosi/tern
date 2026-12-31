//! A read-only XML 1.0 tree with namespace resolution and source byte ranges.
//!
//! The parser never opens external resources. It accepts a DOCTYPE with an
//! external identifier, but does not load it, validate against a DTD, or apply
//! DTD-provided attribute defaults. Internal general entities are opt-in.

mod write;

use std::{
	borrow::Cow,
	fmt, iter,
	ops::{ControlFlow, Range},
	ptr, str,
};

use stencil_hash::{HashMap, HashSet};
pub use write::{Escape, Escaped, Indent, Writer, escape, value};

/// The SVG namespace URI.
pub const SVG_NS: &str = "http://www.w3.org/2000/svg";
/// The `XLink` namespace URI.
pub const XLINK_NS: &str = "http://www.w3.org/1999/xlink";
/// The namespace URI implicitly bound to the `xml` prefix.
pub const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

const XMLNS_NS: &str = "http://www.w3.org/2000/xmlns/";
const ENTITY_DEPTH_LIMIT: usize = 16;
const ENTITY_BYTE_LIMIT: usize = 1024 * 1024;
const ROOT: NodeId = NodeId(0);

/// Limits and opt-ins for parsing a document.
#[derive(Clone, Copy, Debug)]
pub struct ParsingOptions {
	/// Allow internal DTD entity declarations and references.
	pub allow_dtd:              bool,
	/// Accept undeclared prefixes in legacy documents; such names have no
	/// resolved namespace. Namespace declarations are still validated.
	pub allow_unbound_prefixes: bool,
	/// Maximum number of nodes, including the synthetic document root.
	pub nodes_limit:            u32,
}

impl Default for ParsingOptions {
	fn default() -> Self {
		Self {
			allow_dtd:              false,
			allow_unbound_prefixes: false,
			nodes_limit:            1_000_000,
		}
	}
}

/// Why parsing failed. Positions are byte offsets in the original input.
#[derive(Debug, thiserror::Error)]
pub enum Error {
	/// The input does not match the XML grammar at this byte offset.
	#[error("invalid XML syntax at byte {0}")]
	InvalidSyntax(usize),
	/// An element opened at this byte offset was not closed.
	#[error("unclosed element at byte {0}")]
	UnclosedTag(usize),
	/// A closing tag does not match the currently open element.
	#[error("mismatched closing tag at byte {0}")]
	MismatchedClosingTag(usize),
	/// A character or entity reference is malformed or cannot be resolved.
	#[error("invalid character or entity reference at byte {0}")]
	InvalidReference(usize),
	/// The document declares an internal DTD entity while DTD entities are
	/// disabled.
	#[error("DTD entities are disabled at byte {0}")]
	DtdNotAllowed(usize),
	/// The DTD uses a parameter entity, which this parser does not expand.
	#[error("parameter entities are not supported at byte {0}")]
	UnsupportedParameterEntity(usize),
	/// Internal entity references exceeded the nesting or expansion budget.
	#[error("entity expansion limit exceeded at byte {0}")]
	EntityExpansionLimitExceeded(usize),
	/// Adding another node would exceed the configured node limit.
	#[error("XML node limit exceeded at byte {0}")]
	NodesLimitExceeded(usize),
	/// The input ended inside an XML construct or before the root element.
	#[error("unexpected end of XML input at byte {0}")]
	UnexpectedEof(usize),
	/// An element repeats an expanded attribute name or namespace declaration.
	#[error("duplicate XML attribute at byte {0}")]
	DuplicateAttribute(usize),
	/// A qualified name or namespace declaration uses an invalid prefix.
	#[error("invalid XML namespace prefix at byte {0}")]
	InvalidNamespacePrefix(usize),
	/// The input is this many bytes, more than the 4 GiB byte offsets reach.
	#[error("XML input of {0} bytes exceeds 4 GiB")]
	InputTooLarge(usize),
}

/// An index into the node arena of one document.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct NodeId(u32);

impl NodeId {
	/// The node’s zero-based index in document order, including the document
	/// node.
	#[inline]
	pub const fn index(self) -> usize {
		self.0 as usize
	}
}

/// A local XML name and its resolved namespace URI, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExpandedName<'a> {
	ns:   Option<&'a str>,
	name: &'a str,
}

impl<'a> ExpandedName<'a> {
	/// The name's resolved namespace URI.
	#[inline]
	pub const fn namespace(&self) -> Option<&'a str> {
		self.ns
	}

	/// The name without its optional namespace prefix.
	#[inline]
	pub const fn name(&self) -> &'a str {
		self.name
	}
}

/// The expanded name to match when finding an attribute.
#[derive(Clone, Copy, Debug)]
pub struct AttrLookup<'a>(Option<&'a str>, &'a str);

impl<'a> From<&'a str> for AttrLookup<'a> {
	#[inline]
	fn from(name: &'a str) -> Self {
		Self(None, name)
	}
}

impl<'a> From<(Option<&'a str>, &'a str)> for AttrLookup<'a> {
	#[inline]
	fn from((ns, name): (Option<&'a str>, &'a str)) -> Self {
		Self(ns, name)
	}
}

impl<'a> From<(&'a str, &'a str)> for AttrLookup<'a> {
	#[inline]
	fn from((ns, name): (&'a str, &'a str)) -> Self {
		Self(Some(ns), name)
	}
}

/// An attribute and its position in the original document.
#[derive(Clone, Copy)]
pub struct Attribute<'a, 'input> {
	doc:  &'a Document<'input>,
	data: &'a AttrData<'input>,
}

impl<'a> Attribute<'a, '_> {
	/// The attribute's resolved namespace URI, if any.
	#[inline]
	pub fn namespace(&self) -> Option<&'a str> {
		self.doc.namespace_uri(self.data.namespace)
	}

	/// The attribute's local name, without any prefix.
	#[inline]
	pub fn name(&self) -> &'a str {
		self.doc.name(self.data.name)
	}

	/// The normalized attribute value with references resolved.
	#[inline]
	pub fn value(&self) -> &'a str {
		as_str(&self.data.value)
	}

	/// The span from the attribute name through the closing quote.
	/// For markup from an entity, this is the source reference's span.
	#[inline]
	pub const fn range(&self) -> Range<usize> {
		self.data.span.range()
	}

	/// The source span of the value between, but excluding, the quotes.
	/// For markup from an entity, this is the source reference's span.
	#[inline]
	pub const fn range_value(&self) -> Range<usize> {
		self.data.value_span.range()
	}
}

/// A parsed XML document borrowing its original source.
pub struct Document<'input> {
	input:        &'input str,
	nodes:        Vec<NodeData<'input>>,
	attributes:   Vec<AttrData<'input>>,
	bindings:     Vec<Binding<'input>>,
	/// Names spelled by entity replacement text rather than the input.
	generated:    String,
	root_element: NodeId,
}

impl fmt::Debug for Document<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Document")
			.field("root_element", &self.root_element)
			.field("nodes", &self.nodes.len())
			.finish_non_exhaustive()
	}
}

impl<'input> Document<'input> {
	/// Parse XML with the default limits and internal DTD entities disabled.
	pub fn parse(text: &'input str) -> Result<Self, Error> {
		Self::parse_with_options(text, ParsingOptions::default())
	}

	/// Parse XML with the given limits and compatibility options.
	pub fn parse_with_options(text: &'input str, options: ParsingOptions) -> Result<Self, Error> {
		Parser::parse(text, options)
	}

	/// The original, unchanged input, including a leading BOM if present.
	#[inline]
	pub const fn input_text(&self) -> &'input str {
		self.input
	}

	/// The synthetic root containing the document element and outer misc nodes.
	#[inline]
	pub const fn root(&self) -> Node<'_, 'input> {
		Node { doc: self, id: ROOT }
	}

	/// The document's single top-level element.
	#[inline]
	pub const fn root_element(&self) -> Node<'_, 'input> {
		Node { doc: self, id: self.root_element }
	}

	/// The number of nodes, including the synthetic root.
	#[inline]
	pub const fn node_count(&self) -> usize {
		self.nodes.len()
	}

	/// All nodes in document order, starting with the synthetic root.
	#[inline]
	pub fn descendants(&self) -> impl Iterator<Item = Node<'_, 'input>> {
		self.root().descendants()
	}

	/// Get a node by its ID in this document.
	#[inline]
	pub fn get_node(&self, id: NodeId) -> Option<Node<'_, 'input>> {
		self
			.nodes
			.get(id.0 as usize)
			.map(|_| Node { doc: self, id })
	}

	#[inline]
	fn attributes<'a>(
		&'a self,
		range: Range<usize>,
	) -> impl ExactSizeIterator<Item = Attribute<'a, 'input>> + Clone + use<'a, 'input> {
		self.attributes[range]
			.iter()
			.map(move |data| Attribute { doc: self, data })
	}

	/// The full spelling of a stored name.
	#[inline]
	fn name(&self, name: Name) -> &str {
		self.name_from(name, name.start)
	}

	/// The part of a stored name after its prefix.
	#[inline]
	fn local(&self, name: Name) -> &str {
		self.name_from(name, name.local)
	}

	#[inline]
	fn name_from(&self, name: Name, start: u32) -> &str {
		let text = if name.generated {
			self.generated.as_str()
		} else {
			self.input
		};
		// SAFETY: `Parser::store_name` took `start..end` from `text` itself: in
		// bounds, with `start` at the name's start or right after its ASCII
		// colon, so both ends are char boundaries.
		unsafe { text.get_unchecked(start as usize..name.end as usize) }
	}

	#[inline]
	fn data(&self, id: NodeId) -> &NodeData<'input> {
		&self.nodes[id.0 as usize]
	}

	#[inline]
	fn namespace_uri(&self, namespace: Namespace) -> Option<&str> {
		match namespace {
			Namespace::None | Namespace::Unbound(_) => None,
			Namespace::Xml => Some(XML_NS),
			Namespace::Binding(index) => Some(as_str(&self.bindings[index as usize].uri)),
		}
	}

	fn resolve_prefix(&self, mut scope: Option<u32>, prefix: &str) -> Option<Namespace> {
		if prefix == "xml" {
			return Some(Namespace::Xml);
		}
		while let Some(index) = scope {
			let binding = &self.bindings[index as usize];
			if binding.prefix.as_deref() == Some(prefix) {
				return Some(Namespace::Binding(index));
			}
			scope = binding.prev;
		}
		None
	}
}

/// A lightweight handle to a node in a parsed document.
#[derive(Clone, Copy)]
pub struct Node<'a, 'input> {
	doc: &'a Document<'input>,
	id:  NodeId,
}

impl PartialEq for Node<'_, '_> {
	#[inline]
	fn eq(&self, other: &Self) -> bool {
		self.id == other.id && ptr::eq(self.doc, other.doc)
	}
}

impl Eq for Node<'_, '_> {}

impl fmt::Debug for Node<'_, '_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Node")
			.field("id", &self.id)
			.field("range", &self.range())
			.finish()
	}
}

impl<'a, 'input> Node<'a, 'input> {
	/// The node's ID within its document.
	#[inline]
	pub const fn id(&self) -> NodeId {
		self.id
	}

	/// The document this node belongs to.
	#[inline]
	pub const fn document(&self) -> &'a Document<'input> {
		self.doc
	}

	/// Whether this node is the synthetic document root.
	#[inline]
	pub fn is_root(&self) -> bool {
		self.id == ROOT
	}

	/// Whether this node is an XML element.
	#[inline]
	pub fn is_element(&self) -> bool {
		matches!(self.data().kind, Kind::Element(_))
	}

	/// Whether this node is character data, including CDATA sections.
	#[inline]
	pub fn is_text(&self) -> bool {
		matches!(self.data().kind, Kind::Text(_))
	}

	/// The element's expanded name, or an empty name for other nodes.
	#[inline]
	pub fn tag_name(&self) -> ExpandedName<'a> {
		if let Kind::Element(el) = &self.data().kind {
			ExpandedName { ns: self.doc.namespace_uri(el.namespace), name: self.doc.local(el.name) }
		} else {
			ExpandedName { ns: None, name: "" }
		}
	}

	/// The element's original qualified name, including any prefix, or an empty
	/// string for other nodes.
	#[inline]
	pub fn qualified_name(&self) -> &'a str {
		match &self.data().kind {
			Kind::Element(el) => self.doc.name(el.name),
			_ => "",
		}
	}

	/// Whether this is an element with the given case-sensitive local name.
	#[inline]
	pub fn has_tag_name(&self, name: &str) -> bool {
		matches!(&self.data().kind, Kind::Element(el) if self.doc.local(el.name) == name)
	}

	/// Find a normalized attribute value by its expanded name.
	/// A plain string matches an unnamespaced attribute.
	#[inline]
	pub fn attribute<'name>(&self, name: impl Into<AttrLookup<'name>>) -> Option<&'a str> {
		self.attribute_node(name).map(|a| a.value())
	}

	/// Find an attribute by its expanded name, retaining its source ranges.
	#[inline]
	pub fn attribute_node<'name>(
		&self,
		name: impl Into<AttrLookup<'name>>,
	) -> Option<Attribute<'a, 'input>> {
		let AttrLookup(ns, name) = name.into();
		if ns.is_none() {
			// Bound attribute prefixes never have an empty URI, so only
			// `Namespace::None` resolves to no namespace.
			return self
				.attributes()
				.find(|attr| attr.data.namespace == Namespace::None && attr.name() == name);
		}
		self.attributes().find(|attr| {
			attr.name() == name
				&& !matches!(attr.data.namespace, Namespace::Unbound(_))
				&& attr.namespace() == ns
		})
	}

	/// The element's attributes in input order, excluding namespace
	/// declarations.
	#[inline]
	pub fn attributes(
		&self,
	) -> impl ExactSizeIterator<Item = Attribute<'a, 'input>> + Clone + use<'a, 'input> {
		let range = match &self.data().kind {
			Kind::Element(el) => el.attribute_range(),
			_ => 0..0,
		};
		self.doc.attributes(range)
	}

	/// The value of a text or comment node, or an element's first child if text.
	#[inline]
	pub fn text(&self) -> Option<&'a str> {
		match &self.data().kind {
			Kind::Text(text) | Kind::Comment(text) => Some(as_str(text)),
			Kind::Element(_) => match &self.first_child()?.data().kind {
				Kind::Text(text) => Some(as_str(text)),
				_ => None,
			},
			_ => None,
		}
	}

	/// Concatenates direct text children in order, ignoring comments and
	/// nested elements. Borrows the value when there is only one text node.
	pub fn child_text(&self) -> Cow<'a, str> {
		let mut parts = self
			.children()
			.filter(Self::is_text)
			.filter_map(|node| node.text());
		let Some(first) = parts.next() else {
			return Cow::Borrowed("");
		};
		let Some(second) = parts.next() else {
			return Cow::Borrowed(first);
		};
		let mut out = String::with_capacity(first.len() + second.len());
		out.push_str(first);
		out.push_str(second);
		for part in parts {
			out.push_str(part);
		}
		Cow::Owned(out)
	}

	/// The full source span of this node, including markup and delimiters.
	/// Markup produced by an entity uses the source reference's span.
	#[inline]
	pub fn range(&self) -> Range<usize> {
		self.data().span.range()
	}

	/// The node's parent, including the synthetic root for outer nodes.
	#[inline]
	pub fn parent(&self) -> Option<Self> {
		(self.id != ROOT).then(|| Self { id: self.data().parent, ..*self })
	}

	/// The node's parent if it is an element.
	#[inline]
	pub fn parent_element(&self) -> Option<Self> {
		self.parent().filter(Self::is_element)
	}

	/// The first immediate child, of any node kind.
	#[inline]
	pub fn first_child(&self) -> Option<Self> {
		self
			.data()
			.last_child
			.link()
			.map(|_| Self { id: NodeId(self.id.0 + 1), ..*self })
	}

	/// The last immediate child, of any node kind.
	#[inline]
	pub fn last_child(&self) -> Option<Self> {
		self.data().last_child.link().map(|id| Self { id, ..*self })
	}

	/// The immediately preceding sibling, if any.
	#[inline]
	pub fn prev_sibling(&self) -> Option<Self> {
		self
			.data()
			.prev_sibling
			.link()
			.map(|id| Self { id, ..*self })
	}

	/// The immediately following sibling, if any.
	#[inline]
	pub fn next_sibling(&self) -> Option<Self> {
		let parent = self.parent()?;
		let end = self.data().subtree_end;
		(end <= parent.data().last_child.0).then_some(Self { id: NodeId(end), ..*self })
	}

	/// The closest preceding sibling that is an element.
	#[inline]
	pub fn prev_sibling_element(&self) -> Option<Self> {
		iter::successors(self.prev_sibling(), Self::prev_sibling).find(Self::is_element)
	}

	/// The closest following sibling that is an element.
	#[inline]
	pub fn next_sibling_element(&self) -> Option<Self> {
		iter::successors(self.next_sibling(), Self::next_sibling).find(Self::is_element)
	}

	/// Immediate children in document order.
	#[inline]
	pub fn children(&self) -> impl Iterator<Item = Self> + use<'a, 'input> {
		iter::successors(self.first_child(), Self::next_sibling)
	}

	/// This node and its ancestors, from this node to the synthetic root.
	#[inline]
	pub fn ancestors(&self) -> impl Iterator<Item = Self> + use<'a, 'input> {
		iter::successors(Some(*self), Self::parent)
	}

	/// This node and its descendants in document order.
	#[inline]
	pub fn descendants(&self) -> impl Iterator<Item = Self> + use<'a, 'input> {
		let node = *self;
		(node.id.0..node.data().subtree_end).map(move |id| Self { id: NodeId(id), ..node })
	}

	/// The namespace URI in scope for `prefix`, or the default for `None`.
	pub fn lookup_namespace_uri(&self, prefix: Option<&str>) -> Option<&'a str> {
		let element = self.ancestors().find_map(|node| match &node.data().kind {
			Kind::Element(el) => Some(el),
			_ => None,
		});
		let namespace = match prefix {
			Some(prefix) => self
				.doc
				.resolve_prefix(element.and_then(|el| el.scope), prefix)?,
			None => element?.default_namespace,
		};
		self.doc.namespace_uri(namespace)
	}

	#[inline]
	fn data(&self) -> &'a NodeData<'input> {
		self.doc.data(self.id)
	}
}

#[derive(Clone, Copy)]
struct Span {
	start: u32,
	end:   u32,
}

/// Refuses input whose byte offsets overflow [`Span`]'s `u32`s.
fn check_len(text: &str) -> Result<(), Error> {
	u32::try_from(text.len())
		.map(drop)
		.map_err(|_| Error::InputTooLarge(text.len()))
}

/// Counts `<` and `=` in `bytes`. Per 64-byte chunk the sums fit a `u8`, which
/// LLVM vectorizes; summing into `usize` byte by byte runs six times slower.
fn count_markup(bytes: &[u8]) -> (usize, usize) {
	let count = |chunk: &[u8], byte: u8| {
		chunk
			.iter()
			.fold(0u8, |sum, &b| sum.wrapping_add(u8::from(b == byte)))
	};
	let (chunks, rest) = bytes.as_chunks::<64>();
	let (mut tags, mut equals) = (usize::from(count(rest, b'<')), usize::from(count(rest, b'=')));
	for chunk in chunks {
		tags += usize::from(count(chunk, b'<'));
		equals += usize::from(count(chunk, b'='));
	}
	(tags, equals)
}

/// `Cow::deref` for the accessors: std's is not `#[inline]`, so across crates
/// every name, value and namespace read through it stays a call.
#[inline]
#[expect(clippy::ptr_arg, reason = "takes the Cow to match it without the Deref call")]
fn as_str<'a>(text: &'a Cow<'_, str>) -> &'a str {
	match text {
		Cow::Borrowed(text) => text,
		Cow::Owned(text) => text,
	}
}

impl Span {
	/// Positions fit a `u32`: [`Document::parse`] and [`RootTag::parse`] refuse
	/// longer input ([`Error::InputTooLarge`]).
	#[inline]
	const fn new(start: usize, end: usize) -> Self {
		Self { start: start as u32, end: end as u32 }
	}

	#[inline]
	const fn start(self) -> usize {
		self.start as usize
	}

	#[inline]
	const fn end(self) -> usize {
		self.end as usize
	}

	#[inline]
	const fn range(self) -> Range<usize> {
		self.start()..self.end()
	}
}

struct NodeData<'input> {
	kind:         Kind<'input>,
	span:         Span,
	/// The parent; the root's is itself.
	parent:       NodeId,
	/// The previous sibling, or [`ROOT`] for none: the root is never a sibling
	/// or a child, so it stands for "none" in both links ([`NodeId::link`]).
	prev_sibling: NodeId,
	last_child:   NodeId,
	subtree_end:  u32,
}

impl NodeId {
	/// A sibling or child link: `None` for the [`ROOT`] sentinel.
	#[inline]
	fn link(self) -> Option<Self> {
		(self != ROOT).then_some(self)
	}
}

enum Kind<'input> {
	Root,
	Element(Element),
	Text(Cow<'input, str>),
	Comment(Cow<'input, str>),
	ProcessingInstruction,
}

struct Element {
	name:              Name,
	namespace:         Namespace,
	default_namespace: Namespace,
	scope:             Option<u32>,
	attributes:        Range<u32>,
}

impl Element {
	/// This element's slice of [`Document::attributes`].
	#[inline]
	const fn attribute_range(&self) -> Range<usize> {
		self.attributes.start as usize..self.attributes.end as usize
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Namespace {
	None,
	Xml,
	Binding(u32),
	Unbound(u32),
}

struct Binding<'input> {
	prefix:   Option<Cow<'input, str>>,
	uri:      Cow<'input, str>,
	prev:     Option<u32>,
	shadowed: Option<u32>,
}

/// A name in [`Document::input`] or, when `generated`, in
/// [`Document::generated`]: 16 bytes where a `Cow` and its colon took 32.
#[derive(Clone, Copy)]
struct Name {
	start:     u32,
	/// Where the local part starts: `start` when the name has no prefix.
	local:     u32,
	end:       u32,
	generated: bool,
}

struct AttrData<'input> {
	/// The local name; the prefix is resolved into `namespace`.
	name:       Name,
	namespace:  Namespace,
	value:      Cow<'input, str>,
	span:       Span,
	value_span: Span,
}

struct RawAttribute<'input> {
	name:       QName<'input>,
	value:      Cow<'input, str>,
	span:       Span,
	value_span: Span,
}

struct QName<'input> {
	spelling: Cow<'input, str>,
	colon:    Option<u32>,
}

impl QName<'_> {
	#[inline]
	fn prefix(&self) -> Option<&str> {
		self.colon.map(|i| &as_str(&self.spelling)[..i as usize])
	}

	#[inline]
	fn local(&self) -> &str {
		&as_str(&self.spelling)[self.colon.map_or(0, |i| i as usize + 1)..]
	}

	fn is_namespace_declaration(&self) -> bool {
		matches!(
			(self.colon, self.spelling.as_bytes()),
			(None, b"xmlns") | (Some(5), [b'x', b'm', b'l', b'n', b's', b':', ..])
		)
	}
}

/// The document element's resolved name and attributes, without an XML node
/// arena.
pub struct RootTag<'input> {
	doc:     Document<'input>,
	element: Element,
}

impl<'input> RootTag<'input> {
	/// Parses and validates the prologue and the document element's opening tag.
	pub fn parse(text: &'input str) -> Result<Self, Error> {
		check_len(text)?;
		let options = ParsingOptions { allow_dtd: true, ..ParsingOptions::default() };
		let mut parser = Parser::new(text, options, Vec::new(), 0);
		let mut cursor = Cursor::original(text);
		parser.prologue(&mut cursor)?;
		let (element, ..) = parser.start_tag(&mut cursor, 0, None, Namespace::None)?;
		Ok(Self { doc: parser.doc, element })
	}

	/// [`Self::parse`] on the start of `bytes`, which may be cut anywhere
	/// (a partial buffer): reads a 512-byte head, then twice as much, until
	/// it holds the root's opening tag. `None` when `bytes` do not begin as
	/// well-formed XML, or end before the root's opening tag does.
	pub fn sniff(bytes: &'input [u8]) -> Option<Self> {
		const HEAD: usize = 512;
		let mut len = bytes.len().min(HEAD);
		loop {
			match Self::parse_prefix(&bytes[..len]) {
				ControlFlow::Break(root) => return root,
				ControlFlow::Continue(()) if len == bytes.len() => return None,
				ControlFlow::Continue(()) => len = len.saturating_mul(2).min(bytes.len()),
			}
		}
	}

	/// The root's opening tag from `head`, the first bytes of a document:
	/// `Continue` when it may lie past `head`'s end (read more and call again),
	/// `Break(None)` when the document is not XML or is malformed before it.
	/// Only `head`'s valid UTF-8 prefix is read; a character cut at its end
	/// waits for more bytes.
	pub fn parse_prefix(head: &'input [u8]) -> ControlFlow<Option<Self>> {
		let (text, invalid) = match str::from_utf8(head) {
			Ok(text) => (text, false),
			Err(error) => (
				str::from_utf8(&head[..error.valid_up_to()]).expect("the valid UTF-8 prefix"),
				error.error_len().is_some(),
			),
		};
		let markup = text
			.strip_prefix('\u{feff}')
			.unwrap_or(text)
			.trim_start_matches([' ', '\t', '\n', '\r']);
		if !markup.is_empty() && !markup.starts_with('<') {
			return ControlFlow::Break(None);
		}
		// Try only through a greater-than sign so a partly read tag name does
		// not look like a malformed namespace prefix, or a partial DOCTYPE
		// like a tag.
		if let Some(end) = text.rfind('>') {
			match Self::parse(&text[..=end]) {
				Ok(root) => return ControlFlow::Break(Some(root)),
				Err(Error::UnexpectedEof(_)) => {},
				Err(_) => return ControlFlow::Break(None),
			}
		}
		if invalid {
			return ControlFlow::Break(None);
		}
		ControlFlow::Continue(())
	}

	/// Returns the resolved name used to identify the document type.
	pub fn tag_name(&self) -> ExpandedName<'_> {
		ExpandedName {
			ns:   self.doc.namespace_uri(self.element.namespace),
			name: self.doc.local(self.element.name),
		}
	}

	/// The root's original qualified name, including any prefix.
	pub fn qualified_name(&self) -> &str {
		self.doc.name(self.element.name)
	}

	/// Iterates over the root element's attributes, excluding namespace
	/// declarations.
	pub fn attributes(&self) -> impl ExactSizeIterator<Item = Attribute<'_, 'input>> + '_ {
		self.doc.attributes(self.element.attribute_range())
	}

	/// Finds the normalized value of an unnamespaced attribute on the root.
	pub fn attribute(&self, name: &str) -> Option<&str> {
		self.doc.attributes[self.element.attribute_range()]
			.iter()
			.find(|attr| matches!(attr.namespace, Namespace::None) && self.doc.name(attr.name) == name)
			.map(|attr| attr.value.as_ref())
	}
}

struct Parser<'input> {
	doc:              Document<'input>,
	options:          ParsingOptions,
	current:          NodeId,
	pending:          Vec<RawAttribute<'input>>,
	active_prefixes:  HashMap<Cow<'input, str>, u32>,
	unbound_prefixes: HashMap<Cow<'input, str>, u32>,
	entities:         HashMap<&'input str, Option<Span>>,
	entity_bytes:     usize,
}

impl<'input> Parser<'input> {
	fn new(
		text: &'input str,
		options: ParsingOptions,
		nodes: Vec<NodeData<'input>>,
		attribute_capacity: usize,
	) -> Self {
		Self {
			doc: Document {
				input: text,
				nodes,
				attributes: Vec::with_capacity(attribute_capacity),
				bindings: Vec::new(),
				generated: String::new(),
				root_element: ROOT,
			},
			options,
			current: ROOT,
			pending: Vec::with_capacity(attribute_capacity.min(8)),
			active_prefixes: HashMap::default(),
			unbound_prefixes: HashMap::default(),
			entities: HashMap::default(),
			entity_bytes: 0,
		}
	}

	fn parse(text: &'input str, options: ParsingOptions) -> Result<Document<'input>, Error> {
		check_len(text)?;
		if options.nodes_limit == 0 {
			return Err(Error::NodesLimitExceeded(0));
		}
		// One vectorized pass sizes both arenas so typical documents do not
		// reallocate: every node but the root starts at or right before a `<`,
		// and every attribute has an `=`. Text may hold any number of `=`, so
		// the node capacity bounds the attributes too.
		let (tags, equals) = count_markup(text.as_bytes());
		let node_capacity = (2 * tags + 2).min(options.nodes_limit as usize);
		let attribute_capacity = equals.min(node_capacity.saturating_mul(4));
		let mut nodes = Vec::with_capacity(node_capacity);
		nodes.push(NodeData {
			kind:         Kind::Root,
			span:         Span::new(0, text.len()),
			parent:       ROOT,
			prev_sibling: ROOT,
			last_child:   ROOT,
			subtree_end:  1,
		});
		let mut parser = Self::new(text, options, nodes, attribute_capacity);
		let mut cursor = Cursor::original(text);
		parser.prologue(&mut cursor)?;
		parser.doc.root_element = parser.start_element(&mut cursor, 0)?;
		while parser.current != ROOT {
			if cursor.bytes().is_empty() {
				return Err(Error::UnclosedTag(parser.doc.data(parser.current).span.start()));
			}
			parser.content(&mut cursor, ROOT, 0)?;
		}
		parser.misc(&mut cursor)?;
		if !cursor.bytes().is_empty() {
			return Err(Error::InvalidSyntax(cursor.position()));
		}
		parser.doc.nodes[0].subtree_end = parser.doc.nodes.len() as u32;
		Ok(parser.doc)
	}

	fn prologue(&mut self, cursor: &mut Cursor<'input, '_>) -> Result<(), Error> {
		cursor.eat(b"\xef\xbb\xbf");
		if let [b'<', b'?', b'x', b'm', b'l', next, ..] = cursor.bytes()
			&& xml_space(*next)
		{
			cursor.pos += 5;
			cursor.xml_declaration()?;
		}
		self.misc(cursor)?;
		if cursor.eat(b"<!DOCTYPE") {
			self.doctype(cursor)?;
			self.misc(cursor)?;
		}
		Ok(())
	}

	fn push(&mut self, kind: Kind<'input>, span: Span) -> Result<NodeId, Error> {
		let index = self.doc.nodes.len() as u32;
		if index == self.options.nodes_limit {
			return Err(Error::NodesLimitExceeded(span.start()));
		}
		let id = NodeId(index);
		let parent = &mut self.doc.nodes[self.current.0 as usize];
		let prev_sibling = std::mem::replace(&mut parent.last_child, id);
		self.doc.nodes.push(NodeData {
			kind,
			span,
			parent: self.current,
			prev_sibling,
			last_child: ROOT,
			subtree_end: index + 1,
		});
		Ok(id)
	}

	fn misc(&mut self, cursor: &mut Cursor<'input, '_>) -> Result<(), Error> {
		loop {
			cursor.space();
			let start = cursor.pos;
			let comment = match cursor.bytes() {
				[b'<', b'?', ..] => {
					cursor.pos += 2;
					cursor.processing_instruction()?;
					None
				},
				[b'<', b'!', b'-', b'-', ..] => {
					cursor.pos += 4;
					Some(cursor.comment()?)
				},
				_ => return Ok(()),
			};
			if !self.doc.nodes.is_empty() {
				let kind = comment.map_or(Kind::ProcessingInstruction, |(text, mode)| {
					Kind::Comment(cursor.normalized(text, mode))
				});
				self.push(kind, cursor.source_span(start, cursor.pos))?;
			}
		}
	}

	fn start_element(
		&mut self,
		cursor: &mut Cursor<'input, '_>,
		depth: usize,
	) -> Result<NodeId, Error> {
		let (inherited, default_namespace) = match &self.doc.data(self.current).kind {
			Kind::Element(el) => (el.scope, el.default_namespace),
			_ => (None, Namespace::None),
		};
		let (element, span, empty) = self.start_tag(cursor, depth, inherited, default_namespace)?;
		let scope = element.scope;
		let id = self.push(Kind::Element(element), span)?;
		if empty {
			self.leave_scope(scope, inherited);
		} else {
			self.current = id;
		}
		Ok(id)
	}

	fn start_tag(
		&mut self,
		cursor: &mut Cursor<'input, '_>,
		depth: usize,
		inherited: Option<u32>,
		mut default_namespace: Namespace,
	) -> Result<(Element, Span, bool), Error> {
		let start = cursor.pos;
		cursor.expect_byte(b'<')?;
		let name = cursor.qname()?;
		let mut first_declaration = None;
		let empty = loop {
			let space = cursor.space();
			match cursor.byte() {
				Some(b'>') => {
					cursor.pos += 1;
					break false;
				},
				Some(b'/') if cursor.eat(b"/>") => break true,
				_ if !space => return Err(cursor.syntax()),
				_ => {},
			}
			let attr_start = cursor.pos;
			let name = cursor.qname()?;
			cursor.space();
			cursor.expect_byte(b'=')?;
			cursor.space();
			let (quoted, clean) = cursor.scan_quoted::<true>()?;
			let value = if clean {
				cursor.value(quoted)
			} else {
				self.attribute_value(cursor, quoted, depth)?
			};
			if first_declaration.is_none() && name.is_namespace_declaration() {
				first_declaration = Some(self.pending.len());
			}
			self.pending.push(RawAttribute {
				name,
				value,
				span: cursor.source_span(attr_start, cursor.pos),
				value_span: cursor.source_span(quoted.start(), quoted.end()),
			});
		};
		let span = cursor.source_span(start, cursor.pos);
		let mut scope = inherited;
		let mut pending = std::mem::take(&mut self.pending);
		if let Some(first) = first_declaration {
			let first_binding = self.doc.bindings.len() as u32;
			let mut declared_default = false;
			for attr in &mut pending[first..] {
				if !attr.name.is_namespace_declaration() {
					continue;
				}
				let default = attr.name.colon.is_none();
				if default && std::mem::replace(&mut declared_default, true) {
					return Err(Error::DuplicateAttribute(attr.span.start()));
				}
				let index = self.bind(first_binding, scope, attr)?;
				scope = Some(index);
				if default {
					default_namespace = if self.doc.bindings[index as usize].uri.is_empty() {
						Namespace::None
					} else {
						Namespace::Binding(index)
					};
				}
			}
		}
		let namespace = self.namespace(&name, default_namespace, span.start())?;
		let first_attr = self.doc.attributes.len();
		#[expect(clippy::iter_with_drain, reason = "reuses the scratch Vec capacity")]
		for attr in pending.drain(..) {
			if first_declaration.is_some() && attr.name.is_namespace_declaration() {
				continue;
			}
			let namespace = self.namespace(&attr.name, Namespace::None, attr.span.start())?;
			let name = self.store_name(attr.name.local(), None);
			self.doc.attributes.push(AttrData {
				name,
				namespace,
				value: attr.value,
				span: attr.span,
				value_span: attr.value_span,
			});
		}
		self.pending = pending;
		let attributes = first_attr as u32..self.doc.attributes.len() as u32;
		self.check_attributes(first_attr..self.doc.attributes.len())?;
		let name = self.store_name(as_str(&name.spelling), name.colon);
		Ok((Element { name, namespace, default_namespace, scope, attributes }, span, empty))
	}

	#[inline]
	fn namespace(
		&mut self,
		name: &QName<'input>,
		default: Namespace,
		pos: usize,
	) -> Result<Namespace, Error> {
		match name.prefix() {
			None => Ok(default),
			Some(_) => self.prefixed_namespace(name, pos),
		}
	}

	fn prefixed_namespace(&mut self, name: &QName<'input>, pos: usize) -> Result<Namespace, Error> {
		let prefix = name.prefix().unwrap();
		if prefix == "xml" {
			return Ok(Namespace::Xml);
		}
		if let Some(&index) = self.active_prefixes.get(prefix) {
			return Ok(Namespace::Binding(index));
		}
		if !self.options.allow_unbound_prefixes || prefix == "xmlns" {
			return Err(Error::InvalidNamespacePrefix(pos));
		}
		if let Some(&index) = self.unbound_prefixes.get(prefix) {
			return Ok(Namespace::Unbound(index));
		}
		let index = self.unbound_prefixes.len() as u32;
		let key = match name.spelling {
			Cow::Borrowed(spelling) => Cow::Borrowed(&spelling[..prefix.len()]),
			Cow::Owned(_) => Cow::Owned(prefix.to_owned()),
		};
		self.unbound_prefixes.insert(key, index);
		Ok(Namespace::Unbound(index))
	}

	fn bind(
		&mut self,
		first: u32,
		head: Option<u32>,
		attr: &mut RawAttribute<'input>,
	) -> Result<u32, Error> {
		let prefix = attr.name.prefix().map(|_| attr.name.local());
		let uri = attr.value.as_ref();
		if prefix == Some("xmlns")
			|| uri == XMLNS_NS
			|| (prefix == Some("xml")) != (uri == XML_NS)
			|| (prefix.is_some() && uri.is_empty())
		{
			return Err(Error::InvalidNamespacePrefix(attr.span.start()));
		}
		let index = self.doc.bindings.len() as u32;
		let prefix = prefix.map(|prefix| match attr.name.spelling {
			Cow::Borrowed(spelling) => {
				Cow::Borrowed(&spelling[attr.name.colon.unwrap() as usize + 1..])
			},
			Cow::Owned(_) => Cow::Owned(prefix.to_owned()),
		});
		let mut shadowed = None;
		if let Some(prefix) = &prefix {
			if let Some(previous) = self.active_prefixes.get_mut(prefix.as_ref()) {
				if *previous >= first {
					return Err(Error::DuplicateAttribute(attr.span.start()));
				}
				shadowed = Some(std::mem::replace(previous, index));
			} else {
				self.active_prefixes.insert(prefix.clone(), index);
			}
		}
		self.doc.bindings.push(Binding {
			prefix,
			uri: std::mem::take(&mut attr.value),
			prev: head,
			shadowed,
		});
		Ok(index)
	}

	fn leave_scope(&mut self, mut scope: Option<u32>, inherited: Option<u32>) {
		while scope != inherited {
			let binding = &self.doc.bindings[scope.unwrap() as usize];
			if let Some(prefix) = binding.prefix.as_deref() {
				if let Some(shadowed) = binding.shadowed {
					*self.active_prefixes.get_mut(prefix).unwrap() = shadowed;
				} else {
					self.active_prefixes.remove(prefix);
				}
			}
			scope = binding.prev;
		}
	}

	/// Stores `spelling`, a name the cursor read with its colon at `colon`, as
	/// a range of the input when it lies there, else of `generated`.
	fn store_name(&mut self, spelling: &str, colon: Option<u32>) -> Name {
		let (start, generated) = if let Some(range) = self.doc.input.substr_range(spelling) {
			(range.start as u32, false)
		} else {
			let start = self.doc.generated.len() as u32;
			self.doc.generated.push_str(spelling);
			(start, true)
		};
		Name {
			start,
			local: colon.map_or(start, |colon| start + colon + 1),
			end: start + spelling.len() as u32,
			generated,
		}
	}

	fn check_attributes(&self, range: Range<usize>) -> Result<(), Error> {
		let attrs = &self.doc.attributes[range];
		if attrs.len() <= 8 {
			for (i, attr) in attrs.iter().enumerate() {
				let name = self.doc.name(attr.name);
				if attrs[..i].iter().any(|a| {
					self.doc.name(a.name) == name
						&& (a.namespace == attr.namespace
							|| matches!(
								(self.doc.namespace_uri(a.namespace), self.doc.namespace_uri(attr.namespace)),
								(Some(left), Some(right)) if ptr::eq(left, right) || left == right
							))
				}) {
					return Err(Error::DuplicateAttribute(attr.span.start()));
				}
			}
		} else {
			let mut names = HashSet::default();
			names.reserve(attrs.len());
			for attr in attrs {
				let namespace = match attr.namespace {
					Namespace::Unbound(index) => Err(index),
					resolved => Ok(self.doc.namespace_uri(resolved)),
				};
				if !names.insert((namespace, self.doc.name(attr.name))) {
					return Err(Error::DuplicateAttribute(attr.span.start()));
				}
			}
		}
		Ok(())
	}

	fn content(
		&mut self,
		cursor: &mut Cursor<'input, '_>,
		floor: NodeId,
		depth: usize,
	) -> Result<(), Error> {
		let start = cursor.pos;
		match cursor.bytes() {
			[b'<', b'/', ..] => {
				cursor.pos += 2;
				self.close_element(cursor, start, floor)?;
			},
			[b'<', b'?', ..] => {
				cursor.pos += 2;
				cursor.processing_instruction()?;
				self.push(Kind::ProcessingInstruction, cursor.source_span(start, cursor.pos))?;
			},
			[b'<', b'!', b'-', b'-', ..] => {
				cursor.pos += 4;
				let (text, mode) = cursor.comment()?;
				self.push(
					Kind::Comment(cursor.normalized(text, mode)),
					cursor.source_span(start, cursor.pos),
				)?;
			},
			[b'<', b'!', b'[', ..] if cursor.has_token(b"<![CDATA[") => {
				cursor.pos += 9;
				let (text, clean) = cursor.until_literal(b"]]>")?;
				self.text_literal(cursor, text, cursor.source_span(start, cursor.pos), clean)?;
			},
			[b'<', ..] => {
				self.start_element(cursor, depth)?;
			},
			bytes => {
				let first = bytes
					.iter()
					.position(|&b| matches!(b, b'<' | b'&' | b']') || !plain_text_byte(b))
					.unwrap_or(bytes.len());
				if bytes.get(first).is_none_or(|&b| b == b'<') {
					cursor.pos += first;
					self.text_literal(
						cursor,
						Span::new(start, cursor.pos),
						cursor.source_span(start, cursor.pos),
						true,
					)?;
				} else {
					let rest = &bytes[first..];
					cursor.pos += first + rest.iter().position(|&b| b == b'<').unwrap_or(rest.len());
					self.text(cursor, Span::new(start, cursor.pos), first, depth)?;
				}
			},
		}
		Ok(())
	}

	fn close_element(
		&mut self,
		cursor: &mut Cursor<'input, '_>,
		start: usize,
		floor: NodeId,
	) -> Result<(), Error> {
		let name = cursor.qname_span()?;
		cursor.space();
		cursor.expect_byte(b'>')?;
		let span = cursor.source_span(start, cursor.pos);
		if self.current == floor {
			return Err(Error::MismatchedClosingTag(span.start()));
		}
		let end = self.doc.nodes.len() as u32;
		let Kind::Element(el) = &self.doc.data(self.current).kind else {
			unreachable!()
		};
		if self.doc.name(el.name) != cursor.slice(name) {
			return Err(Error::MismatchedClosingTag(span.start()));
		}
		let scope = el.scope;
		let node = &mut self.doc.nodes[self.current.0 as usize];
		node.span.end = span.end;
		node.subtree_end = end;
		self.current = node.parent;
		let inherited = match &self.doc.data(self.current).kind {
			Kind::Element(el) => el.scope,
			_ => None,
		};
		self.leave_scope(scope, inherited);
		Ok(())
	}

	fn text(
		&mut self,
		cursor: &Cursor<'input, '_>,
		span: Span,
		first_special: usize,
		depth: usize,
	) -> Result<(), Error> {
		let raw = cursor.slice(span);
		if let Some(i) = find_token(&raw.as_bytes()[first_special..], b"]]>") {
			return Err(Error::InvalidSyntax(cursor.at(span.start() + first_special + i)));
		}
		let mut offset = span.start();
		while offset < span.end() {
			let rest = cursor.slice(Span::new(offset, span.end()));
			let literal_end = offset + find_byte(rest.as_bytes(), b'&').unwrap_or(rest.len());
			if offset != literal_end {
				self.text_literal(
					cursor,
					Span::new(offset, literal_end),
					cursor.source_span(offset, literal_end),
					false,
				)?;
			}
			if literal_end == span.end() {
				break;
			}
			let (reference, len) = reference(&rest[literal_end - offset..], cursor.at(literal_end))?;
			offset = literal_end + len;
			let source = cursor.source_span(literal_end, offset);
			match reference {
				Reference::Char(c) => self.text_char(c, source)?,
				Reference::Entity(name) => {
					let replacement = self.entity(name, source.start(), depth)?;
					let mut cursor = Cursor::replacement(&replacement, source);
					let floor = self.current;
					while !cursor.bytes().is_empty() {
						self.content(&mut cursor, floor, depth + 1)?;
					}
					if self.current != floor {
						return Err(Error::UnclosedTag(self.doc.data(self.current).span.start()));
					}
				},
			}
		}
		Ok(())
	}

	fn last_text(&mut self, span: Span) -> Option<&mut Cow<'input, str>> {
		let last = self.doc.data(self.current).last_child.link()?;
		let node = &mut self.doc.nodes[last.0 as usize];
		let Kind::Text(value) = &mut node.kind else {
			return None;
		};
		node.span.end = span.end;
		Some(value)
	}

	fn text_literal(
		&mut self,
		cursor: &Cursor<'input, '_>,
		raw: Span,
		source: Span,
		clean: bool,
	) -> Result<(), Error> {
		let text = cursor.slice(raw);
		let mode = if clean {
			Normalize::Preserve
		} else {
			cursor.validate_chars(raw)?;
			cursor.text_mode()
		};
		if let Some(value) = self.last_text(source) {
			if !text.is_empty() {
				if value.is_empty() {
					*value = cursor.normalized(raw, mode);
				} else {
					append_normalized(value.to_mut(), text, mode);
				}
			}
		} else {
			self.push(Kind::Text(cursor.normalized(raw, mode)), source)?;
		}
		Ok(())
	}

	fn text_char(&mut self, c: char, source: Span) -> Result<(), Error> {
		if let Some(value) = self.last_text(source) {
			value.to_mut().push(c);
		} else {
			self.push(Kind::Text(Cow::Owned(c.to_string())), source)?;
		}
		Ok(())
	}

	fn attribute_value(
		&mut self,
		cursor: &Cursor<'input, '_>,
		span: Span,
		depth: usize,
	) -> Result<Cow<'input, str>, Error> {
		let raw = cursor.slice(span);
		if find_byte(raw.as_bytes(), b'&').is_none() {
			cursor.attribute_literal(raw, span.start())?;
			return Ok(cursor.normalized(span, Normalize::Attribute));
		}
		let mut out = String::new();
		self.append_attribute(cursor, span, &mut out, depth)?;
		Ok(Cow::Owned(out))
	}

	fn append_attribute(
		&mut self,
		cursor: &Cursor<'input, '_>,
		span: Span,
		out: &mut String,
		depth: usize,
	) -> Result<(), Error> {
		let mut offset = span.start();
		while offset < span.end() {
			let rest = cursor.slice(Span::new(offset, span.end()));
			let literal_len = find_byte(rest.as_bytes(), b'&').unwrap_or(rest.len());
			let (literal, rest) = rest.split_at(literal_len);
			cursor.attribute_literal(literal, offset)?;
			append_normalized(out, literal, Normalize::Attribute);
			offset += literal_len;
			if rest.is_empty() {
				break;
			}
			let (reference, len) = reference(rest, cursor.at(offset))?;
			let source = cursor.source_span(offset, offset + len);
			offset += len;
			match reference {
				Reference::Char(c) => out.push(c),
				Reference::Entity(name) => {
					let replacement = self.entity(name, source.start(), depth)?;
					let cursor = Cursor::replacement(&replacement, source);
					self.append_attribute(&cursor, Span::new(0, replacement.len()), out, depth + 1)?;
				},
			}
		}
		Ok(())
	}

	fn doctype(&mut self, cursor: &mut Cursor<'input, '_>) -> Result<(), Error> {
		cursor.require_space()?;
		cursor.qname_span()?;
		if cursor.space() {
			cursor.external_id(false)?;
			cursor.space();
		}
		if cursor.eat_byte(b'[') {
			loop {
				cursor.space();
				let pos = cursor.position();
				match cursor.bytes() {
					[b']', ..] => {
						cursor.pos += 1;
						break;
					},
					[b'%', ..] => {
						return Err(if self.options.allow_dtd {
							Error::UnsupportedParameterEntity(pos)
						} else {
							Error::DtdNotAllowed(pos)
						});
					},
					[b'<', b'?', ..] => {
						cursor.pos += 2;
						cursor.processing_instruction()?;
					},
					[b'<', b'!', b'-', b'-', ..] => {
						cursor.pos += 4;
						cursor.comment()?;
					},
					[b'<', b'!', b'E', b'N', ..] if cursor.has_token(b"<!ENTITY") => {
						cursor.pos += 8;
						if !self.options.allow_dtd {
							return Err(Error::DtdNotAllowed(pos));
						}
						self.entity_declaration(cursor)?;
					},
					[b'<', b'!', b'N', ..] if cursor.has_token(b"<!NOTATION") => {
						cursor.pos += 10;
						cursor.require_space()?;
						cursor.ncname()?;
						cursor.require_space()?;
						if !cursor.external_id(true)? {
							return Err(cursor.syntax());
						}
						cursor.space();
						cursor.expect_byte(b'>')?;
					},
					[b'<', b'!', b'E', b'L', ..] if cursor.has_token(b"<!ELEMENT") => {
						cursor.pos += 9;
						cursor.skip_dtd_declaration()?;
					},
					[b'<', b'!', b'A', ..] if cursor.has_token(b"<!ATTLIST") => {
						cursor.pos += 9;
						cursor.skip_dtd_declaration()?;
					},
					_ => return Err(cursor.syntax()),
				}
			}
			cursor.space();
		}
		cursor.expect_byte(b'>')
	}

	fn entity_declaration(&mut self, cursor: &mut Cursor<'input, '_>) -> Result<(), Error> {
		cursor.require_space()?;
		let parameter = cursor.eat_byte(b'%');
		if parameter {
			cursor.require_space()?;
		}
		let name = cursor.ncname()?;
		cursor.require_space()?;
		let value = if cursor.has_quote() {
			let value = cursor.quoted()?;
			let raw = cursor.slice(value);
			cursor.validate_chars(value)?;
			let mut offset = 0;
			while let Some(i) = raw.as_bytes()[offset..]
				.iter()
				.position(|&b| matches!(b, b'&' | b'%'))
			{
				offset += i;
				if raw.as_bytes()[offset] == b'%' {
					return Err(Error::UnsupportedParameterEntity(value.start() + offset));
				}
				let (_, len) = reference(&raw[offset..], value.start() + offset)?;
				offset += len;
			}
			Some(value)
		} else if cursor.external_id(false)? {
			if cursor.space() && !parameter && cursor.eat(b"NDATA") {
				cursor.require_space()?;
				cursor.ncname()?;
			}
			None
		} else {
			return Err(cursor.syntax());
		};
		cursor.space();
		cursor.expect_byte(b'>')?;
		if !parameter {
			self
				.entities
				.entry(&self.doc.input[name.range()])
				.or_insert(value);
		}
		Ok(())
	}

	fn entity(&mut self, name: &str, pos: usize, depth: usize) -> Result<Cow<'input, str>, Error> {
		let span = self
			.entities
			.get(name)
			.copied()
			.flatten()
			.ok_or(Error::InvalidReference(pos))?;
		let raw = &self.doc.input[span.range()];
		// Charge input to every expansion, including intermediate and empty ones.
		self.entity_bytes += raw.len().clamp(1, ENTITY_BYTE_LIMIT + 1);
		if depth >= ENTITY_DEPTH_LIMIT || self.entity_bytes > ENTITY_BYTE_LIMIT {
			return Err(Error::EntityExpansionLimitExceeded(pos));
		}
		// A declaration resolves character references immediately, but general
		// references remain markup to interpret when the entity is used.
		if find_byte(raw.as_bytes(), b'\r').is_none() && find_token(raw.as_bytes(), b"&#").is_none() {
			return Ok(Cow::Borrowed(raw));
		}
		let mut out = String::new();
		let mut offset = 0;
		while let Some(i) = find_token(&raw.as_bytes()[offset..], b"&#") {
			let i = offset + i;
			append_normalized(&mut out, &raw[offset..i], Normalize::Text);
			let (reference, len) = reference(&raw[i..], pos)?;
			let Reference::Char(c) = reference else {
				unreachable!()
			};
			out.push(c);
			offset = i + len;
		}
		append_normalized(&mut out, &raw[offset..], Normalize::Text);
		Ok(Cow::Owned(out))
	}
}

#[derive(Clone, Copy)]
enum Source<'input, 'replacement> {
	Borrowed(&'input str),
	Generated(&'replacement str),
}

struct Cursor<'input, 'replacement> {
	source: Source<'input, 'replacement>,
	origin: Option<Span>,
	pos:    usize,
}

impl<'input, 'replacement> Cursor<'input, 'replacement> {
	const fn original(text: &'input str) -> Self {
		Self { source: Source::Borrowed(text), origin: None, pos: 0 }
	}

	fn replacement(text: &'replacement Cow<'input, str>, span: Span) -> Self {
		let source = match text {
			Cow::Borrowed(text) => Source::Borrowed(text),
			Cow::Owned(text) => Source::Generated(text),
		};
		Self { source, origin: Some(span), pos: 0 }
	}

	const fn input(&self) -> &str {
		match self.source {
			Source::Borrowed(s) => s,
			Source::Generated(s) => s,
		}
	}

	fn slice(&self, span: Span) -> &str {
		&self.input()[span.range()]
	}

	#[inline]
	fn value(&self, span: Span) -> Cow<'input, str> {
		match self.source {
			Source::Borrowed(s) => Cow::Borrowed(&s[span.range()]),
			Source::Generated(s) => Cow::Owned(s[span.range()].to_owned()),
		}
	}

	fn bytes(&self) -> &[u8] {
		&self.input().as_bytes()[self.pos..]
	}

	fn byte(&self) -> Option<u8> {
		self.bytes().first().copied()
	}

	fn at(&self, pos: usize) -> usize {
		self.origin.map_or(pos, |s| s.start())
	}

	fn position(&self) -> usize {
		self.at(self.pos)
	}

	fn source_span(&self, start: usize, end: usize) -> Span {
		self.origin.unwrap_or_else(|| Span::new(start, end))
	}

	const fn text_mode(&self) -> Normalize {
		if self.origin.is_some() {
			Normalize::Preserve
		} else {
			Normalize::Text
		}
	}

	fn normalized(&self, span: Span, mode: Normalize) -> Cow<'input, str> {
		let raw = self.slice(span);
		let changed = match mode {
			Normalize::Preserve => false,
			Normalize::Text => find_byte(raw.as_bytes(), b'\r').is_some(),
			Normalize::Attribute => raw
				.as_bytes()
				.iter()
				.any(|&b| matches!(b, b'\r' | b'\n' | b'\t')),
		};
		if !changed {
			return self.value(span);
		}
		let mut out = String::with_capacity(raw.len());
		append_normalized(&mut out, raw, mode);
		Cow::Owned(out)
	}

	fn syntax(&self) -> Error {
		if self.bytes().is_empty() {
			Error::UnexpectedEof(self.position())
		} else {
			Error::InvalidSyntax(self.position())
		}
	}

	fn eat_byte(&mut self, byte: u8) -> bool {
		if self.byte() == Some(byte) {
			self.pos += 1;
			true
		} else {
			false
		}
	}

	fn expect_byte(&mut self, byte: u8) -> Result<(), Error> {
		if self.eat_byte(byte) {
			Ok(())
		} else {
			Err(self.syntax())
		}
	}

	fn has_token<const N: usize>(&self, token: &[u8; N]) -> bool {
		self.bytes().first_chunk::<N>() == Some(token)
	}

	fn eat<const N: usize>(&mut self, token: &[u8; N]) -> bool {
		if self.has_token(token) {
			self.pos += N;
			true
		} else {
			false
		}
	}

	fn expect<const N: usize>(&mut self, token: &[u8; N]) -> Result<(), Error> {
		if self.eat(token) {
			Ok(())
		} else if token.get(..self.bytes().len()) == Some(self.bytes()) {
			Err(self.eof())
		} else {
			Err(self.syntax())
		}
	}

	fn eof(&self) -> Error {
		Error::UnexpectedEof(self.at(self.input().len()))
	}

	fn space(&mut self) -> bool {
		let bytes = self.bytes();
		let n = bytes
			.iter()
			.position(|&b| !xml_space(b))
			.unwrap_or(bytes.len());
		self.pos += n;
		n != 0
	}

	fn require_space(&mut self) -> Result<(), Error> {
		if self.space() {
			Ok(())
		} else {
			Err(self.syntax())
		}
	}

	fn ncname(&mut self) -> Result<Span, Error> {
		self.name_parts::<false>().map(|(span, _)| span)
	}

	fn qname_span(&mut self) -> Result<Span, Error> {
		self.name_parts::<true>().map(|(span, _)| span)
	}

	fn name_parts<const QUALIFIED: bool>(&mut self) -> Result<(Span, Option<u32>), Error> {
		let start = self.pos;
		let raw = &self.input()[start..];
		let first = ncname_len(raw);
		let (len, colon) = if raw.as_bytes().get(first) == Some(&b':') {
			if !QUALIFIED || first == 0 {
				return Err(Error::InvalidNamespacePrefix(self.at(start)));
			}
			let local_start = first + 1;
			let local = ncname_len(&raw[local_start..]);
			let end = local_start + local;
			if local == 0 || raw.as_bytes().get(end) == Some(&b':') {
				return Err(Error::InvalidNamespacePrefix(self.at(start)));
			}
			(end, Some(first as u32))
		} else if first == 0 {
			return Err(self.syntax());
		} else {
			(first, None)
		};
		self.pos += len;
		Ok((Span::new(start, self.pos), colon))
	}

	fn qname(&mut self) -> Result<QName<'input>, Error> {
		let (span, colon) = self.name_parts::<true>()?;
		Ok(QName { spelling: self.value(span), colon })
	}

	fn has_quote(&self) -> bool {
		matches!(self.byte(), Some(b'\'' | b'"'))
	}

	fn quoted(&mut self) -> Result<Span, Error> {
		self.scan_quoted::<false>().map(|(span, _)| span)
	}

	fn scan_quoted<const ATTRIBUTE: bool>(&mut self) -> Result<(Span, bool), Error> {
		let Some(quote @ (b'\'' | b'"')) = self.byte() else {
			return Err(self.syntax());
		};
		let start = self.pos + 1;
		let bytes = &self.bytes()[1..];
		let first = bytes
			.iter()
			.position(|&b| b == quote || (ATTRIBUTE && (b < b' ' || matches!(b, b'&' | b'<' | 0xef))))
			.ok_or_else(|| self.eof())?;
		// A missing closing quote takes precedence over errors in the value.
		let clean = bytes[first] == quote;
		let len = if clean {
			first
		} else {
			first + find_byte(&bytes[first..], quote).ok_or_else(|| self.eof())?
		};
		let end = start + len;
		self.pos = end + 1;
		Ok((Span::new(start, end), clean))
	}

	fn until<const N: usize>(&mut self, terminator: &[u8; N]) -> Result<Span, Error> {
		let start = self.pos;
		let len = find_token(self.bytes(), terminator).ok_or_else(|| self.eof())?;
		let end = start + len;
		self.pos = end + N;
		Ok(Span::new(start, end))
	}

	fn until_literal<const N: usize>(
		&mut self,
		terminator: &[u8; N],
	) -> Result<(Span, bool), Error> {
		let start = self.pos;
		let bytes = self.bytes();
		let first = bytes
			.iter()
			.position(|&b| b == terminator[0] || !plain_text_byte(b))
			.ok_or_else(|| self.eof())?;
		let tail = &bytes[first..];
		let clean = tail.first_chunk::<N>() == Some(terminator);
		let len = if clean {
			first
		} else {
			first + find_token(tail, terminator).ok_or_else(|| self.eof())?
		};
		let end = start + len;
		self.pos = end + N;
		Ok((Span::new(start, end), clean))
	}

	fn comment(&mut self) -> Result<(Span, Normalize), Error> {
		let (text, clean) = self.until_literal(b"--")?;
		self.expect_byte(b'>')?;
		let mode = if clean {
			Normalize::Preserve
		} else {
			self.validate_chars(text)?;
			self.text_mode()
		};
		Ok((text, mode))
	}

	fn validate_chars(&self, span: Span) -> Result<(), Error> {
		self.validate_literal(self.slice(span), span.start())
	}

	fn validate_literal(&self, value: &str, start: usize) -> Result<(), Error> {
		// UTF-8 already excludes surrogates. XML excludes only ASCII
		// controls (except whitespace) and U+FFFE/U+FFFF from valid scalars.
		let bytes = value.as_bytes();
		for (i, &b) in bytes.iter().enumerate() {
			if (b < b' ' && !xml_space(b))
				|| (b == 0xef && matches!(&bytes[i..], [0xef, 0xbf, 0xbe | 0xbf, ..]))
			{
				return Err(Error::InvalidSyntax(self.at(start + i)));
			}
		}
		Ok(())
	}

	fn attribute_literal(&self, value: &str, start: usize) -> Result<(), Error> {
		if let Some(i) = find_byte(value.as_bytes(), b'<') {
			return Err(Error::InvalidSyntax(self.at(start + i)));
		}
		self.validate_literal(value, start)
	}

	fn processing_instruction(&mut self) -> Result<(), Error> {
		let name = self.ncname()?;
		if self.slice(name).eq_ignore_ascii_case("xml") {
			return Err(Error::InvalidSyntax(self.at(name.start())));
		}
		if !self.eat(b"?>") {
			self.require_space()?;
			let data = self.until(b"?>")?;
			self.validate_chars(data)?;
		}
		Ok(())
	}

	fn xml_declaration(&mut self) -> Result<(), Error> {
		self.require_space()?;
		self.expect(b"version")?;
		let version = self.pseudo_attribute()?;
		if self.slice(version) != "1.0" {
			return Err(Error::InvalidSyntax(version.start()));
		}
		let mut space = self.space();
		if space && self.eat(b"encoding") {
			let encoding = self.pseudo_attribute()?;
			let mut bytes = self.slice(encoding).bytes();
			if !bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
				|| !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
			{
				return Err(Error::InvalidSyntax(encoding.start()));
			}
			space = self.space();
		}
		if space && self.eat(b"standalone") {
			let standalone = self.pseudo_attribute()?;
			if !matches!(self.slice(standalone), "yes" | "no") {
				return Err(Error::InvalidSyntax(standalone.start()));
			}
			self.space();
		}
		self.expect(b"?>")
	}

	fn pseudo_attribute(&mut self) -> Result<Span, Error> {
		self.space();
		self.expect_byte(b'=')?;
		self.space();
		self.quoted()
	}

	fn external_id(&mut self, notation: bool) -> Result<bool, Error> {
		if self.byte() == Some(b'P') && self.eat(b"PUBLIC") {
			self.require_space()?;
			let public_id = self.quoted()?;
			if !self
				.slice(public_id)
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || b" \r\n-'()+,./:=?;!*#@$_%".contains(&b))
			{
				return Err(Error::InvalidSyntax(public_id.start()));
			}
			if notation {
				if !self.space() || !self.has_quote() {
					return Ok(true);
				}
			} else {
				self.require_space()?;
			}
		} else if self.byte() == Some(b'S') && self.eat(b"SYSTEM") {
			self.require_space()?;
		} else {
			return Ok(false);
		}
		let system_id = self.quoted()?;
		self.validate_chars(system_id)?;
		Ok(true)
	}

	fn skip_dtd_declaration(&mut self) -> Result<(), Error> {
		self.require_space()?;
		self.qname_span()?;
		loop {
			let len = self
				.bytes()
				.iter()
				.position(|&b| matches!(b, b'>' | b'\'' | b'"' | b'<' | b'[' | b']' | b'%'))
				.ok_or_else(|| Error::UnexpectedEof(self.input().len()))?;
			self.validate_chars(Span::new(self.pos, self.pos + len))?;
			self.pos += len;
			if self.eat_byte(b'>') {
				return Ok(());
			}
			if self.has_quote() {
				let value = self.quoted()?;
				self.attribute_literal(self.slice(value), value.start())?;
			} else {
				return Err(self.syntax());
			}
		}
	}
}

#[derive(Clone, Copy)]
enum Normalize {
	Preserve,
	Text,
	Attribute,
}

fn append_normalized(out: &mut String, raw: &str, mode: Normalize) {
	let replacement = match mode {
		Normalize::Preserve => {
			out.push_str(raw);
			return;
		},
		Normalize::Text => '\n',
		Normalize::Attribute => ' ',
	};
	let mut rest = raw;
	while let Some(i) = rest.as_bytes().iter().position(|&b| {
		b == b'\r' || (matches!(mode, Normalize::Attribute) && matches!(b, b'\n' | b'\t'))
	}) {
		out.push_str(&rest[..i]);
		out.push(replacement);
		let len = if matches!(&rest.as_bytes()[i..], [b'\r', b'\n', ..]) {
			2
		} else {
			1
		};
		rest = &rest[i + len..];
	}
	out.push_str(rest);
}

fn find_byte(bytes: &[u8], byte: u8) -> Option<usize> {
	bytes.iter().position(|&b| b == byte)
}

fn find_token<const N: usize>(bytes: &[u8], token: &[u8; N]) -> Option<usize> {
	let mut offset = 0;
	while let Some(i) = find_byte(&bytes[offset..], token[0]) {
		offset += i;
		if bytes[offset..].first_chunk::<N>() == Some(token) {
			return Some(offset);
		}
		offset += 1;
	}
	None
}

const fn plain_text_byte(b: u8) -> bool {
	// An 0xef lead byte may start U+FFFE or U+FFFF.
	matches!(b, b'\n' | b'\t' | b' '..=0xee | 0xf0..=0xff)
}

const fn xml_char(c: char) -> bool {
	matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..='\u{10ffff}')
}

const fn xml_space(b: u8) -> bool {
	matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

const NAME_CONTINUE: u8 = 1;
const NAME_START: u8 = 2;
const NAME_UNICODE: u8 = 3;

const NAME_BYTES: [u8; 256] = {
	let mut table = [0; 256];
	let mut i = 0;
	while i < table.len() {
		table[i] = match i as u8 {
			b'A'..=b'Z' | b'_' | b'a'..=b'z' => NAME_START,
			b'-' | b'.' | b'0'..=b'9' => NAME_CONTINUE,
			0x80..=0xff => NAME_UNICODE,
			_ => 0,
		};
		i += 1;
	}
	table
};

const fn unicode_name_start(c: char) -> bool {
	matches!(c, '\u{c0}'..='\u{d6}' | '\u{d8}'..='\u{f6}' | '\u{f8}'..='\u{2ff}'
		| '\u{370}'..='\u{37d}' | '\u{37f}'..='\u{1fff}' | '\u{200c}'..='\u{200d}'
		| '\u{2070}'..='\u{218f}' | '\u{2c00}'..='\u{2fef}' | '\u{3001}'..='\u{d7ff}'
		| '\u{f900}'..='\u{fdcf}' | '\u{fdf0}'..='\u{fffd}' | '\u{10000}'..='\u{effff}')
}

fn ncname_len(raw: &str) -> usize {
	let bytes = raw.as_bytes();
	let Some(&first) = bytes.first() else {
		return 0;
	};
	let mut len = match NAME_BYTES[first as usize] {
		NAME_START => 1,
		NAME_UNICODE => {
			let c = raw.chars().next().unwrap();
			if !unicode_name_start(c) {
				return 0;
			}
			c.len_utf8()
		},
		_ => return 0,
	};
	while let Some(&byte) = bytes.get(len) {
		match NAME_BYTES[byte as usize] {
			NAME_START | NAME_CONTINUE => len += 1,
			NAME_UNICODE => {
				let c = raw[len..].chars().next().unwrap();
				if !unicode_name_start(c)
					&& !matches!(c, '\u{b7}' | '\u{300}'..='\u{36f}' | '\u{203f}'..='\u{2040}')
				{
					break;
				}
				len += c.len_utf8();
			},
			_ => break,
		}
	}
	len
}

enum Reference<'a> {
	Char(char),
	Entity(&'a str),
}

fn reference(raw: &str, pos: usize) -> Result<(Reference<'_>, usize), Error> {
	let invalid = Error::InvalidReference(pos);
	let end = find_byte(raw.as_bytes(), b';').ok_or(Error::InvalidReference(pos))?;
	let name = &raw[1..end];
	let c = match name {
		"amp" => '&',
		"lt" => '<',
		"gt" => '>',
		"quot" => '"',
		"apos" => '\'',
		_ if name.as_bytes().first() == Some(&b'#') => {
			let (digits, radix) = if name.as_bytes().get(1) == Some(&b'x') {
				(&name[2..], 16)
			} else {
				(&name[1..], 10)
			};
			if digits.is_empty()
				|| !digits
					.bytes()
					.all(|b| b.is_ascii_digit() || (radix == 16 && b.is_ascii_hexdigit()))
			{
				return Err(invalid);
			}
			u32::from_str_radix(digits, radix)
				.ok()
				.and_then(char::from_u32)
				.filter(|&c| xml_char(c))
				.ok_or(invalid)?
		},
		_ if !name.is_empty() && ncname_len(name) == name.len() => {
			return Ok((Reference::Entity(name), end + 1));
		},
		_ => return Err(invalid),
	};
	Ok((Reference::Char(c), end + 1))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn dtd() -> ParsingOptions {
		ParsingOptions { allow_dtd: true, ..ParsingOptions::default() }
	}

	#[test]
	fn root_tags_sniff_from_partial_buffers() {
		let name = |bytes: &[u8]| RootTag::sniff(bytes).map(|root| root.qualified_name().to_owned());
		// Cut inside `é` (2 bytes) after the root tag.
		let doc = "<?xml version=\"1.0\"?>\n<materialx version=\"1.38\"><!-- é --></materialx>";
		let cut = doc.find('é').unwrap() + 1;
		assert_eq!(name(&doc.as_bytes()[..cut]).as_deref(), Some("materialx"));
		// Past the first head: a long comment before the root.
		let long = format!("\u{feff}<!-- {} -->\n<root a='1'/>", "é".repeat(600));
		assert_eq!(name(long.as_bytes()).as_deref(), Some("root"));
		// Cut before the root tag ends, or not XML.
		assert_eq!(name(&long.as_bytes()[..long.len() - 4]), None);
		assert_eq!(name(b"#usda 1.0\n(\n)\ndef X {}\n<a>"), None);
		assert_eq!(name(b"<a\xff b='1'/>"), None);
	}

	#[test]
	fn namespaces_scope_and_resolve_expanded_names() {
		let source = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:x="http://www.w3.org/1999/xlink">
			<g x:href="#a" href="#b" xml:space="preserve"><a xmlns="" xmlns:x="urn:x"><x:b xmlns:x="urn:b"/><x:c/></a></g>
			<x:use xmlns="urn:y"/>
		</svg>"##;
		let doc = Document::parse(source).unwrap();
		let svg = doc.root_element();
		assert_eq!(svg.tag_name().namespace(), Some(SVG_NS));
		assert_eq!(svg.attributes().len(), 0);
		let g = svg.children().find(Node::is_element).unwrap();
		assert_eq!(g.tag_name().namespace(), Some(SVG_NS));
		assert_eq!(g.attribute((XLINK_NS, "href")), Some("#a"));
		assert_eq!(g.attribute((None, "href")), Some("#b"));
		assert_eq!(g.attribute((Some(XML_NS), "space")), Some("preserve"));
		assert_eq!(g.lookup_namespace_uri(Some("xml")), Some(XML_NS));
		let a = g.first_child().unwrap();
		assert_eq!(a.lookup_namespace_uri(None), None);
		assert_eq!(a.tag_name().namespace(), None);
		assert_eq!(a.first_child().unwrap().tag_name().namespace(), Some("urn:b"));
		assert_eq!(a.last_child().unwrap().tag_name().namespace(), Some("urn:x"));
		let use_el = g.next_sibling_element().unwrap();
		assert_eq!(use_el.lookup_namespace_uri(None), Some("urn:y"));
		assert_eq!(use_el.tag_name().namespace(), Some(XLINK_NS));
		assert_eq!(use_el.tag_name().name(), "use");
	}

	#[test]
	fn namespace_declarations_apply_before_earlier_attributes() {
		let doc = Document::parse(r#"<p:é p:文字="v" xmlns:p="urn:x"/>"#).unwrap();
		let el = doc.root_element();
		assert!(el.has_tag_name("é"));
		assert_eq!(el.attribute(("urn:x", "文字")), Some("v"));
		assert_eq!(el.attribute("文字"), None);
	}

	#[test]
	fn source_ranges_survive_normalization_and_bom() {
		let source = "\u{feff}<?xml version='1.0' encoding='UTF-8' standalone='yes'?><svg>\r\n<é  x \
		              = 'a\r\nb&#x9;c'/>\r</svg>";
		let doc = Document::parse(source).unwrap();
		let svg = doc.root_element();
		assert_eq!(doc.input_text(), source);
		assert_eq!(&source[doc.root().range()], source);
		assert_eq!(&source[svg.range()], "<svg>\r\n<é  x = 'a\r\nb&#x9;c'/>\r</svg>");
		let el = svg.children().find(Node::is_element).unwrap();
		assert_eq!(&source[el.range()], "<é  x = 'a\r\nb&#x9;c'/>");
		let attr = el.attribute_node("x").unwrap();
		assert_eq!(&source[attr.range()], "x = 'a\r\nb&#x9;c'");
		assert_eq!(&source[attr.range_value()], "a\r\nb&#x9;c");
		assert_eq!(attr.value(), "a b\tc");
		assert_eq!(svg.first_child().unwrap().text(), Some("\n"));
		assert_eq!(&source[svg.last_child().unwrap().range()], "\r");
	}

	#[test]
	fn text_and_attributes_decode_references_and_borrow_plain_input() {
		let source = "<svg a='plain' \
		              b='\t\n\r\r\n&amp;&lt;&gt;&quot;&apos;&#65;&#x1F642;'>text<g/>&amp;&lt;&gt;&\
		              quot;&apos;&#13;&#x20;\r\n\r</svg>";
		let doc = Document::parse(source).unwrap();
		let svg = doc.root_element();
		let attr = svg.attribute_node("a").unwrap();
		assert_eq!(attr.value().as_ptr(), source[attr.range_value()].as_ptr());
		let first = svg.first_child().unwrap();
		assert_eq!(first.text().unwrap().as_ptr(), source[first.range()].as_ptr());
		assert_eq!(svg.attribute("b"), Some("    &<>\"'A🙂"));
		assert_eq!(svg.last_child().unwrap().text(), Some("&<>\"'\r \n\n"));
	}

	#[test]
	fn mixed_content_joins_cdata_with_text_but_preserves_comment_and_pi_boundaries() {
		let source = "<?before?><svg>a<![CDATA[<g>&amp;\r\n]]>b<!--note\r--><?p \
		              data?><![CDATA[tail]]></svg><!--after-->";
		let doc = Document::parse(source).unwrap();
		let svg = doc.root_element();
		let mut children = svg.children();
		let text = children.next().unwrap();
		assert_eq!(text.text(), Some("a<g>&amp;\nb"));
		assert_eq!(&source[text.range()], "a<![CDATA[<g>&amp;\r\n]]>b");
		let comment = children.next().unwrap();
		assert!(!comment.is_text());
		assert_eq!(comment.text(), Some("note\n"));
		assert_eq!(children.next().unwrap().text(), None);
		assert_eq!(children.next().unwrap().text(), Some("tail"));
		assert_eq!(children.next(), None);
		assert_eq!(doc.root().first_child().unwrap().range(), 0..10);
		assert_eq!(doc.root().last_child().unwrap().text(), Some("after"));
	}

	#[test]
	fn arena_traversal_preserves_order_and_document_identity() {
		let source = "<svg><a><deep/></a>word<!--comment--><b><leaf/></b></svg>";
		let doc = Document::parse(source).unwrap();
		let svg = doc.root_element();
		let a = svg.first_child().unwrap();
		let b = svg.last_child().unwrap();
		let leaf = b.first_child().unwrap();
		assert_eq!(a.next_sibling().unwrap().text(), Some("word"));
		assert_eq!(b.prev_sibling().unwrap().text(), Some("comment"));
		assert_eq!(a.next_sibling_element(), Some(b));
		assert_eq!(b.prev_sibling_element(), Some(a));
		assert_eq!(b.next_sibling(), None);
		assert_eq!(a.prev_sibling(), None);
		assert_eq!(leaf.parent_element(), Some(b));
		assert_eq!(svg.parent_element(), None);
		assert_eq!(leaf.ancestors().collect::<Vec<_>>(), [leaf, b, svg, doc.root()]);
		assert_eq!(
			a.descendants()
				.map(|n| n.tag_name().name())
				.collect::<Vec<_>>(),
			["a", "deep"]
		);
		assert_eq!(
			doc.descendants()
				.filter(Node::is_element)
				.map(|n| n.tag_name().name())
				.collect::<Vec<_>>(),
			["svg", "a", "deep", "b", "leaf"]
		);
		assert_eq!(doc.get_node(leaf.id()), Some(leaf));
		assert_ne!(Document::parse(source).unwrap().root_element(), svg);
	}

	#[test]
	fn standalone_svg_doctype_does_not_need_dtd_enabled() {
		let xml = r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg/>"#;
		assert!(
			Document::parse(xml)
				.unwrap()
				.root_element()
				.has_tag_name("svg")
		);
	}

	#[test]
	fn internal_general_entities_expand_in_text_attributes_and_markup() {
		let xml = r#"<!DOCTYPE svg [
			<!ENTITY who "R&amp;D">
			<!ENTITY greeting "Hello &who;!">
			<!ENTITY item "&#60;g title='&greeting;'/>">
			<!ENTITY line "a&#13;b">
		]><svg greet="&greeting;" line="&line;">&item;&greeting;&line;</svg>"#;
		assert!(matches!(Document::parse(xml), Err(Error::DtdNotAllowed(_))));
		let doc = Document::parse_with_options(xml, dtd()).unwrap();
		let root = doc.root_element();
		assert_eq!(root.attribute("greet"), Some("Hello R&D!"));
		assert_eq!(root.attribute("line"), Some("a b"));
		let g = root.first_child().unwrap();
		assert!(g.has_tag_name("g"));
		assert_eq!(g.attribute("title"), Some("Hello R&D!"));
		assert_eq!(&xml[g.range()], "&item;");
		assert_eq!(root.last_child().unwrap().text(), Some("Hello R&D!a\rb"));
	}

	#[test]
	fn names_spelled_by_character_references_in_entities() {
		let markup = |close: &str| {
			format!(
				"<!DOCTYPE r [<!ENTITY e \"<p:n&#x6d; xmlns:p='urn:p' a&#x62;='1' \
				 p:c='2'>t</{close}>\">]><r>&e;</r>"
			)
		};
		let xml = markup("p:n&#x6d;");
		let doc = Document::parse_with_options(&xml, dtd()).unwrap();
		let el = doc.root_element().first_child().unwrap();
		assert_eq!(el.tag_name().namespace(), Some("urn:p"));
		assert_eq!(el.tag_name().name(), "nm");
		assert_eq!(el.qualified_name(), "p:nm");
		assert_eq!(el.attribute("ab"), Some("1"));
		assert_eq!(el.attribute(("urn:p", "c")), Some("2"));
		assert!(matches!(
			Document::parse_with_options(&markup("p:nn"), dtd()),
			Err(Error::MismatchedClosingTag(_))
		));
	}

	#[test]
	fn entity_limits_bound_depth_and_amplification() {
		use std::fmt::Write as _;

		let cycle = "<!DOCTYPE svg [<!ENTITY a '&b;'><!ENTITY b '&a;'>]><svg>&a;</svg>";
		assert!(matches!(
			Document::parse_with_options(cycle, dtd()),
			Err(Error::EntityExpansionLimitExceeded(_))
		));
		let mut bomb = String::from("<!DOCTYPE svg [<!ENTITY e0 '0123456789'>");
		for level in 1..8 {
			let references = format!("&e{};", level - 1).repeat(10);
			let _ = write!(bomb, "<!ENTITY e{level} '{references}'>");
		}
		bomb.push_str("]><svg a='&e7;'/>");
		assert!(matches!(
			Document::parse_with_options(&bomb, dtd()),
			Err(Error::EntityExpansionLimitExceeded(_))
		));
	}

	#[test]
	fn entity_cannot_supply_partial_tags_or_include_external_resources() {
		let split = "<!DOCTYPE svg [<!ENTITY x '<g>'>]><svg>&x;</g></svg>";
		assert!(matches!(Document::parse_with_options(split, dtd()), Err(Error::UnclosedTag(_))));
		let external = "<!DOCTYPE svg [<!ENTITY x SYSTEM 'file:///entity'>]><svg>&x;</svg>";
		assert!(matches!(
			Document::parse_with_options(external, dtd()),
			Err(Error::InvalidReference(_))
		));
		let literal_lt = "<!DOCTYPE svg [<!ENTITY x '<g/>'>]><svg a='&x;'/>";
		assert!(matches!(
			Document::parse_with_options(literal_lt, dtd()),
			Err(Error::InvalidSyntax(_))
		));
	}

	#[test]
	fn rejects_malformed_documents_and_references() {
		assert!(matches!(Document::parse("<svg><g></svg>"), Err(Error::MismatchedClosingTag(_))));
		assert!(matches!(Document::parse("<svg><g>"), Err(Error::UnclosedTag(_))));
		assert!(matches!(Document::parse("<svg a='"), Err(Error::UnexpectedEof(_))));
		for source in [
			"<svg/ ><g/>",
			"<svg/><g/>",
			"<svg a='x'b='y'/>",
			"<svg><!--a--b--></svg>",
			"<svg>]]></svg>",
			"<svg>\0</svg>",
			" <?xml version='1.0'?><svg/>",
		] {
			assert!(matches!(Document::parse(source), Err(Error::InvalidSyntax(_))), "{source:?}");
		}
		for invalid in [
			"&;",
			"&missing;",
			"&amp",
			"&#0;",
			"&#xD800;",
			"&#x110000;",
			"&#xFFFE;",
			"&#+1;",
			"&#X20;",
		] {
			let source = format!("<svg>{invalid}</svg>");
			assert!(matches!(Document::parse(&source), Err(Error::InvalidReference(_))), "{invalid}");
		}
	}

	#[test]
	fn rejects_invalid_prefixes_and_duplicate_expanded_attributes() {
		for source in [
			"<p:svg/>",
			"<:svg/>",
			"<p:2svg xmlns:p='urn:x'/>",
			"<svg xmlns:p=''/>",
			"<svg xmlns:xmlns='urn:x'/>",
			"<svg xmlns:xml='urn:x'/>",
			"<svg xmlns='http://www.w3.org/XML/1998/namespace'/>",
		] {
			assert!(
				matches!(Document::parse(source), Err(Error::InvalidNamespacePrefix(_))),
				"{source}"
			);
		}
		for source in [
			"<svg a='x' a='y'/>",
			"<svg xmlns='urn:x' xmlns='urn:y'/>",
			"<svg xmlns:p='urn:x' xmlns:q='urn:x' p:a='x' q:a='y'/>",
		] {
			assert!(matches!(Document::parse(source), Err(Error::DuplicateAttribute(_))), "{source}");
		}
	}

	#[test]
	fn opt_in_unbound_prefixes_keep_attributes_distinct() {
		let options = ParsingOptions { allow_unbound_prefixes: true, ..ParsingOptions::default() };
		let xml = "<p:r p:x='1' q:x='2' x='3' a='4' b='5' c='6' d='7' e='8' f='9'/>";
		let doc = Document::parse_with_options(xml, options).unwrap();
		let root = doc.root_element();
		assert_eq!(root.qualified_name(), "p:r");
		assert_eq!(root.tag_name().namespace(), None);
		assert_eq!(root.attribute("x"), Some("3"));

		let duplicate = "<p:r p:x='1' p:x='2' a='3' b='4' c='5' d='6' e='7' f='8' g='9'/>";
		assert!(matches!(
			Document::parse_with_options(duplicate, options),
			Err(Error::DuplicateAttribute(_))
		));
		assert!(matches!(
			Document::parse_with_options("<p:r xmlns:p=''/>", options),
			Err(Error::InvalidNamespacePrefix(_))
		));
	}

	#[test]
	fn names_cross_ascii_and_unicode_boundaries() {
		let source =
			"<aé:λz-9· xmlns:aé='urn:x' aé:_λ.2\u{300}='v' xmlnsExtra='ordinary'></aé:λz-9·>";
		let doc = Document::parse(source).unwrap();
		let root = doc.root_element();
		assert_eq!(root.tag_name().name(), "λz-9·");
		assert_eq!(root.tag_name().namespace(), Some("urn:x"));
		assert_eq!(root.attribute(("urn:x", "_λ.2\u{300}")), Some("v"));
		assert_eq!(root.attribute("xmlnsExtra"), Some("ordinary"));
		for source in ["<p:·/>", "<p:\u{300}a/>", "<p:2λ/>", "<p:λ:z/>", "<p:/>"] {
			assert!(matches!(Document::parse(source), Err(Error::InvalidNamespacePrefix(1))));
		}
		for source in ["<·a/>", "<\u{bf}a/>", "<\u{d7}a/>"] {
			assert!(matches!(Document::parse(source), Err(Error::InvalidSyntax(1))));
		}
	}

	#[test]
	fn quoted_and_text_scans_handle_whitespace_and_unicode() {
		let source = "<r a='\t' b=\"\n\" c='\r' d=\"\r\n\" e='pré🙂' \
		              f='&#9;&#xA;&amp;'>pré🙂\t\n&#9;&#xD;&amp;\r\n\r</r>";
		let doc = Document::parse(source).unwrap();
		let root = doc.root_element();
		assert_eq!(root.attributes().map(|a| a.value()).collect::<Vec<_>>(), [
			" ", " ", " ", " ", "pré🙂", "\t\n&"
		],);
		let attr = root.attribute_node("e").unwrap();
		assert_eq!(attr.value().as_ptr(), source[attr.range_value()].as_ptr());
		assert_eq!(root.text(), Some("pré🙂\t\n\t\r&\n\n"));
		for forbidden in ['\u{0}', '\u{fffe}', '\u{ffff}'] {
			let text = format!("<r>é{forbidden}</r>");
			assert!(matches!(Document::parse(&text), Err(Error::InvalidSyntax(5))));
			let attr = format!("<r a='é{forbidden}'/>");
			assert!(matches!(Document::parse(&attr), Err(Error::InvalidSyntax(8))));
		}
	}

	#[test]
	fn markup_terminator_lookahead_handles_overlap_and_eof() {
		let source = "<r><![CDATA[élan]]]]><!--a-b--><?p data??></r>";
		let doc = Document::parse(source).unwrap();
		let mut children = doc.root_element().children();
		assert_eq!(children.next().unwrap().text(), Some("élan]]"));
		assert_eq!(children.next().unwrap().text(), Some("a-b"));
		assert_eq!(&source[children.next().unwrap().range()], "<?p data??>");
		for source in ["<r><!--", "<r><!--a-", "<r><!--a--", "<r><![CDATA[x]]", "<r><?p data?"] {
			assert!(
				matches!(Document::parse(source), Err(Error::UnexpectedEof(pos)) if pos == source.len())
			);
		}
		assert!(matches!(Document::parse("<r><!--a---></r>"), Err(Error::InvalidSyntax(10))));
	}

	#[test]
	fn attributes_require_space_after_a_closing_quote() {
		for source in ["<r a=''b=\"\"/>", "<r a=\"\"b=''/>"] {
			assert!(matches!(Document::parse(source), Err(Error::InvalidSyntax(7))));
		}
	}

	#[test]
	fn dense_attributes_survive_arena_and_scratch_growth() {
		use std::fmt::Write as _;

		let mut source = String::from("<r");
		for i in 0..96 {
			write!(source, " a{i}='x'").unwrap();
		}
		source.push_str("/>");
		let doc = Document::parse(&source).unwrap();
		let root = doc.root_element();
		for (i, attr) in root.attributes().enumerate() {
			assert_eq!(attr.name(), format!("a{i}"));
			assert_eq!(attr.value(), "x");
		}
		assert_eq!(root.attributes().len(), 96);
		assert_eq!(&source[root.attribute_node("a95").unwrap().range()], "a95='x'");
		source.truncate(source.len() - 2);
		let duplicate = source.len() + 1;
		source.push_str(" a95='y'/>");
		assert!(
			matches!(Document::parse(&source), Err(Error::DuplicateAttribute(pos)) if pos == duplicate)
		);
	}

	#[test]
	fn node_limit_applies_to_the_document_and_expanded_markup() {
		let options = ParsingOptions { nodes_limit: 3, ..dtd() };
		assert!(Document::parse_with_options("<svg><g/></svg>", options).is_ok());
		let xml = "<!DOCTYPE svg [<!ENTITY more '<g/><g/>'>]><svg>&more;</svg>";
		assert!(matches!(
			Document::parse_with_options(xml, options),
			Err(Error::NodesLimitExceeded(_))
		));
	}

	#[test]
	fn upfront_attribute_capacity_ignores_equals_in_text() {
		use std::fmt::Write as _;

		let equals_text = format!("<r>{}</r>", "=".repeat(1_000_000));
		let limited = ParsingOptions { nodes_limit: 3, ..ParsingOptions::default() };
		let doc = Document::parse_with_options(&equals_text, limited).unwrap();
		assert_eq!(doc.attributes.len(), 0);
		assert!(
			doc.attributes.capacity() <= 12,
			"attribute capacity {} should be bounded by nodes_limit",
			doc.attributes.capacity()
		);

		let doc_default = Document::parse(&equals_text).unwrap();
		assert_eq!(doc_default.attributes.len(), 0);
		assert!(
			doc_default.attributes.capacity() <= 24,
			"attribute capacity {} should be bounded under default options",
			doc_default.attributes.capacity()
		);

		let max_limit = ParsingOptions { nodes_limit: u32::MAX, ..ParsingOptions::default() };
		let doc_max = Document::parse_with_options(&equals_text, max_limit).unwrap();
		assert!(doc_max.attributes.capacity() <= 24);

		let mut many_attrs = String::from("<r");
		for i in 0..32 {
			write!(many_attrs, " a{i}='é={i}'").unwrap();
		}
		many_attrs.push_str("/>");
		let tight = ParsingOptions { nodes_limit: 2, ..ParsingOptions::default() };
		let doc_many = Document::parse_with_options(&many_attrs, tight).unwrap();
		assert_eq!(doc_many.root_element().attributes().len(), 32);
		assert_eq!(doc_many.root_element().attribute("a31"), Some("é=31"));
	}
}
