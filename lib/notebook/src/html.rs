//! A tolerant HTML fragment parser for rich outputs (`text/html`: pandas
//! tables, `IPython.display.HTML`, library reprs), built for rendering the
//! fragment natively.
//!
//! It follows HTML's tokenizer closely enough for real output: tag and
//! attribute names are lowercased (kept as written inside `<svg>`/`<math>`,
//! whose names are case-sensitive), attributes may be quoted, unquoted or
//! valueless, void elements take no children, `p`/`li`/`dt`/`dd`/`tr`/`td`/
//! `th`/`thead`/`tbody`/`tfoot`/`option` close implicitly, a stray end tag is
//! ignored and one closing an ancestor closes the elements left open inside
//! it. Named and numeric character references are decoded; comments, doctypes
//! and processing instructions are dropped; `<script>`, `<style>`,
//! `<textarea>`, `<title>` (and `xmp`, `iframe`, `noembed`, `noframes`)
//! contain raw text. `html`/`head`/`body` tags are dropped, their content
//! kept. Whitespace-only text directly inside table rows and sections,
//! `colgroup`, `select` and lists is dropped (HTML never renders it);
//! other text is kept verbatim.
//!
//! The tree builder is not HTML's full insertion-mode machine: there is no
//! foster parenting of text misplaced inside tables and no implied `tbody`.
//! Like browsers' parsers (Blink's past 512), it bounds the tree's depth:
//! inside 128 open elements, an element is added empty where it starts and
//! its content goes on in the innermost element kept, so the native views
//! that build and lay the tree out recursively stay within their stack.

use std::borrow::Cow;

/// A node of a parsed fragment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
	/// An element.
	Element {
		/// Its tag name (lowercase outside `svg`/`math`).
		tag:      String,
		/// Its attributes in source order, values decoded; the first of
		/// duplicate names wins.
		attrs:    Vec<(String, String)>,
		/// Its children.
		children: Vec<Self>,
	},
	/// Text, character references decoded.
	Text(String),
}

/// `html` parsed as a fragment.
pub fn parse(html: &str) -> Vec<Node> {
	let mut tree = Tree::default();
	let bytes = html.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		let Some(lt) = memchr(b'<', &bytes[i..]).map(|k| i + k) else {
			tree.text(&decode(&html[i..], false));
			break;
		};
		if lt > i {
			tree.text(&decode(&html[i..lt], false));
		}
		i = markup(html, lt, &mut tree);
	}
	tree.finish()
}

/// Whether the fragment runs script or embeds documents: `<script>`,
/// `<iframe>`, `<object>`, `<embed>`, an `on…` event handler attribute or a
/// `javascript:` URL.
pub fn has_script(nodes: &[Node]) -> bool {
	nodes.iter().any(|node| match node {
		Node::Text(_) => false,
		Node::Element { tag, attrs, children } => {
			tag.eq_ignore_ascii_case("script")
				|| tag.eq_ignore_ascii_case("iframe")
				|| tag.eq_ignore_ascii_case("object")
				|| tag.eq_ignore_ascii_case("embed")
				|| attrs.iter().any(|(name, value)| {
					(name.len() > 2 && name.as_bytes()[..2].eq_ignore_ascii_case(b"on"))
						|| (matches!(
							name.to_ascii_lowercase().as_str(),
							"href" | "src" | "action" | "formaction" | "xlink:href" | "data"
						) && javascript_url(value))
				})
				|| has_script(children)
		},
	})
}

/// Whether `url` uses the `javascript:` scheme (ignoring the whitespace and
/// control characters browsers ignore in it).
fn javascript_url(url: &str) -> bool {
	let mut scheme = url
		.chars()
		.filter(|c| !c.is_ascii_whitespace() && !c.is_control());
	"javascript:"
		.chars()
		.all(|want| scheme.next().is_some_and(|c| c.eq_ignore_ascii_case(&want)))
}

/// The first `needle` in `haystack`.
fn memchr(needle: u8, haystack: &[u8]) -> Option<usize> {
	xutf::find::<xutf::Utf8>(haystack, &[needle])
}

/// HTML whitespace.
const fn is_space(b: u8) -> bool {
	matches!(b, b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

/// Elements that never have children.
const VOID: &[&str] = &[
	"area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "meta", "param",
	"source", "track", "wbr",
];

/// Elements whose content is text up to their end tag.
const RAW_TEXT: &[&str] =
	&["script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes"];

/// Raw text elements whose text still decodes character references.
const ESCAPABLE_RAW_TEXT: &[&str] = &["textarea", "title"];

/// Start tags that close an open `p`.
const CLOSES_P: &[&str] = &[
	"address",
	"article",
	"aside",
	"blockquote",
	"details",
	"dialog",
	"dir",
	"div",
	"dl",
	"fieldset",
	"figcaption",
	"figure",
	"footer",
	"form",
	"h1",
	"h2",
	"h3",
	"h4",
	"h5",
	"h6",
	"header",
	"hgroup",
	"hr",
	"li",
	"dd",
	"dt",
	"listing",
	"main",
	"menu",
	"nav",
	"ol",
	"p",
	"pre",
	"section",
	"summary",
	"table",
	"ul",
	"xmp",
];

/// Elements an implied or explicit end tag never closes through.
const SCOPE: &[&str] =
	&["applet", "caption", "html", "table", "td", "th", "marquee", "object", "template", "button"];

/// Parents whose whitespace-only text is dropped.
const NO_WHITESPACE: &[&str] =
	&["table", "thead", "tbody", "tfoot", "tr", "colgroup", "select", "ul", "ol", "dl"];

/// Open elements inside which a start tag adds its element empty.
const MAX_DEPTH: usize = 128;

/// An element still open.
struct Open {
	tag:      String,
	attrs:    Vec<(String, String)>,
	children: Vec<Node>,
	/// Inside `svg` or `math`.
	foreign:  bool,
}

/// The tree under construction.
#[derive(Default)]
struct Tree {
	root:  Vec<Node>,
	stack: Vec<Open>,
}

impl Tree {
	/// The children list nodes go into now: the innermost open element's,
	/// or past [`MAX_DEPTH`] the innermost kept one's.
	fn children(&mut self) -> &mut Vec<Node> {
		let kept = self.stack.len().min(MAX_DEPTH);
		match self.stack[..kept].last_mut() {
			Some(open) => &mut open.children,
			None => &mut self.root,
		}
	}

	fn foreign(&self) -> bool {
		self.stack.last().is_some_and(|open| open.foreign)
	}

	/// Appends text, merging with a preceding text node.
	fn text(&mut self, text: &str) {
		if text.is_empty() {
			return;
		}
		if text.bytes().all(is_space)
			&& self
				.stack
				.last()
				.is_some_and(|open| NO_WHITESPACE.contains(&open.tag.as_str()))
		{
			return;
		}
		let children = self.children();
		if let Some(Node::Text(last)) = children.last_mut() {
			last.push_str(text);
		} else {
			children.push(Node::Text(text.to_owned()));
		}
	}

	/// Closes the innermost open element (one past [`MAX_DEPTH`] was added
	/// when it started).
	fn pop(&mut self) {
		if let Some(open) = self.stack.pop()
			&& self.stack.len() < MAX_DEPTH
		{
			let node =
				Node::Element { tag: open.tag, attrs: open.attrs, children: open.children };
			self.children().push(node);
		}
	}

	/// Closes open elements until `depth` remain.
	fn close_to(&mut self, depth: usize) {
		while self.stack.len() > depth {
			self.pop();
		}
	}

	/// The depth of the innermost open element named one of `tags`, not
	/// searching past an element named in `bounds`.
	fn find(&self, tags: &[&str], bounds: &[&str]) -> Option<usize> {
		for (depth, open) in self.stack.iter().enumerate().rev() {
			if tags.iter().any(|tag| open.tag.eq_ignore_ascii_case(tag)) {
				return Some(depth);
			}
			if bounds.contains(&open.tag.as_str()) {
				return None;
			}
		}
		None
	}

	/// Closes the innermost open `tags` element (and everything inside it),
	/// unless `bounds` intervene.
	fn close(&mut self, tags: &[&str], bounds: &[&str]) {
		if let Some(depth) = self.find(tags, bounds) {
			self.close_to(depth);
		}
	}

	/// Whether the innermost open element is `tag`.
	fn current_is(&self, tags: &[&str]) -> bool {
		self
			.stack
			.last()
			.is_some_and(|open| tags.contains(&open.tag.as_str()))
	}

	/// A start tag: closes what it implies closed, then opens it.
	fn start(&mut self, name: &str, attrs: Vec<(String, String)>) {
		let lower = name.to_ascii_lowercase();
		let foreign = self.foreign();
		if !foreign {
			match lower.as_str() {
				"html" | "head" | "body" => return,
				"li" => self.close(&["li"], &["ul", "ol", "menu", "dir", "td", "th", "table"]),
				"dt" | "dd" => self.close(&["dt", "dd"], &["dl", "td", "th", "table"]),
				"tr" => self.close(&["tr"], &["table", "thead", "tbody", "tfoot"]),
				"td" | "th" => self.close(&["td", "th"], &["tr", "table"]),
				"thead" | "tbody" | "tfoot" => self.close(&["thead", "tbody", "tfoot"], &["table"]),
				"caption" | "colgroup" => self.close(&["tr", "thead", "tbody", "tfoot"], &["table"]),
				"option" => {
					if self.current_is(&["option"]) {
						self.pop();
					}
				},
				"optgroup" => {
					if self.current_is(&["option"]) {
						self.pop();
					}
					if self.current_is(&["optgroup"]) {
						self.pop();
					}
				},
				"h1" | "h2" | "h3" | "h4" | "h5" | "h6"
					if self.current_is(&["h1", "h2", "h3", "h4", "h5", "h6"]) =>
				{
					self.pop();
				},
				_ => {},
			}
			if CLOSES_P.contains(&lower.as_str()) {
				self.close(&["p"], SCOPE);
			}
		}
		let is_foreign = foreign || lower == "svg" || lower == "math";
		let tag = if foreign { name.to_owned() } else { lower };
		if self.stack.len() >= MAX_DEPTH {
			let node = Node::Element { tag: tag.clone(), attrs, children: Vec::new() };
			self.children().push(node);
			self.stack.push(Open {
				tag,
				attrs: Vec::new(),
				children: Vec::new(),
				foreign: is_foreign,
			});
			return;
		}
		self
			.stack
			.push(Open { tag, attrs, children: Vec::new(), foreign: is_foreign });
	}

	/// An end tag: closes the open element it names, if any.
	fn end(&mut self, name: &str) {
		let lower = name.to_ascii_lowercase();
		let bounds: &[&str] = match lower.as_str() {
			"html" | "head" | "body" => return,
			"br" => {
				self.start("br", Vec::new());
				self.pop();
				return;
			},
			"table" => &[],
			"tbody" | "thead" | "tfoot" | "tr" | "td" | "th" | "caption" | "colgroup" => &["table"],
			"li" => &["ul", "ol", "td", "th", "table"],
			"dd" | "dt" => &["dl", "td", "th", "table"],
			"option" | "optgroup" => &["select"],
			_ => SCOPE,
		};
		self.close(&[lower.as_str()], bounds);
	}

	fn finish(mut self) -> Vec<Node> {
		self.close_to(0);
		self.root
	}
}

/// Parses the markup starting with the `<` at `at`; returns where text
/// resumes.
fn markup(html: &str, at: usize, tree: &mut Tree) -> usize {
	let bytes = html.as_bytes();
	let rest = &html[at..];
	match bytes.get(at + 1) {
		Some(b'!') => {
			if let Some(body) = rest.strip_prefix("<!--") {
				// `<!-->` and `<!--->` are empty comments.
				if body.starts_with('>') {
					return at + 5;
				}
				if body.starts_with("->") {
					return at + 6;
				}
				return body.find("-->").map_or(html.len(), |k| at + 4 + k + 3);
			}
			if let Some((open, body)) = rest.split_at_checked(9)
				&& open.eq_ignore_ascii_case("<![CDATA[")
			{
				let end = body.find("]]>").unwrap_or(body.len());
				if tree.foreign() {
					tree.text(&body[..end]);
				}
				return (at + 9 + end + 3).min(html.len());
			}
			skip_past(bytes, at + 2, b'>')
		},
		Some(b'?') => skip_past(bytes, at + 2, b'>'),
		Some(b'/') => match bytes.get(at + 2) {
			Some(b) if b.is_ascii_alphabetic() => {
				let (name, end) = tag_name(html, at + 2);
				tree.end(name);
				skip_past(bytes, end, b'>')
			},
			Some(b'>') => at + 3,
			Some(_) => skip_past(bytes, at + 2, b'>'),
			None => {
				tree.text("</");
				html.len()
			},
		},
		Some(b) if b.is_ascii_alphabetic() => start_tag(html, at + 1, tree),
		_ => {
			tree.text("<");
			at + 1
		},
	}
}

/// The index after the next `byte` from `from` (the end when there is none).
fn skip_past(bytes: &[u8], from: usize, byte: u8) -> usize {
	bytes
		.get(from..)
		.and_then(|tail| memchr(byte, tail))
		.map_or(bytes.len(), |k| from + k + 1)
}

/// The tag name starting at `at` and where it ends.
fn tag_name(html: &str, at: usize) -> (&str, usize) {
	let bytes = html.as_bytes();
	let mut end = at;
	while end < bytes.len() && !is_space(bytes[end]) && bytes[end] != b'/' && bytes[end] != b'>' {
		end += 1;
	}
	(&html[at..end], end)
}

/// A start tag whose name starts at `at`; returns where text resumes.
fn start_tag(html: &str, at: usize, tree: &mut Tree) -> usize {
	let bytes = html.as_bytes();
	let (name, mut i) = tag_name(html, at);
	let foreign =
		tree.foreign() || name.eq_ignore_ascii_case("svg") || name.eq_ignore_ascii_case("math");
	let mut attrs: Vec<(String, String)> = Vec::new();
	let mut self_closing = false;
	loop {
		while i < bytes.len() && is_space(bytes[i]) {
			i += 1;
		}
		match bytes.get(i) {
			// A tag cut off by the end of the input is dropped, as HTML does.
			None => return html.len(),
			Some(b'>') => {
				i += 1;
				break;
			},
			Some(b'/') => {
				if bytes.get(i + 1) == Some(&b'>') {
					self_closing = true;
					i += 2;
					break;
				}
				i += 1;
				continue;
			},
			Some(_) => {},
		}
		let start = i;
		i += 1;
		while i < bytes.len() && !is_space(bytes[i]) && !matches!(bytes[i], b'/' | b'>' | b'=') {
			i += 1;
		}
		let attr = &html[start..i];
		let attr = if foreign {
			attr.to_owned()
		} else {
			attr.to_ascii_lowercase()
		};
		while i < bytes.len() && is_space(bytes[i]) {
			i += 1;
		}
		let mut value = Cow::Borrowed("");
		if bytes.get(i) == Some(&b'=') {
			i += 1;
			while i < bytes.len() && is_space(bytes[i]) {
				i += 1;
			}
			if let Some(&quote @ (b'"' | b'\'')) = bytes.get(i) {
				let from = i + 1;
				let Some(len) = bytes.get(from..).and_then(|tail| memchr(quote, tail)) else {
					return html.len();
				};
				value = decode(&html[from..from + len], true);
				i = from + len + 1;
			} else {
				let from = i;
				while i < bytes.len() && !is_space(bytes[i]) && bytes[i] != b'>' {
					i += 1;
				}
				value = decode(&html[from..i], true);
			}
		}
		if !attrs.iter().any(|(existing, _)| *existing == attr) {
			attrs.push((attr, value.into_owned()));
		}
	}
	let lower = name.to_ascii_lowercase();
	let depth = tree.stack.len();
	tree.start(name, attrs);
	if tree.stack.len() == depth {
		// Dropped (`html`, `body`, …).
		return i;
	}
	if VOID.contains(&lower.as_str()) || (self_closing && foreign) {
		tree.pop();
		return i;
	}
	if !foreign && RAW_TEXT.contains(&lower.as_str()) {
		let (text, resume) = raw_text(html, i, &lower);
		if ESCAPABLE_RAW_TEXT.contains(&lower.as_str()) {
			tree.text(&decode(text, false));
		} else {
			tree.text(text);
		}
		tree.pop();
		return resume;
	}
	i
}

/// The raw text of a `tag` element starting at `at`, and where markup resumes
/// after its end tag.
fn raw_text<'a>(html: &'a str, at: usize, tag: &str) -> (&'a str, usize) {
	let bytes = html.as_bytes();
	let mut i = at;
	while let Some(k) = bytes.get(i..).and_then(|tail| memchr(b'<', tail)) {
		let lt = i + k;
		let name = lt + 2;
		if bytes.get(lt + 1) == Some(&b'/')
			&& bytes.len() >= name + tag.len()
			&& bytes[name..name + tag.len()].eq_ignore_ascii_case(tag.as_bytes())
			&& bytes
				.get(name + tag.len())
				.is_none_or(|b| is_space(*b) || matches!(b, b'/' | b'>'))
		{
			return (&html[at..lt], skip_past(bytes, name + tag.len(), b'>'));
		}
		i = lt + 1;
	}
	(&html[at..], html.len())
}

/// `text` with character references decoded. In attribute values a legacy
/// reference without `;` followed by an alphanumeric or `=` stays literal.
fn decode(text: &str, attr: bool) -> Cow<'_, str> {
	if !text.contains('&') {
		return Cow::Borrowed(text);
	}
	let bytes = text.as_bytes();
	let mut out = String::with_capacity(text.len());
	let mut start = 0;
	let mut i = 0;
	while let Some(k) = memchr(b'&', &bytes[i..]) {
		let amp = i + k;
		out.push_str(&text[start..amp]);
		if let Some((decoded, end)) = reference(text, amp + 1, attr) {
			out.push_str(decoded.as_ref());
			start = end;
		} else {
			out.push('&');
			start = amp + 1;
		}
		i = start;
	}
	out.push_str(&text[start..]);
	Cow::Owned(out)
}

/// The character reference after an `&` at `at - 1`: its text and where it
/// ends.
fn reference(text: &str, at: usize, attr: bool) -> Option<(Cow<'static, str>, usize)> {
	let bytes = text.as_bytes();
	if bytes.get(at) == Some(&b'#') {
		let (radix, from) = match bytes.get(at + 1) {
			Some(b'x' | b'X') => (16, at + 2),
			_ => (10, at + 1),
		};
		let mut end = from;
		let mut value: u32 = 0;
		while let Some(digit) = bytes.get(end).and_then(|b| char::from(*b).to_digit(radix)) {
			value = value.saturating_mul(radix).saturating_add(digit);
			end += 1;
		}
		if end == from {
			return None;
		}
		if bytes.get(end) == Some(&b';') {
			end += 1;
		}
		return Some((Cow::Owned(numeric(value).to_string()), end));
	}
	let mut end = at;
	while bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
		end += 1;
	}
	if end == at {
		return None;
	}
	let name = &text[at..end];
	if bytes.get(end) == Some(&b';')
		&& let Some((_, value, _)) = lookup(name)
	{
		return Some((Cow::Borrowed(value), end + 1));
	}
	// Legacy references: the longest prefix that is one, without `;`.
	for len in (2..=name.len().min(MAX_LEGACY)).rev() {
		if let Some((_, value, true)) = lookup(&name[..len]) {
			let next = bytes.get(at + len);
			if attr && next.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'=') {
				return None;
			}
			return Some((Cow::Borrowed(value), at + len));
		}
	}
	None
}

/// Longest legacy (semicolon-optional) entity name.
const MAX_LEGACY: usize = 6;

/// A named reference's entry.
fn lookup(name: &str) -> Option<&'static (&'static str, &'static str, bool)> {
	ENTITIES
		.binary_search_by(|(entry, ..)| entry.cmp(&name))
		.ok()
		.map(|i| &ENTITIES[i])
}

/// A numeric reference's character: Windows-1252 for 0x80–0x9F as HTML
/// does, U+FFFD for zero, surrogates and values beyond Unicode.
fn numeric(value: u32) -> char {
	const WINDOWS_1252: [char; 32] = [
		'€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž',
		'\u{8f}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}',
		'ž', 'Ÿ',
	];
	match value {
		0 => char::REPLACEMENT_CHARACTER,
		0x80..=0x9f => WINDOWS_1252[usize::try_from(value - 0x80).unwrap_or(0)],
		value => char::from_u32(value).unwrap_or(char::REPLACEMENT_CHARACTER),
	}
}

/// Named character references (the HTML 4 set and common HTML5 names), sorted
/// by name in byte order; the flag marks legacy names HTML also decodes
/// without the closing `;`.
const ENTITIES: &[(&str, &str, bool)] = &[
	("AElig", "Æ", true),
	("AMP", "&", true),
	("Aacute", "Á", true),
	("Acirc", "Â", true),
	("Agrave", "À", true),
	("Alpha", "Α", false),
	("Aring", "Å", true),
	("Atilde", "Ã", true),
	("Auml", "Ä", true),
	("Beta", "Β", false),
	("COPY", "©", true),
	("Ccedil", "Ç", true),
	("Chi", "Χ", false),
	("Dagger", "‡", false),
	("Delta", "Δ", false),
	("ETH", "Ð", true),
	("Eacute", "É", true),
	("Ecirc", "Ê", true),
	("Egrave", "È", true),
	("EmptySmallSquare", "◻", false),
	("Epsilon", "Ε", false),
	("Eta", "Η", false),
	("Euml", "Ë", true),
	("GT", ">", true),
	("Gamma", "Γ", false),
	("Hat", "^", false),
	("Iacute", "Í", true),
	("Icirc", "Î", true),
	("Igrave", "Ì", true),
	("Iota", "Ι", false),
	("Iuml", "Ï", true),
	("Kappa", "Κ", false),
	("LT", "<", true),
	("Lambda", "Λ", false),
	("Mu", "Μ", false),
	("NewLine", "\u{a}", false),
	("Ntilde", "Ñ", true),
	("Nu", "Ν", false),
	("OElig", "Œ", false),
	("Oacute", "Ó", true),
	("Ocirc", "Ô", true),
	("Ograve", "Ò", true),
	("Omega", "Ω", false),
	("Omicron", "Ο", false),
	("Oslash", "Ø", true),
	("Otilde", "Õ", true),
	("Ouml", "Ö", true),
	("Phi", "Φ", false),
	("Pi", "Π", false),
	("Prime", "″", false),
	("Psi", "Ψ", false),
	("QUOT", "\"", true),
	("REG", "®", true),
	("Rho", "Ρ", false),
	("Scaron", "Š", false),
	("Sigma", "Σ", false),
	("THORN", "Þ", true),
	("TRADE", "™", false),
	("Tab", "\u{9}", false),
	("Tau", "Τ", false),
	("Theta", "Θ", false),
	("Uacute", "Ú", true),
	("Ucirc", "Û", true),
	("Ugrave", "Ù", true),
	("Upsilon", "Υ", false),
	("Uuml", "Ü", true),
	("Xi", "Ξ", false),
	("Yacute", "Ý", true),
	("Yuml", "Ÿ", false),
	("ZeroWidthSpace", "\u{200b}", false),
	("Zeta", "Ζ", false),
	("aacute", "á", true),
	("acirc", "â", true),
	("acute", "´", true),
	("aelig", "æ", true),
	("agrave", "à", true),
	("alefsym", "ℵ", false),
	("aleph", "ℵ", false),
	("alpha", "α", false),
	("amp", "&", true),
	("and", "∧", false),
	("ang", "∠", false),
	("angle", "∠", false),
	("apos", "'", false),
	("approx", "≈", false),
	("aring", "å", true),
	("ast", "*", false),
	("asymp", "≈", false),
	("atilde", "ã", true),
	("auml", "ä", true),
	("bdquo", "„", false),
	("because", "∵", false),
	("beta", "β", false),
	("bigstar", "★", false),
	("blacksquare", "▪", false),
	("brvbar", "¦", true),
	("bsol", "\\", false),
	("bull", "•", false),
	("bullet", "•", false),
	("cap", "∩", false),
	("ccedil", "ç", true),
	("cedil", "¸", true),
	("cent", "¢", true),
	("centerdot", "·", false),
	("check", "✓", false),
	("checkmark", "✓", false),
	("chi", "χ", false),
	("cir", "○", false),
	("circ", "ˆ", false),
	("circledR", "®", false),
	("clubs", "♣", false),
	("colon", ":", false),
	("comma", ",", false),
	("commat", "@", false),
	("cong", "≅", false),
	("copy", "©", true),
	("crarr", "↵", false),
	("cross", "✗", false),
	("cup", "∪", false),
	("curren", "¤", true),
	("dArr", "⇓", false),
	("dagger", "†", false),
	("darr", "↓", false),
	("dash", "‐", false),
	("deg", "°", true),
	("delta", "δ", false),
	("diams", "♦", false),
	("div", "÷", false),
	("divide", "÷", true),
	("dollar", "$", false),
	("dtri", "▿", false),
	("eacute", "é", true),
	("ecirc", "ê", true),
	("egrave", "è", true),
	("ell", "ℓ", false),
	("empty", "∅", false),
	("emptyset", "∅", false),
	("emsp", "\u{2003}", false),
	("ensp", "\u{2002}", false),
	("epsi", "ε", false),
	("epsilon", "ε", false),
	("equals", "=", false),
	("equiv", "≡", false),
	("eta", "η", false),
	("eth", "ð", true),
	("euml", "ë", true),
	("euro", "€", false),
	("excl", "!", false),
	("exist", "∃", false),
	("female", "♀", false),
	("flat", "♭", false),
	("fnof", "ƒ", false),
	("forall", "∀", false),
	("frac12", "½", true),
	("frac13", "⅓", false),
	("frac14", "¼", true),
	("frac23", "⅔", false),
	("frac34", "¾", true),
	("frasl", "⁄", false),
	("gamma", "γ", false),
	("ge", "≥", false),
	("geq", "≥", false),
	("grave", "`", false),
	("gt", ">", true),
	("hArr", "⇔", false),
	("hairsp", "\u{200a}", false),
	("half", "½", false),
	("harr", "↔", false),
	("hbar", "ℏ", false),
	("hearts", "♥", false),
	("hellip", "…", false),
	("horbar", "―", false),
	("hyphen", "‐", false),
	("iacute", "í", true),
	("icirc", "î", true),
	("iexcl", "¡", true),
	("igrave", "ì", true),
	("image", "ℑ", false),
	("infin", "∞", false),
	("int", "∫", false),
	("iota", "ι", false),
	("iquest", "¿", true),
	("isin", "∈", false),
	("iuml", "ï", true),
	("kappa", "κ", false),
	("lArr", "⇐", false),
	("lambda", "λ", false),
	("lang", "⟨", false),
	("langle", "⟨", false),
	("laquo", "«", true),
	("larr", "←", false),
	("lbrace", "{", false),
	("lceil", "⌈", false),
	("lcub", "{", false),
	("ldquo", "“", false),
	("ldquor", "„", false),
	("le", "≤", false),
	("leq", "≤", false),
	("lfloor", "⌊", false),
	("lowast", "∗", false),
	("lowbar", "_", false),
	("loz", "◊", false),
	("lozenge", "◊", false),
	("lpar", "(", false),
	("lrm", "\u{200e}", false),
	("lsaquo", "‹", false),
	("lsqb", "[", false),
	("lsquo", "‘", false),
	("lsquor", "‚", false),
	("lt", "<", true),
	("ltri", "◃", false),
	("macr", "¯", true),
	("male", "♂", false),
	("map", "↦", false),
	("mapsto", "↦", false),
	("mdash", "—", false),
	("micro", "µ", true),
	("middot", "·", true),
	("minus", "−", false),
	("mldr", "…", false),
	("mu", "μ", false),
	("nabla", "∇", false),
	("natural", "♮", false),
	("nbsp", "\u{a0}", true),
	("ndash", "–", false),
	("ne", "≠", false),
	("nequiv", "≢", false),
	("ni", "∋", false),
	("nldr", "‥", false),
	("not", "¬", true),
	("notin", "∉", false),
	("nsub", "⊄", false),
	("ntilde", "ñ", true),
	("nu", "ν", false),
	("num", "#", false),
	("oacute", "ó", true),
	("ocirc", "ô", true),
	("oelig", "œ", false),
	("ograve", "ò", true),
	("oline", "‾", false),
	("omega", "ω", false),
	("omicron", "ο", false),
	("oplus", "⊕", false),
	("or", "∨", false),
	("ordf", "ª", true),
	("ordm", "º", true),
	("oslash", "ø", true),
	("otilde", "õ", true),
	("otimes", "⊗", false),
	("ouml", "ö", true),
	("para", "¶", true),
	("part", "∂", false),
	("percnt", "%", false),
	("period", ".", false),
	("permil", "‰", false),
	("perp", "⊥", false),
	("phi", "φ", false),
	("phone", "☎", false),
	("pi", "π", false),
	("piv", "ϖ", false),
	("planck", "ℏ", false),
	("plus", "+", false),
	("plusmn", "±", true),
	("pm", "±", false),
	("pound", "£", true),
	("prime", "′", false),
	("prod", "∏", false),
	("prop", "∝", false),
	("psi", "ψ", false),
	("quest", "?", false),
	("quot", "\"", true),
	("rArr", "⇒", false),
	("radic", "√", false),
	("rang", "⟩", false),
	("rangle", "⟩", false),
	("raquo", "»", true),
	("rarr", "→", false),
	("rbrace", "}", false),
	("rceil", "⌉", false),
	("rcub", "}", false),
	("rdquo", "”", false),
	("rdquor", "”", false),
	("real", "ℜ", false),
	("reg", "®", true),
	("rfloor", "⌋", false),
	("rho", "ρ", false),
	("rlm", "\u{200f}", false),
	("rpar", ")", false),
	("rsaquo", "›", false),
	("rsqb", "]", false),
	("rsquo", "’", false),
	("rsquor", "’", false),
	("rtri", "▹", false),
	("sbquo", "‚", false),
	("scaron", "š", false),
	("sdot", "⋅", false),
	("sect", "§", true),
	("semi", ";", false),
	("sharp", "♯", false),
	("shy", "\u{ad}", true),
	("sigma", "σ", false),
	("sigmaf", "ς", false),
	("sim", "∼", false),
	("slarr", "←", false),
	("sol", "/", false),
	("spades", "♠", false),
	("squ", "□", false),
	("square", "□", false),
	("srarr", "→", false),
	("star", "☆", false),
	("starf", "★", false),
	("sub", "⊂", false),
	("sube", "⊆", false),
	("sum", "∑", false),
	("sung", "♪", false),
	("sup", "⊃", false),
	("sup1", "¹", true),
	("sup2", "²", true),
	("sup3", "³", true),
	("supe", "⊇", false),
	("szlig", "ß", true),
	("tau", "τ", false),
	("there4", "∴", false),
	("therefore", "∴", false),
	("theta", "θ", false),
	("thetasym", "ϑ", false),
	("thinsp", "\u{2009}", false),
	("thorn", "þ", true),
	("tilde", "˜", false),
	("times", "×", true),
	("trade", "™", false),
	("triangle", "▵", false),
	("uArr", "⇑", false),
	("uacute", "ú", true),
	("uarr", "↑", false),
	("ucirc", "û", true),
	("ugrave", "ù", true),
	("uml", "¨", true),
	("upsih", "ϒ", false),
	("upsilon", "υ", false),
	("utri", "▵", false),
	("uuml", "ü", true),
	("varepsilon", "ϵ", false),
	("verbar", "|", false),
	("vert", "|", false),
	("weierp", "℘", false),
	("xi", "ξ", false),
	("yacute", "ý", true),
	("yen", "¥", true),
	("yuml", "ÿ", true),
	("zeta", "ζ", false),
	("zwj", "\u{200d}", false),
	("zwnj", "\u{200c}", false),
];

#[cfg(test)]
mod tests {
	use super::*;

	/// A compact rendering: `tag[attrs](children)`, text quoted.
	fn show(nodes: &[Node]) -> String {
		use std::fmt::Write as _;

		let mut out = String::new();
		for node in nodes {
			match node {
				Node::Text(text) => {
					let _ = write!(out, "{text:?}");
				},
				Node::Element { tag, attrs, children } => {
					out.push_str(tag);
					if !attrs.is_empty() {
						let attrs: Vec<String> =
							attrs.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
						let _ = write!(out, "[{}]", attrs.join(" "));
					}
					if !children.is_empty() {
						let _ = write!(out, "({})", show(children));
					}
				},
			}
			out.push(' ');
		}
		out.pop();
		out
	}

	/// Every element named `tag`, depth first.
	fn all<'a>(nodes: &'a [Node], tag: &str, found: &mut Vec<&'a Node>) {
		for node in nodes {
			if let Node::Element { tag: name, children, .. } = node {
				if name == tag {
					found.push(node);
				}
				all(children, tag, found);
			}
		}
	}

	fn elements<'a>(nodes: &'a [Node], tag: &str) -> Vec<&'a Node> {
		let mut found = Vec::new();
		all(nodes, tag, &mut found);
		found
	}

	fn text(node: &Node) -> String {
		match node {
			Node::Text(text) => text.clone(),
			Node::Element { children, .. } => children.iter().map(text).collect(),
		}
	}

	fn children(node: &Node) -> &[Node] {
		match node {
			Node::Element { children, .. } => children,
			Node::Text(_) => &[],
		}
	}

	#[test]
	fn implied_end_tags() {
		assert_eq!(show(&parse("<p>a<p>b<div>c</div>")), r#"p("a") p("b") div("c")"#);
		assert_eq!(
			show(&parse("<ul><li>1<li>2<ul><li>x</ul></ul>")),
			r#"ul(li("1") li("2" ul(li("x"))))"#
		);
		assert_eq!(
			show(&parse("<table><thead><tr><th>h<tbody><tr><td>a<td>b<tr><td>c</table>after")),
			r#"table(thead(tr(th("h"))) tbody(tr(td("a") td("b")) tr(td("c")))) "after""#
		);
		assert_eq!(show(&parse("<dl><dt>t<dd>d<dt>u</dl>")), r#"dl(dt("t") dd("d") dt("u"))"#);
		assert_eq!(
			show(&parse("<select><option>a<option>b</select>")),
			r#"select(option("a") option("b"))"#
		);
		// A table inside a cell keeps its cells.
		assert_eq!(
			show(&parse("<table><tr><td><table><tr><td>in</table>out</table>")),
			r#"table(tr(td(table(tr(td("in"))) "out")))"#
		);
	}

	/// The deepest element nesting in `nodes`.
	fn depth(nodes: &[Node]) -> usize {
		nodes
			.iter()
			.map(|node| match node {
				Node::Element { children, .. } => depth(children) + 1,
				Node::Text(_) => 0,
			})
			.max()
			.unwrap_or(0)
	}

	#[test]
	fn nesting_past_the_depth_limit_flattens_in_order() {
		let html = format!(
			"{}a<img src=i.png>b<span>c</span>{}after",
			"<div>".repeat(200),
			"</div>".repeat(200)
		);
		let nodes = parse(&html);
		assert_eq!(depth(&nodes), MAX_DEPTH + 1, "elements past the limit are empty leaves");
		assert!(matches!(&nodes[..], [Node::Element { .. }, Node::Text(t)] if t == "after"));
		assert_eq!(text(&nodes[0]), "abc", "content keeps its order");
		let img = elements(&nodes, "img");
		assert!(
			matches!(img[..], [Node::Element { attrs, .. }] if attrs == &[("src".into(), "i.png".into())])
		);
	}

	#[test]
	fn mis_nested_and_stray_end_tags() {
		assert_eq!(show(&parse("<b><i>x</b>y</i>z")), r#"b(i("x")) "yz""#);
		assert_eq!(show(&parse("<div><span>a</div>b</p>")), r#"div(span("a")) "b""#);
		assert_eq!(show(&parse("a</br>b")), r#""a" br "b""#);
		// An end tag never closes through a cell.
		assert_eq!(
			show(&parse("<div><table><tr><td>a</div>b</td></tr></table></div>")),
			r#"div(table(tr(td("ab"))))"#
		);
	}

	#[test]
	fn attributes() {
		assert_eq!(
			show(&parse("<A HREF=x.html Title='t &amp; u' checked data-x = \"y\" href=dup>l</A>")),
			r#"a[href="x.html" title="t & u" checked="" data-x="y"]("l")"#
		);
		assert_eq!(
			show(&parse("<img src=a.png alt=\"\"/><br/>x")),
			r#"img[src="a.png" alt=""] br "x""#
		);
		assert_eq!(show(&parse("<div class=\"a")), "");
	}

	#[test]
	fn entities() {
		let text = |html: &str| match parse(html).as_slice() {
			[Node::Text(text)] => text.clone(),
			other => panic!("{other:?}"),
		};
		assert_eq!(
			text("&amp;&lt;&gt;&quot;&apos;&nbsp;&hellip;&mdash;&times;&copy;&euro;"),
			"&<>\"'\u{a0}…—×©€"
		);
		assert_eq!(text("&#65;&#x1F600;&#X41;&#128;&#0;&#xD800;&#65"), "A😀A€\u{fffd}\u{fffd}A");
		assert_eq!(
			text("&copy 2024 &notit; &amp &unknown; & a &#; &"),
			"© 2024 ¬it; & &unknown; & a &#; &"
		);
		// In attributes a semicolon-less legacy name before `=` stays literal.
		let link = parse("<a href=\"?x=1&copy=2&amp;y=&lt\">l</a>");
		let Node::Element { attrs, .. } = &link[0] else {
			panic!()
		};
		assert_eq!(attrs[0].1, "?x=1&copy=2&y=<");
	}

	#[test]
	fn comments_doctype_and_raw_text() {
		assert_eq!(show(&parse("<!DOCTYPE html><!-- a <b> --><?xml x?>t<!---->u<!-->v")), r#""tuv""#);
		assert_eq!(
			show(&parse("<script>if (a < b && c) { x = '</div>' }</script ><style>p > a { }</style>")),
			r#"script("if (a < b && c) { x = '</div>' }") style("p > a { }")"#
		);
		assert_eq!(show(&parse("<textarea>&lt;b&gt;</textarea>")), r#"textarea("<b>")"#);
		assert_eq!(
			show(&parse("<html><head><title>T</title></head><body>b</body></html>")),
			r#"title("T") "b""#
		);
		assert_eq!(show(&parse("a < b <3")), r#""a < b <3""#);
		// A declaration with a character across the end of where `<![CDATA[`
		// would be.
		assert_eq!(show(&parse("a<!xxxxxxé>b<!xxxxxx中")), r#""ab""#);
	}

	#[test]
	fn svg_keeps_its_case_and_self_closing_tags() {
		assert_eq!(
			show(&parse(
				"<SVG viewBox=\"0 0 1 1\"><linearGradient id=\"g\"/><rect/><text>t</text></SVG><div/>x"
			)),
			r#"svg[viewBox="0 0 1 1"](linearGradient[id="g"] rect text("t")) div("x")"#
		);
		// An unquoted value runs to the `>`, slash included.
		assert_eq!(show(&parse("<svg><rect id=r/><circle/></svg>")), r#"svg(rect[id="r/"](circle))"#);
		assert_eq!(
			show(&parse("<svg><g viewBox=\"1\"><path d=\"M0\"/></g></svg>")),
			r#"svg(g[viewBox="1"](path[d="M0"]))"#
		);
	}

	#[test]
	fn pandas_to_html() {
		let nodes = parse(include_str!("../tests/fixtures/pandas.html"));
		let tables = elements(&nodes, "table");
		assert_eq!(tables.len(), 1);
		let Node::Element { attrs, .. } = tables[0] else {
			panic!()
		};
		assert_eq!(attrs, &[("border".into(), "1".into()), ("class".into(), "dataframe".into())]);
		let head_rows = elements(children(elements(&nodes, "thead")[0]), "tr");
		assert_eq!(head_rows.len(), 2);
		let rows = elements(children(elements(&nodes, "tbody")[0]), "tr");
		let cells: Vec<Vec<String>> = rows
			.iter()
			.map(|row| children(row).iter().map(text).collect())
			.collect();
		assert_eq!(cells, [
			["a", "alpha", "1.50000", "1"],
			["b", "beta & <gamma>", "-2.25000", "2"],
			["c", "δέλτα", "0.00001", "3"],
		]);
	}

	#[test]
	fn pandas_repr_html() {
		let nodes = parse(include_str!("../tests/fixtures/pandas-repr.html"));
		let div = nodes
			.iter()
			.find(|n| matches!(n, Node::Element { tag, .. } if tag == "div"))
			.unwrap();
		let style = elements(children(div), "style");
		assert!(text(style[0]).contains(".dataframe thead th {"));
		assert_eq!(elements(children(div), "td").len(), 9);
		assert!(!has_script(&nodes));
	}

	#[test]
	fn pandas_styler_html() {
		let nodes = parse(include_str!("../tests/fixtures/styler.html"));
		assert!(text(elements(&nodes, "style")[0]).contains("background-color: #023858;"));
		assert_eq!(text(elements(&nodes, "caption")[0]), "Styled");
		assert_eq!(text(elements(&nodes, "th")[0]), "\u{a0}");
		let rows = elements(children(elements(&nodes, "tbody")[0]), "tr");
		assert_eq!(rows.len(), 3);
		// The Styler leaves `<gamma>` unescaped: it is an element closed with
		// its cell.
		let cell = children(rows[1])[1].clone();
		assert_eq!(
			show(std::slice::from_ref(&cell)).split('(').next(),
			Some(r#"td[id="T_7c83d_row1_col0" class="data row1 col0"]"#)
		);
		assert_eq!(show(children(&cell)), r#""beta & " gamma"#);
		for row in rows {
			assert_eq!(children(row).len(), 4);
		}
	}

	#[test]
	fn script_detection() {
		assert!(has_script(&parse("<b onclick>no value is still a handler</b>")));
		assert!(has_script(&parse("<div><script>x()</script></div>")));
		assert!(has_script(&parse("<svg><ScRiPt/></svg>")));
		assert!(has_script(&parse("<math><IFRAME/></math>")));
		assert!(has_script(&parse("<svg><g><Object/></g></svg>")));
		assert!(has_script(&parse("<math><Embed/></math>")));
		assert!(!has_script(&parse("<svg><linearGradient/></svg>")));
		assert!(has_script(&parse("<img src=x onerror=\"alert(1)\">")));
		assert!(has_script(&parse("<a href=\" Java\tScript:alert(1)\">x</a>")));
		assert!(has_script(&parse("<iframe src=\"https://x\"></iframe>")));
		assert!(!has_script(&parse("<a href=\"https://x/javascript:\" title=\"on\">x</a>")));
		assert!(!has_script(&parse("<p>javascript: is text</p>")));
		// Names whose second byte ends no character.
		assert!(!has_script(&parse("<a 中 é😀>x</a>")));
	}
}
