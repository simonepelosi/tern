//! The TOML reader: one pass over the text building the shared [`Tree`],
//! plus what edits need besides it ([`Doc`]): how each node was defined,
//! every key part that names it and the lines (`Unit`s) that write it.

use std::{mem, ops::Range};

use crate::{
	Comment, Comments, Format, Key, Node, NodeId, SyntaxError, TOO_DEEP, Tree, Value,
	binary::MAX_DEPTH,
};

/// How a node came to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
	/// The document.
	Root,
	/// A table defined by a `[header]`.
	Table,
	/// The list a `[[header]]` names.
	Tables,
	/// One `[[header]]`'s table.
	Item,
	/// A table defined by dotted keys (`a.b = 1` defines `a`).
	Dotted,
	/// A table only sub-table headers name (`[a.b]` without `[a]`).
	Implicit,
	/// A value written after `=` or in an array: a scalar, an inline table
	/// or an array.
	Value,
}

/// What a node's [`Kind`] and source say beyond the tree.
#[derive(Clone, Debug)]
pub(super) struct Info {
	/// How it was defined.
	pub kind:     Kind,
	/// Every key part naming it (headers and dotted keys), in source order.
	pub mentions: Vec<Range<usize>>,
	/// The header (tables, `[[x]]` items) or statement (`key = value` in a
	/// table body) that writes it.
	pub unit:     Option<usize>,
	/// A `key = value` member's whole key, dotted parts included.
	pub key:      Range<usize>,
	/// A `key = value` member's `=`.
	pub eq:       usize,
}

impl Info {
	const fn new(kind: Kind) -> Self {
		Self { kind, mentions: Vec::new(), unit: None, key: 0..0, eq: 0 }
	}
}

/// A header with its body, or a `key = value` statement of a body.
#[derive(Clone, Debug)]
pub(super) struct Unit {
	/// The table a header defines, the value a statement sets.
	pub node:     NodeId,
	/// A header rather than a statement.
	pub header:   bool,
	/// The start of the line of its first leading comment (or of its own).
	pub lead:     usize,
	/// The end of the header's line or the statement (trailing comment
	/// included, line break excluded).
	pub head_end: usize,
	/// The end of its last line (a header: of its body's), line break
	/// excluded.
	pub end:      usize,
	/// A statement's table: the header unit whose body holds it (`None`:
	/// the root's).
	pub body:     Option<usize>,
}

/// A parsed document: the tree and what edits need.
pub(super) struct Doc {
	/// The tree.
	pub tree:  Tree,
	/// Per node, in arena order.
	pub info:  Vec<Info>,
	/// Headers and statements in source order.
	pub units: Vec<Unit>,
}

impl Doc {
	/// Parses `text`.
	pub fn parse(text: &str) -> Self {
		let mut p = Parser {
			s:       text,
			b:       text.as_bytes(),
			i:       if text.starts_with('\u{feff}') { 3 } else { 0 },
			tree:    Tree::new(Format::Toml, Node::new(Value::Map, 0..text.len())),
			info:    vec![Info::new(Kind::Root)],
			units:   Vec::new(),
			errors:  Vec::new(),
			table:   Some(NodeId::ROOT),
			body:    None,
			pending: Vec::new(),
			content: 0,
		};
		p.document();
		p.tree.errors = p.errors;
		Self { tree: p.tree, info: p.info, units: p.units }
	}

	/// Node `id`'s info.
	pub fn info(&self, id: NodeId) -> &Info {
		&self.info[id.index()]
	}

	/// Node `id`'s kind.
	pub fn kind(&self, id: NodeId) -> Kind {
		self.info[id.index()].kind
	}
}

/// A key part: its name and bytes.
type Part = (String, Range<usize>);

/// A value read but not yet placed in the tree (its key may turn out to be
/// a duplicate).
struct Val {
	value:     Value,
	span:      Range<usize>,
	inline:    bool,
	comments:  Comments,
	entry_end: usize,
	items:     Vec<Self>,
	members:   Vec<Member>,
}

impl Val {
	const fn scalar(value: Value, span: Range<usize>) -> Self {
		let entry_end = span.end;
		Self {
			value,
			span,
			inline: false,
			comments: Comments { before: Vec::new(), after: None },
			entry_end,
			items: Vec::new(),
			members: Vec::new(),
		}
	}
}

/// An inline table's `key = value`.
struct Member {
	parts: Vec<Part>,
	eq:    usize,
	val:   Val,
}

fn error(span: Range<usize>, message: impl Into<String>) -> SyntaxError {
	SyntaxError { span, message: message.into() }
}

/// The start of the line holding byte `pos`.
pub(super) fn line_start(s: &str, pos: usize) -> usize {
	s[..pos].rfind('\n').map_or(0, |k| k + 1)
}

pub(super) const fn bare(b: u8) -> bool {
	b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

const fn token(b: u8) -> bool {
	b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.' | b':')
}

pub(super) const fn control(c: char) -> bool {
	(c < ' ' && c != '\t') || c == '\x7f'
}

struct Parser<'a> {
	s:       &'a str,
	b:       &'a [u8],
	i:       usize,
	tree:    Tree,
	info:    Vec<Info>,
	units:   Vec<Unit>,
	errors:  Vec<SyntaxError>,
	/// Where statements go (`None` after a broken header: read, dropped).
	table:   Option<NodeId>,
	/// The open header unit.
	body:    Option<usize>,
	/// Whole-line comments not yet attached.
	pending: Vec<Comment>,
	/// The end of the open body's last line so far.
	content: usize,
}

impl Parser<'_> {
	fn peek(&self) -> Option<u8> {
		self.b.get(self.i).copied()
	}

	fn at(&self, k: usize) -> Option<u8> {
		self.b.get(self.i + k).copied()
	}

	fn ws(&mut self) {
		while matches!(self.peek(), Some(b' ' | b'\t')) {
			self.i += 1;
		}
	}

	/// Consumes a line break; false when none is here.
	fn newline(&mut self) -> bool {
		match self.peek() {
			Some(b'\n') => self.i += 1,
			Some(b'\r') if self.at(1) == Some(b'\n') => self.i += 2,
			_ => return false,
		}
		true
	}

	/// Goes on after an error in the line starting at `start`: at the
	/// current line when the error is at its start (an unclosed array before
	/// the next header), at the next line otherwise.
	fn recover(&mut self, start: usize) {
		let line = line_start(self.s, self.i);
		if self.i <= start || !self.s[line..self.i].trim().is_empty() {
			self.skip_line();
		} else {
			self.i = line;
		}
	}

	fn skip_line(&mut self) {
		self.i = self.s[self.i..]
			.find('\n')
			.map_or(self.s.len(), |k| self.i + k + 1);
	}

	fn add(&mut self, parent: NodeId, node: Node, kind: Kind) -> NodeId {
		let id = self.tree.add(parent, node);
		self.info.push(Info::new(kind));
		id
	}

	fn document(&mut self) {
		loop {
			self.ws();
			match self.peek() {
				None => break,
				Some(b'#') => {
					let c = self.comment();
					self.pending.push(c);
					if !self.newline() && self.peek().is_some() {
						self
							.errors
							.push(error(self.i..self.i + 1, "expected a line break"));
						self.skip_line();
					}
				},
				Some(b'[') => self.header(),
				Some(_) => {
					if self.newline() {
						self.blank();
					} else {
						self.statement();
					}
				},
			}
		}
		self.blank();
		self.close();
	}

	/// A blank line: comments above it belong to the body, not to what
	/// follows.
	fn blank(&mut self) {
		if let Some(c) = self.pending.last() {
			self.content = self.content.max(c.span.end);
		}
		self.pending.clear();
	}

	/// Ends the open header's body at the last line read.
	fn close(&mut self) {
		let Some(u) = self.body else { return };
		let end = self.content.max(self.units[u].head_end);
		self.units[u].end = end;
		let id = self.units[u].node;
		let node = self.tree.node_mut(id);
		node.span.end = end;
		node.entry.end = end;
		if self.info[id.index()].kind == Kind::Item {
			let list = node.parent.unwrap_or(NodeId::ROOT);
			let list = self.tree.node_mut(list);
			list.span.end = end;
			list.entry.end = end;
		}
	}

	/// A comment from `#` to the line's end.
	fn comment(&mut self) -> Comment {
		let start = self.i;
		let mut end = self.s[start..]
			.find('\n')
			.map_or(self.s.len(), |k| start + k);
		if end > start && self.b[end - 1] == b'\r' {
			end -= 1;
		}
		self.i = end;
		let body = &self.s[start + 1..end];
		Comment { text: body.strip_prefix(' ').unwrap_or(body).to_owned(), span: start..end }
	}

	/// Spaces, an optional comment and the line break (or the end).
	fn end_line(&mut self) -> Result<Option<Comment>, SyntaxError> {
		self.ws();
		let c = (self.peek() == Some(b'#')).then(|| self.comment());
		if self.peek().is_none() || self.newline() {
			Ok(c)
		} else {
			Err(error(self.i..self.i + 1, "expected the end of the line"))
		}
	}

	fn statement(&mut self) {
		let line = line_start(self.s, self.i);
		let start = self.i;
		match self.statement_line() {
			Ok((parts, eq, val, after)) => {
				let entry_end = after.as_ref().map_or(val.span.end, |c| c.span.end);
				self.content = entry_end;
				let before = mem::take(&mut self.pending);
				let Some(table) = self.table else { return };
				let lead = before
					.first()
					.map_or(line, |c| line_start(self.s, c.span.start));
				let unit = self.units.len();
				let comments = Comments { before, after };
				match self.member(table, parts, start..entry_end, eq, val, comments, Some(unit)) {
					Ok(leaf) => self.units.push(Unit {
						node: leaf,
						header: false,
						lead,
						head_end: entry_end,
						end: entry_end,
						body: self.body,
					}),
					Err(e) => self.errors.push(e),
				}
			},
			Err(e) => {
				self.errors.push(e);
				self.pending.clear();
				self.recover(start);
			},
		}
	}

	#[allow(clippy::type_complexity, reason = "a private tuple read once")]
	fn statement_line(&mut self) -> Result<(Vec<Part>, usize, Val, Option<Comment>), SyntaxError> {
		let (parts, eq) = self.assign()?;
		let table = self.table.map_or(0, |id| self.tree.depth(id));
		let val = self.value(table + parts.len())?;
		let after = self.end_line()?;
		Ok((parts, eq, val, after))
	}

	/// A key and its `=`, up to the value.
	fn assign(&mut self) -> Result<(Vec<Part>, usize), SyntaxError> {
		let parts = self.key()?;
		self.ws();
		if self.peek() != Some(b'=') {
			return Err(error(self.i..self.i, "expected = after the key"));
		}
		let eq = self.i;
		self.i += 1;
		self.ws();
		Ok((parts, eq))
	}

	/// Places `key = val` in `table`, creating the tables its dotted parts
	/// name.
	fn member(
		&mut self,
		table: NodeId,
		mut parts: Vec<Part>,
		entry: Range<usize>,
		eq: usize,
		val: Val,
		comments: Comments,
		unit: Option<usize>,
	) -> Result<NodeId, SyntaxError> {
		let key = parts[0].1.start..parts[parts.len() - 1].1.end;
		if self.tree.depth(table) + parts.len() > MAX_DEPTH {
			return Err(error(key, TOO_DEEP));
		}
		let (name, span) = parts.pop().unwrap_or_default();
		let mut at = table;
		for (part, part_span) in parts {
			let Some(c) = self.tree.child(at, &part) else {
				let node = Node {
					key: Some(Key { name: part, span: part_span.clone() }),
					..Node::new(Value::Map, entry.clone())
				};
				at = self.add(at, node, Kind::Dotted);
				self.info[at.index()].mentions.push(part_span);
				continue;
			};
			let info = &mut self.info[c.index()];
			match info.kind {
				Kind::Dotted => {},
				Kind::Implicit => {
					info.kind = Kind::Dotted;
					let node = self.tree.node_mut(c);
					node.key = Some(Key { name: part, span: part_span.clone() });
					node.span = entry.clone();
				},
				_ => return Err(error(part_span, format!("`{part}` is already defined"))),
			}
			info.mentions.push(part_span);
			let node = self.tree.node_mut(c);
			node.span.start = node.span.start.min(entry.start);
			node.span.end = node.span.end.max(entry.end);
			node.entry = node.span.clone();
			at = c;
		}
		if self.tree.child(at, &name).is_some() {
			return Err(error(span, format!("duplicate key `{name}`")));
		}
		let leaf = self.place(at, Some(Key { name, span: span.clone() }), val, entry, comments);
		let info = &mut self.info[leaf.index()];
		info.mentions.push(span);
		info.key = key;
		info.eq = eq;
		info.unit = unit;
		Ok(leaf)
	}

	/// Adds `val` (with its items and members) under `parent`.
	fn place(
		&mut self,
		parent: NodeId,
		key: Option<Key>,
		val: Val,
		entry: Range<usize>,
		comments: Comments,
	) -> NodeId {
		let Val { value, span, inline, items, members, .. } = val;
		let node =
			Node { parent: None, children: Vec::new(), key, value, span, entry, comments, inline };
		let id = self.add(parent, node, Kind::Value);
		for mut item in items {
			let entry = item.span.start..item.entry_end;
			let comments = mem::take(&mut item.comments);
			self.place(id, None, item, entry, comments);
		}
		for m in members {
			let entry = m.parts[0].1.start..m.val.span.end;
			if let Err(e) = self.member(id, m.parts, entry, m.eq, m.val, Comments::default(), None) {
				self.errors.push(e);
			}
		}
		id
	}

	fn header(&mut self) {
		let line = line_start(self.s, self.i);
		let start = self.i;
		self.close();
		self.body = None;
		self.table = None;
		let before = mem::take(&mut self.pending);
		let lead = before
			.first()
			.map_or(line, |c| line_start(self.s, c.span.start));
		match self.header_line() {
			Err(e) => {
				self.errors.push(e);
				self.recover(start);
			},
			Ok((array, parts, close, after)) => {
				let head_end = after.as_ref().map_or(close, |c| c.span.end);
				let comments = Comments { before, after };
				match self.define(array, parts, start..head_end, comments) {
					Ok(id) => {
						let unit = self.units.len();
						self.units.push(Unit {
							node: id,
							header: true,
							lead,
							head_end,
							end: head_end,
							body: None,
						});
						self.info[id.index()].unit = Some(unit);
						self.table = Some(id);
						self.body = Some(unit);
						self.content = head_end;
					},
					Err(e) => self.errors.push(e),
				}
			},
		}
	}

	fn header_line(&mut self) -> Result<(bool, Vec<Part>, usize, Option<Comment>), SyntaxError> {
		let array = self.at(1) == Some(b'[');
		self.i += 1 + usize::from(array);
		self.ws();
		let parts = self.key()?;
		self.ws();
		for _ in 0..=usize::from(array) {
			if self.peek() != Some(b']') {
				return Err(error(self.i..self.i, if array { "expected ]]" } else { "expected ]" }));
			}
			self.i += 1;
		}
		let close = self.i;
		let after = self.end_line()?;
		Ok((array, parts, close, after))
	}

	/// Finds or creates the table a header names.
	fn define(
		&mut self,
		array: bool,
		mut parts: Vec<Part>,
		span: Range<usize>,
		comments: Comments,
	) -> Result<NodeId, SyntaxError> {
		// The table's depth, to grow by each list of tables on the way; its
		// members sit one deeper.
		let mut depth = parts.len() + usize::from(array);
		let (name, last) = parts.pop().unwrap_or_default();
		if depth >= MAX_DEPTH {
			return Err(error(last, TOO_DEEP));
		}
		let mut at = NodeId::ROOT;
		for (part, part_span) in parts {
			let Some(c) = self.tree.child(at, &part) else {
				let p = part_span.start;
				let node =
					Node { key: Some(Key { name: part, span: p..p }), ..Node::new(Value::Map, p..p) };
				at = self.add(at, node, Kind::Implicit);
				self.info[at.index()].mentions.push(part_span);
				continue;
			};
			let info = &mut self.info[c.index()];
			at = match info.kind {
				Kind::Tables => {
					depth += 1;
					if depth >= MAX_DEPTH {
						return Err(error(last, TOO_DEEP));
					}
					self.tree.node(c).children.last().copied().unwrap_or(c)
				},
				Kind::Table | Kind::Dotted | Kind::Implicit => c,
				_ => return Err(error(part_span, format!("`{part}` is not a table"))),
			};
			info.mentions.push(part_span);
		}
		let key = Key { name, span: last.clone() };
		match self.tree.child(at, &key.name) {
			None if array => {
				let list = Node { key: Some(key), ..Node::new(Value::List, span.clone()) };
				let list = self.add(at, list, Kind::Tables);
				self.info[list.index()].mentions.push(last);
				Ok(self.add(list, Node { comments, ..Node::new(Value::Map, span) }, Kind::Item))
			},
			None => {
				let node = Node { key: Some(key), comments, ..Node::new(Value::Map, span) };
				let id = self.add(at, node, Kind::Table);
				self.info[id.index()].mentions.push(last);
				Ok(id)
			},
			Some(c) if array && self.info[c.index()].kind == Kind::Tables => {
				self.info[c.index()].mentions.push(last);
				Ok(self.add(c, Node { comments, ..Node::new(Value::Map, span) }, Kind::Item))
			},
			Some(c) if !array && self.info[c.index()].kind == Kind::Implicit => {
				self.info[c.index()].kind = Kind::Table;
				self.info[c.index()].mentions.push(last);
				let node = self.tree.node_mut(c);
				node.key = Some(key);
				node.entry = span.clone();
				node.span = span;
				node.comments = comments;
				Ok(c)
			},
			Some(_) => Err(error(last, format!("`{}` is already defined", key.name))),
		}
	}

	fn key(&mut self) -> Result<Vec<Part>, SyntaxError> {
		let mut parts = Vec::new();
		loop {
			self.ws();
			let start = self.i;
			let name = match self.peek() {
				Some(b'"') if self.s[self.i..].starts_with("\"\"\"") => {
					return Err(error(start..start + 3, "a key cannot be a multi-line string"));
				},
				Some(b'\'') if self.s[self.i..].starts_with("'''") => {
					return Err(error(start..start + 3, "a key cannot be a multi-line string"));
				},
				Some(b'"') => self.basic()?,
				Some(b'\'') => self.literal()?,
				Some(b) if bare(b) => {
					while self.peek().is_some_and(bare) {
						self.i += 1;
					}
					self.s[start..self.i].to_owned()
				},
				_ => return Err(error(start..start, "expected a key")),
			};
			parts.push((name, start..self.i));
			self.ws();
			if self.peek() == Some(b'.') {
				self.i += 1;
			} else {
				return Ok(parts);
			}
		}
	}

	/// A value whose node will sit `depth` deep.
	fn value(&mut self, depth: usize) -> Result<Val, SyntaxError> {
		let start = self.i;
		let value = match self.peek() {
			Some(b'"') if self.s[self.i..].starts_with("\"\"\"") => Value::Str(self.ml_basic()?),
			Some(b'"') => Value::Str(self.basic()?),
			Some(b'\'') if self.s[self.i..].starts_with("'''") => Value::Str(self.ml_literal()?),
			Some(b'\'') => Value::Str(self.literal()?),
			Some(b'[' | b'{') if depth >= MAX_DEPTH => return self.too_deep(depth),
			Some(b'[') => return self.array(depth),
			Some(b'{') => return self.inline_table(depth),
			_ => {
				let mut end = start;
				while self.b.get(end).copied().is_some_and(token) {
					end += 1;
				}
				if end - start == 10
					&& is_date(&self.s[start..end])
					&& self.b.get(end) == Some(&b' ')
					&& self.b.get(end + 1).is_some_and(u8::is_ascii_digit)
					&& self.b.get(end + 2).is_some_and(u8::is_ascii_digit)
					&& self.b.get(end + 3) == Some(&b':')
				{
					end += 1;
					while self.b.get(end).copied().is_some_and(token) {
						end += 1;
					}
				}
				let tok = &self.s[start..end];
				if tok.is_empty() {
					return Err(error(start..start, "expected a value"));
				}
				let value =
					scalar(tok).ok_or_else(|| error(start..end, format!("`{tok}` is not a value")))?;
				self.i = end;
				value
			},
		};
		Ok(Val::scalar(value, start..self.i))
	}

	/// Skips the array or inline table at the cursor, which nests too deep to
	/// keep: a null stands for it. What it holds is read with the open
	/// collections in a list instead of on the stack, so an unclosed one ends
	/// where [`Self::array`] or [`Self::inline_table`] would have stopped.
	/// Past `depth` [`MAX_DEPTH`] its key alone is too deep, which
	/// [`Self::member`] reports.
	fn too_deep(&mut self, depth: usize) -> Result<Val, SyntaxError> {
		let start = self.i;
		if depth == MAX_DEPTH {
			self.errors.push(error(start..start + 1, TOO_DEEP));
		}
		// Where each open collection starts.
		let mut open = Vec::new();
		loop {
			let mut need_comma = if matches!(self.peek(), Some(b'[' | b'{')) {
				open.push(self.i);
				self.i += 1;
				false
			} else {
				self.value(MAX_DEPTH)?;
				true
			};
			// On to the next value, closing what ends before it.
			loop {
				let Some(&at) = open.last() else {
					return Ok(Val::scalar(Value::Null, start..self.i));
				};
				let array = self.b[at] == b'[';
				self.ws();
				while array && (self.peek() == Some(b'#') || self.newline()) {
					if self.peek() == Some(b'#') {
						self.comment();
					}
					self.ws();
				}
				match self.peek() {
					Some(b) if b == if array { b']' } else { b'}' } => {
						self.i += 1;
						open.pop();
						need_comma = true;
					},
					Some(b',') if need_comma => {
						if array {
							self.i += 1;
						} else {
							self.member_comma()?;
						}
						need_comma = false;
					},
					None if array => return Err(error(at..at + 1, "unclosed array")),
					_ if need_comma => {
						let message = if array {
							"expected , or ]"
						} else {
							"expected , or }"
						};
						return Err(error(self.i..self.i, message));
					},
					_ => {
						if !array {
							self.assign()?;
						}
						break;
					},
				}
			}
		}
	}

	fn array(&mut self, depth: usize) -> Result<Val, SyntaxError> {
		let start = self.i;
		self.i += 1;
		let mut items: Vec<Val> = Vec::new();
		let mut pending = Vec::new();
		let mut same_line: Option<usize> = None;
		let mut empty_line = false;
		let mut need_comma = false;
		loop {
			loop {
				self.ws();
				match self.peek() {
					Some(b'#') => {
						let c = self.comment();
						empty_line = false;
						if let Some(k) = same_line {
							items[k].entry_end = c.span.end;
							items[k].comments.after = Some(c);
						} else {
							pending.push(c);
						}
					},
					_ if self.newline() => {
						if empty_line {
							pending.clear();
						}
						empty_line = true;
						same_line = None;
					},
					_ => break,
				}
			}
			match self.peek() {
				Some(b']') => {
					self.i += 1;
					break;
				},
				None => return Err(error(start..start + 1, "unclosed array")),
				Some(b',') if need_comma => {
					self.i += 1;
					need_comma = false;
					empty_line = false;
				},
				_ if need_comma => return Err(error(self.i..self.i, "expected , or ]")),
				_ => {
					let mut v = self.value(depth + 1)?;
					v.comments.before = mem::take(&mut pending);
					items.push(v);
					same_line = Some(items.len() - 1);
					need_comma = true;
					empty_line = false;
				},
			}
		}
		let span = start..self.i;
		Ok(Val {
			inline: !self.s[span.clone()].contains('\n'),
			items,
			..Val::scalar(Value::List, span)
		})
	}

	fn inline_table(&mut self, depth: usize) -> Result<Val, SyntaxError> {
		let start = self.i;
		self.i += 1;
		self.ws();
		let mut members = Vec::new();
		if self.peek() == Some(b'}') {
			self.i += 1;
		} else {
			loop {
				let (parts, eq) = self.assign()?;
				let val = self.value(depth + parts.len())?;
				members.push(Member { parts, eq, val });
				self.ws();
				match self.peek() {
					Some(b',') => self.member_comma()?,
					Some(b'}') => {
						self.i += 1;
						break;
					},
					_ => return Err(error(self.i..self.i, "expected , or }")),
				}
			}
		}
		Ok(Val { inline: true, members, ..Val::scalar(Value::Map, start..self.i) })
	}

	/// The comma after an inline table's member: another member follows it.
	fn member_comma(&mut self) -> Result<(), SyntaxError> {
		self.i += 1;
		self.ws();
		if self.peek() == Some(b'}') {
			return Err(error(self.i - 1..self.i, "an inline table ends without a comma"));
		}
		Ok(())
	}

	fn next_char(&self, start: usize) -> Result<char, SyntaxError> {
		self.s[self.i..]
			.chars()
			.next()
			.ok_or_else(|| error(start..self.i, "unclosed string"))
	}

	fn basic(&mut self) -> Result<String, SyntaxError> {
		let start = self.i;
		self.i += 1;
		let mut out = String::new();
		loop {
			match self.next_char(start)? {
				'"' => {
					self.i += 1;
					return Ok(out);
				},
				'\\' => {
					self.i += 1;
					self.escape(&mut out)?;
				},
				'\n' | '\r' => return Err(error(start..self.i, "unclosed string")),
				c if control(c) => {
					return Err(error(self.i..self.i + 1, "control character in a string"));
				},
				c => {
					out.push(c);
					self.i += c.len_utf8();
				},
			}
		}
	}

	fn escape(&mut self, out: &mut String) -> Result<(), SyntaxError> {
		let at = self.i - 1;
		let c = match self.peek() {
			Some(b'b') => '\u{8}',
			Some(b't') => '\t',
			Some(b'n') => '\n',
			Some(b'f') => '\u{c}',
			Some(b'r') => '\r',
			Some(b'"') => '"',
			Some(b'\\') => '\\',
			Some(b @ (b'u' | b'U')) => {
				let n = if b == b'u' { 4 } else { 8 };
				let hex = self
					.s
					.get(self.i + 1..self.i + 1 + n)
					.filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
				let c = hex
					.and_then(|h| u32::from_str_radix(h, 16).ok())
					.and_then(char::from_u32);
				let Some(c) = c else {
					return Err(error(at..self.i + 1, "invalid unicode escape"));
				};
				self.i += n;
				c
			},
			_ => return Err(error(at..self.i + 1, "invalid escape")),
		};
		self.i += 1;
		out.push(c);
		Ok(())
	}

	fn ml_basic(&mut self) -> Result<String, SyntaxError> {
		let start = self.i;
		self.i += 3;
		self.newline();
		let mut out = String::new();
		loop {
			if self.s[self.i..].starts_with("\"\"\"") {
				let mut q = 3;
				while q < 5 && self.at(q) == Some(b'"') {
					q += 1;
				}
				out.push_str(&"\"\""[..q - 3]);
				self.i += q;
				return Ok(out);
			}
			match self.next_char(start)? {
				'\\' => {
					let rest = self.s[self.i + 1..].trim_start_matches([' ', '\t']);
					if rest.starts_with('\n') || rest.starts_with("\r\n") {
						let trimmed = self.s[self.i + 1..].trim_start_matches([' ', '\t', '\r', '\n']);
						self.i = self.s.len() - trimmed.len();
					} else {
						self.i += 1;
						self.escape(&mut out)?;
					}
				},
				'\n' => {
					out.push('\n');
					self.i += 1;
				},
				'\r' if self.at(1) == Some(b'\n') => {
					out.push('\n');
					self.i += 2;
				},
				c if control(c) => {
					return Err(error(self.i..self.i + 1, "control character in a string"));
				},
				c => {
					out.push(c);
					self.i += c.len_utf8();
				},
			}
		}
	}

	fn literal(&mut self) -> Result<String, SyntaxError> {
		let start = self.i;
		self.i += 1;
		loop {
			match self.next_char(start)? {
				'\'' => {
					self.i += 1;
					return Ok(self.s[start + 1..self.i - 1].to_owned());
				},
				'\n' | '\r' => return Err(error(start..self.i, "unclosed string")),
				c if control(c) => {
					return Err(error(self.i..self.i + 1, "control character in a string"));
				},
				c => self.i += c.len_utf8(),
			}
		}
	}

	fn ml_literal(&mut self) -> Result<String, SyntaxError> {
		let start = self.i;
		self.i += 3;
		self.newline();
		let mut out = String::new();
		loop {
			if self.s[self.i..].starts_with("'''") {
				let mut q = 3;
				while q < 5 && self.at(q) == Some(b'\'') {
					q += 1;
				}
				out.push_str(&"''"[..q - 3]);
				self.i += q;
				return Ok(out);
			}
			match self.next_char(start)? {
				'\r' if self.at(1) == Some(b'\n') => {
					out.push('\n');
					self.i += 2;
				},
				c if c != '\n' && control(c) => {
					return Err(error(self.i..self.i + 1, "control character in a string"));
				},
				c => {
					out.push(c);
					self.i += c.len_utf8();
				},
			}
		}
	}
}

/// `s` is `_`-grouped digits of `radix`.
fn digits(s: &str, radix: u32) -> bool {
	let ok = |c: char| c.is_digit(radix);
	s.chars().next().is_some_and(ok)
		&& s.chars().last().is_some_and(ok)
		&& !s.contains("__")
		&& s.chars().all(|c| c == '_' || ok(c))
}

fn two(s: &[u8]) -> bool {
	s.len() == 2 && s.iter().all(u8::is_ascii_digit)
}

/// `YYYY-MM-DD`.
pub(super) fn is_date(s: &str) -> bool {
	let b = s.as_bytes();
	b.len() == 10
		&& b[..4].iter().all(u8::is_ascii_digit)
		&& b[4] == b'-'
		&& two(&b[5..7])
		&& b[7] == b'-'
		&& two(&b[8..])
}

/// `HH:MM:SS` with optional fraction.
fn is_time(s: &str) -> bool {
	let b = s.as_bytes();
	b.len() >= 8
		&& two(&b[..2])
		&& b[2] == b':'
		&& two(&b[3..5])
		&& b[5] == b':'
		&& two(&b[6..8])
		&& (b.len() == 8 || (b[8] == b'.' && b.len() > 9 && b[9..].iter().all(u8::is_ascii_digit)))
}

/// A date, time or date-time as TOML writes them.
pub(super) fn is_datetime(s: &str) -> bool {
	if is_date(s) || is_time(s) {
		return true;
	}
	if !s.is_ascii()
		|| s.len() <= 11
		|| !is_date(&s[..10])
		|| !matches!(s.as_bytes()[10], b'T' | b't' | b' ')
	{
		return false;
	}
	let rest = &s[11..];
	let n = rest.len();
	let time = if rest.ends_with(['Z', 'z']) {
		&rest[..n - 1]
	} else if n > 6
		&& matches!(rest.as_bytes()[n - 6], b'+' | b'-')
		&& two(&rest.as_bytes()[n - 5..n - 3])
		&& rest.as_bytes()[n - 3] == b':'
		&& two(&rest.as_bytes()[n - 2..])
	{
		&rest[..n - 6]
	} else {
		rest
	};
	is_time(time)
}

/// The value a bare token (number, boolean, date) stands for.
fn scalar(tok: &str) -> Option<Value> {
	match tok {
		"true" => return Some(Value::Bool(true)),
		"false" => return Some(Value::Bool(false)),
		"inf" | "+inf" => return Some(Value::Float(f64::INFINITY)),
		"-inf" => return Some(Value::Float(f64::NEG_INFINITY)),
		"nan" | "+nan" => return Some(Value::Float(f64::NAN)),
		"-nan" => return Some(Value::Float(-f64::NAN)),
		_ => {},
	}
	if is_datetime(tok) {
		return Some(Value::Date(tok.to_owned()));
	}
	for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
		if let Some(rest) = tok.strip_prefix(prefix) {
			if !digits(rest, radix) {
				return None;
			}
			let clean = rest.replace('_', "");
			return Some(
				i64::from_str_radix(&clean, radix)
					.map_or_else(|_| Value::Number(tok.to_owned()), Value::Int),
			);
		}
	}
	let (sign, body) = match tok.as_bytes().first() {
		Some(b'+' | b'-') => tok.split_at(1),
		_ => ("", tok),
	};
	let int_ok = |s: &str| digits(s, 10) && !(s.len() > 1 && s.starts_with('0'));
	if int_ok(body) {
		let clean = format!("{sign}{}", body.replace('_', ""));
		return Some(
			clean
				.parse()
				.map_or_else(|_| Value::Number(tok.to_owned()), Value::Int),
		);
	}
	let (mantissa, exp) = match body.find(['e', 'E']) {
		Some(k) => (&body[..k], Some(&body[k + 1..])),
		None => (body, None),
	};
	let (int, frac) = match mantissa.split_once('.') {
		Some((i, f)) => (i, Some(f)),
		None => (mantissa, None),
	};
	let exp_ok = exp.is_none_or(|e| digits(e.strip_prefix(['+', '-']).unwrap_or(e), 10));
	if int_ok(int)
		&& frac.is_none_or(|f| digits(f, 10))
		&& exp_ok
		&& (frac.is_some() || exp.is_some())
	{
		return format!("{sign}{}", body.replace('_', ""))
			.parse()
			.ok()
			.map(Value::Float);
	}
	None
}
