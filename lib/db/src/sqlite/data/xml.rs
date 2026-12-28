//! XML validation and formatting for Edit Cell's XML mode.
//!
//! DB4S loads the text into a `QDomDocument` and saves it back indented
//! (shown) or with no whitespace added (written). This does the same over
//! quick-xml: whitespace-only text between tags is dropped, an element
//! holding only text stays on one line, childless elements become `<a/>`,
//! and markup is otherwise kept as written. Errors carry the byte offset,
//! line and column of the problem (Edit Cell underlines it). Documents
//! more than 256 elements deep are rejected before formatting.

use quick_xml::{
	Reader,
	events::{BytesStart, Event},
};

use super::Invalid;

/// Maximum element depth, including the root, before formatting and drop.
const MAX_DEPTH: usize = 256;

/// A parsed node, text kept escaped as written.
#[derive(Debug)]
enum Node {
	Element {
		name:     String,
		start:    String,
		children: Vec<Self>,
	},
	Text(String),
	CData(String),
	Comment(String),
	/// A processing instruction or the XML declaration, between `<?` and
	/// `?>`.
	Pi(String),
	/// The document type declaration, between `<!DOCTYPE ` and `>`.
	DocType(String),
}

impl Node {
	/// Whether `QDom` counts it as text (text and CDATA sections).
	const fn is_text(&self) -> bool {
		matches!(self, Self::Text(_) | Self::CData(_))
	}
}

/// Checks `text` is a well-formed XML document.
pub fn check(text: &str) -> Result<(), Invalid> {
	parse(text).map(drop)
}

/// `text` indented by `indent` spaces per level (Edit Cell shows cells
/// this way, with the editor's tab size).
pub fn pretty(text: &str, indent: usize) -> Result<String, Invalid> {
	let nodes = parse(text)?;
	let mut out = String::with_capacity(text.len() * 2);
	save(&nodes, 0, Some(indent), &mut out);
	Ok(out)
}

/// `text` with no whitespace added between nodes (how Edit Cell writes
/// XML back when auto-format is on).
pub fn compact(text: &str) -> Result<String, Invalid> {
	let nodes = parse(text)?;
	let mut out = String::with_capacity(text.len());
	save(&nodes, 0, None, &mut out);
	Ok(out)
}

/// An event's text, owned.
fn utf8(text: &str) -> String {
	text.to_owned()
}

/// A start tag rebuilt from its name and attributes, attributes checked
/// (quoted, unique) and written `name="value"`.
fn start_tag(text: &str, at: usize, e: &BytesStart<'_>) -> Result<(String, String), Invalid> {
	let name = utf8(e.name().as_ref());
	let mut start = name.clone();
	for attr in e.attributes() {
		let attr = attr.map_err(|err| Invalid::at(text, at, err.to_string()))?;
		let value = utf8(&attr.value);
		start.push(' ');
		start.push_str(&utf8(attr.key.as_ref()));
		start.push_str("=\"");
		start.push_str(&value.replace('"', "&quot;"));
		start.push('"');
	}
	Ok((name, start))
}

/// Whether `name` (between `&` and `;`) is a reference XML knows without
/// a DTD: a predefined entity or a character reference to a legal
/// character.
fn known_reference(name: &str) -> bool {
	if let Some(num) = name.strip_prefix('#') {
		let code = match num.strip_prefix('x') {
			Some(hex) => u32::from_str_radix(hex, 16),
			None => num.parse(),
		};
		return code
			.ok()
			.and_then(char::from_u32)
			.is_some_and(|c| c != '\0');
	}
	matches!(name, "amp" | "lt" | "gt" | "apos" | "quot")
}

/// Parses a whole document into its top-level nodes.
fn parse(text: &str) -> Result<Vec<Node>, Invalid> {
	let mut reader = Reader::from_str(text);
	reader.config_mut().check_comments = true;
	// Open elements: (name, start tag, children so far).
	let mut stack: Vec<(String, String, Vec<Node>)> = Vec::new();
	let mut top: Vec<Node> = Vec::new();
	let mut roots = 0;
	let mut has_doctype = false;
	let mut first = true;
	// Text and references since the last markup, with where it began.
	let mut pending: Option<(usize, String)> = None;
	loop {
		let at = usize::try_from(reader.buffer_position()).unwrap_or(usize::MAX);
		let event = match reader.read_event() {
			Ok(event) => event,
			Err(err) => {
				let pos = usize::try_from(reader.error_position()).unwrap_or(usize::MAX);
				return Err(Invalid::at(text, pos, err.to_string()));
			},
		};
		let is_first = std::mem::replace(&mut first, false);
		match event {
			Event::Text(t) => {
				pending
					.get_or_insert_with(|| (at, String::new()))
					.1
					.push_str(&utf8(&t));
				continue;
			},
			Event::GeneralRef(r) => {
				let name = utf8(&r);
				if !has_doctype && !known_reference(&name) {
					return Err(Invalid::at(
						text,
						at,
						stencil_i18n::tr!("xml.undefined_entity", name = name),
					));
				}
				pending
					.get_or_insert_with(|| (at, String::new()))
					.1
					.push_str(&["&", &name, ";"].concat());
				continue;
			},
			_ => {},
		}
		if let Some((text_at, chunk)) = pending.take()
			&& !chunk.trim_matches([' ', '\t', '\r', '\n']).is_empty()
		{
			match stack.last_mut() {
				Some(open) => open.2.push(Node::Text(chunk)),
				None => return Err(Invalid::at(text, text_at, stencil_i18n::tr!("xml.outside_root"))),
			}
		}
		if stack.len() == MAX_DEPTH && matches!(event, Event::Start(_) | Event::Empty(_)) {
			return Err(Invalid::at(text, at, stencil_i18n::tr!("data.nesting_too_deep")));
		}
		let node = match event {
			Event::Start(e) => {
				if stack.is_empty() {
					roots += 1;
					if roots > 1 {
						return Err(Invalid::at(text, at, stencil_i18n::tr!("xml.trailing_content")));
					}
				}
				let (name, start) = start_tag(text, at, &e)?;
				stack.push((name, start, Vec::new()));
				continue;
			},
			Event::Empty(e) => {
				if stack.is_empty() {
					roots += 1;
					if roots > 1 {
						return Err(Invalid::at(text, at, stencil_i18n::tr!("xml.trailing_content")));
					}
				}
				let (name, start) = start_tag(text, at, &e)?;
				Node::Element { name, start, children: Vec::new() }
			},
			Event::End(_) => {
				// quick-xml has checked that the name matches.
				let Some((name, start, children)) = stack.pop() else {
					return Err(Invalid::at(text, at, stencil_i18n::tr!("xml.unexpected_end")));
				};
				Node::Element { name, start, children }
			},
			Event::CData(c) => {
				if stack.is_empty() {
					return Err(Invalid::at(text, at, stencil_i18n::tr!("xml.cdata_outside_root")));
				}
				Node::CData(utf8(&c))
			},
			Event::Comment(c) => Node::Comment(utf8(&c)),
			Event::Decl(d) => {
				if !is_first {
					return Err(Invalid::at(
						text,
						at,
						stencil_i18n::tr!("xml.declaration_not_at_start"),
					));
				}
				Node::Pi(utf8(&d))
			},
			Event::PI(p) => Node::Pi(utf8(&p)),
			Event::DocType(d) => {
				if roots > 0 || !stack.is_empty() {
					return Err(Invalid::at(text, at, stencil_i18n::tr!("xml.doctype_after_root")));
				}
				has_doctype = true;
				Node::DocType(utf8(&d).trim().to_owned())
			},
			Event::Eof => {
				if let Some((name, ..)) = stack.last() {
					return Err(Invalid::at(
						text,
						text.len(),
						stencil_i18n::tr!("xml.missing_end_tag", name = name),
					));
				}
				if roots == 0 {
					return Err(Invalid::at(text, text.len(), stencil_i18n::tr!("xml.missing_root")));
				}
				return Ok(top);
			},
			Event::Text(_) | Event::GeneralRef(_) => unreachable!("handled above"),
		};
		match stack.last_mut() {
			Some(open) => open.2.push(node),
			None => top.push(node),
		}
	}
}

/// `depth × indent` spaces (none when compact).
fn pad(depth: usize, indent: Option<usize>, out: &mut String) {
	out.extend(std::iter::repeat_n(' ', depth * indent.unwrap_or(0)));
}

/// Writes nodes the way `QDomNode::save` lays them out: markup starts on
/// its own indented line unless it follows text, and ends its line unless
/// text follows it.
fn save(nodes: &[Node], depth: usize, indent: Option<usize>, out: &mut String) {
	for (i, node) in nodes.iter().enumerate() {
		let after_text = i > 0 && nodes[i - 1].is_text();
		let before_text = nodes.get(i + 1).is_some_and(Node::is_text);
		let end_line = |out: &mut String| {
			if !before_text && indent.is_some() {
				out.push('\n');
			}
		};
		match node {
			Node::Text(t) => out.push_str(t),
			Node::CData(c) => {
				out.push_str("<![CDATA[");
				out.push_str(c);
				out.push_str("]]>");
			},
			Node::Element { name, start, children } => {
				if !after_text {
					pad(depth, indent, out);
				}
				out.push('<');
				out.push_str(start);
				if children.is_empty() {
					out.push_str("/>");
				} else {
					out.push('>');
					if !children[0].is_text() && indent.is_some() {
						out.push('\n');
					}
					save(children, depth + 1, indent, out);
					if !children[children.len() - 1].is_text() {
						pad(depth, indent, out);
					}
					out.push_str("</");
					out.push_str(name);
					out.push('>');
				}
				end_line(out);
			},
			Node::Comment(c) => {
				if !after_text {
					pad(depth, indent, out);
				}
				out.push_str("<!--");
				out.push_str(c);
				out.push_str("-->");
				end_line(out);
			},
			Node::Pi(p) => {
				out.push_str("<?");
				out.push_str(p);
				out.push_str("?>\n");
			},
			Node::DocType(d) => {
				out.push_str("<!DOCTYPE ");
				out.push_str(d);
				out.push_str(">\n");
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::{MAX_DEPTH, check, compact, pretty};

	const DOC: &str = "<?xml version=\"1.0\"?>\n<root a='1' b=\"x\">\n  <item>one &amp; \
	                   two</item>\n  <empty></empty>\n  <!-- note -->\n  <mixed>hi <b>there</b> \
	                   you</mixed><![CDATA[<raw>]]>\n</root>";

	#[test]
	fn pretty_indents_like_qdom() {
		assert_eq!(
			pretty(DOC, 4).unwrap(),
			"<?xml version=\"1.0\"?>\n<root a=\"1\" b=\"x\">\n    <item>one &amp; two</item>\n    \
			 <empty/>\n    <!-- note -->\n    <mixed>hi <b>there</b> \
			 you</mixed><![CDATA[<raw>]]></root>\n"
		);
	}

	#[test]
	fn compact_adds_no_whitespace() {
		assert_eq!(
			compact(DOC).unwrap(),
			"<?xml version=\"1.0\"?>\n<root a=\"1\" b=\"x\"><item>one &amp; two</item><empty/><!-- \
			 note --><mixed>hi <b>there</b> you</mixed><![CDATA[<raw>]]></root>"
		);
		assert_eq!(compact("<a q='say \"hi\"'/>").unwrap(), "<a q=\"say &quot;hi&quot;\"/>");
	}

	#[test]
	fn formats_elements_at_the_depth_limit() {
		let open = "<a>".repeat(MAX_DEPTH - 1);
		let close = "</a>".repeat(MAX_DEPTH - 1);
		let expected = format!("{open}<leaf/>{close}");
		let deepest_line = format!("{}<leaf/>", " ".repeat(MAX_DEPTH - 1));
		for leaf in ["<leaf/>", "<leaf></leaf>"] {
			let doc = format!("{open}{leaf}{close}");
			check(&doc).unwrap();
			assert_eq!(compact(&doc).unwrap(), expected);
			let formatted = pretty(&doc, 1).unwrap();
			assert!(formatted.lines().any(|line| line == deepest_line));
		}
	}

	#[test]
	fn rejects_the_first_element_beyond_the_depth_limit() {
		let open = "<a>".repeat(MAX_DEPTH);
		let close = "</a>".repeat(MAX_DEPTH);
		for leaf in ["<leaf/>", "<leaf></leaf>"] {
			let doc = format!("{open}\n  {leaf}{close}");
			let err = check(&doc).unwrap_err();
			assert_eq!((err.offset, err.line, err.column), (open.len() + 3, 2, 3));
			assert_eq!(compact(&doc).unwrap_err(), err);
			assert_eq!(pretty(&doc, 4).unwrap_err(), err);
		}
	}

	#[test]
	fn errors_point_at_the_problem() {
		let err = check("<a>\n  <b>\n</a>").unwrap_err();
		assert_eq!(err.line, 3);
		let err = check("<a>\n<b>").unwrap_err();
		assert!(err.message.contains("</b>"), "{}", err.message);
		assert_eq!((err.line, err.column), (2, 4));
		let err = check("<a/><b/>").unwrap_err();
		assert_eq!(err.offset, 4);
		assert!(check("<a>&nbsp;</a>").is_err());
		assert!(check("<a>&#169;&lt;</a>").is_ok());
		assert!(check("<a x='1' x='2'/>").is_err());
		assert!(check("text").is_err());
		assert!(check("").is_err());
		assert!(check("<a/>trailing").is_err());
		assert!(check("<a><!-- x -- y --></a>").is_err());
		assert!(check("<!DOCTYPE a [<!ENTITY e \"v\">]><a>&e;</a>").is_ok());
	}
}
