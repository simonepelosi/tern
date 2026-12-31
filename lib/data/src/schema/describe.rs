//! What a schema says about the value at a path: the subschemas that apply
//! there, merged into an [`Info`].

use std::collections::HashSet;

use serde_json::Value as Json;

use super::{
	Info, Property, Type,
	compile::{Id, Store, ty},
	validate::json_eq,
};
use crate::Seg;

const MAX_DEPTH: usize = 64;

impl Store {
	/// What the subschemas from `root` say about `path` of `instance`.
	pub fn describe(&self, root: Id, instance: &Json, path: &[Seg]) -> Info {
		let mut set = Vec::new();
		self.expand(root, Some(instance), &mut set, 0);
		let mut at = Some(instance);
		for seg in path {
			let child = at.and_then(|v| match (seg, v) {
				(Seg::Key(k), Json::Object(map)) => map.get(k),
				(Seg::Index(i), Json::Array(items)) => items.get(*i),
				_ => None,
			});
			let mut roots = Vec::new();
			for &id in &set {
				self.children(id, seg, &mut roots);
			}
			set.clear();
			for id in roots {
				self.expand(id, child, &mut set, 0);
			}
			at = child;
		}
		self.info(&set)
	}

	/// The subschemas of `id` that the member or item `seg` meets.
	fn children(&self, id: Id, seg: &Seg, out: &mut Vec<Id>) {
		let node = &self.nodes[id as usize];
		match seg {
			Seg::Key(key) => {
				let named = node.property(key);
				out.extend(named);
				let mut matched = named.is_some();
				for (re, prop) in &node.pattern_properties {
					if re.is_match(key) {
						out.push(*prop);
						matched = true;
					}
				}
				if !matched {
					out.extend(
						node
							.additional
							.into_iter()
							.chain(node.unevaluated_properties),
					);
				}
			},
			Seg::Index(i) => match node.prefix.get(*i) {
				Some(&item) => out.push(item),
				None => out.extend(node.rest.or(node.unevaluated_items)),
			},
		}
	}

	/// Pushes `id` and the subschemas that apply in place to `value` (all of
	/// them when it does not exist).
	fn expand(&self, id: Id, value: Option<&Json>, set: &mut Vec<Id>, depth: usize) {
		if depth > MAX_DEPTH || set.contains(&id) {
			return;
		}
		set.push(id);
		let node = &self.nodes[id as usize];
		if let Some(target) = node.reference.and_then(|s| self.refs[s as usize].target) {
			self.expand(target, value, set, depth + 1);
		}
		if let Some(target) = node
			.dynamic
			.as_ref()
			.and_then(|d| self.refs[d.slot as usize].target)
		{
			self.expand(target, value, set, depth + 1);
		}
		for &sub in &node.all_of {
			self.expand(sub, value, set, depth + 1);
		}
		if let (Some(when), Some(value)) = (node.when, value) {
			let next = if self.is_valid(when, value) {
				node.then
			} else {
				node.otherwise
			};
			if let Some(next) = next {
				self.expand(next, Some(value), set, depth + 1);
			}
		}
		for branches in [&node.any_of, &node.one_of] {
			for sub in self.chosen(branches, value) {
				self.expand(sub, value, set, depth + 1);
			}
		}
		if let Some(Json::Object(map)) = value {
			for (name, sub) in &node.dependent_schemas {
				if map.contains_key(name) {
					self.expand(*sub, value, set, depth + 1);
				}
			}
		}
	}

	/// The branches `value` takes: those it passes, else those it fails
	/// least; all of them when it does not exist.
	fn chosen(&self, branches: &[Id], value: Option<&Json>) -> Vec<Id> {
		let Some(value) = value else {
			return branches.to_vec();
		};
		let passed: Vec<Id> = branches
			.iter()
			.copied()
			.filter(|&b| self.is_valid(b, value))
			.collect();
		if !passed.is_empty() {
			return passed;
		}
		let scores: Vec<_> = branches
			.iter()
			.map(|&b| self.score(&self.issues(b, value), 0))
			.collect();
		let Some(best) = scores.iter().min() else {
			return Vec::new();
		};
		branches
			.iter()
			.zip(&scores)
			.filter(|(_, s)| *s == best)
			.map(|(&b, _)| b)
			.collect()
	}

	/// The values `id` allows when it lists them, through references and
	/// branches. Those in `visited` already gave theirs: branches may share
	/// references, and following each path would take exponential time.
	fn collect_choices(&self, id: Id, out: &mut Vec<Json>, visited: &mut HashSet<Id>, depth: usize) {
		if depth > MAX_DEPTH || !visited.insert(id) {
			return;
		}
		let node = &self.nodes[id as usize];
		let values = node.enumeration.iter().flatten().chain(&node.constant);
		for v in values {
			if !out.iter().any(|c| json_eq(c, v)) {
				out.push(v.clone());
			}
		}
		if let Some(target) = node.reference.and_then(|s| self.refs[s as usize].target) {
			self.collect_choices(target, out, visited, depth + 1);
		}
		for &sub in node.any_of.iter().chain(&node.one_of) {
			self.collect_choices(sub, out, visited, depth + 1);
		}
	}

	fn info(&self, set: &[Id]) -> Info {
		let mut info = Info { open: true, ..Info::default() };
		let mut types = 0u8;
		let mut properties: Vec<Property> = Vec::new();
		let mut visited = HashSet::new();
		for &id in set {
			let node = &self.nodes[id as usize];
			if node.always == Some(false) {
				info.open = false;
			}
			if info.title.is_none() {
				info.title.clone_from(&node.title);
			}
			if info.description.is_none() {
				let (text, link) = text_of(node.description.as_deref(), node.markdown.as_deref());
				info.description = text;
				if info.link.is_none() {
					info.link = link;
				}
			}
			types |= node.types;
			self.collect_choices(id, &mut info.choices, &mut visited, 0);
			if info.default.is_none() {
				info.default.clone_from(&node.default);
			}
			for example in &node.examples {
				if !info.examples.iter().any(|e| json_eq(e, example)) {
					info.examples.push(example.clone());
				}
			}
			info.deprecated |= node.deprecated;
			if info.format.is_none() {
				info.format.clone_from(&node.format);
			}
			if node
				.additional
				.is_some_and(|a| self.nodes[a as usize].is_false())
				|| node
					.unevaluated_properties
					.is_some_and(|a| self.nodes[a as usize].is_false())
			{
				info.open = false;
			}
			for (name, prop) in &node.properties {
				if properties.iter().any(|p| &p.name == name) {
					continue;
				}
				properties.push(self.property(name, *prop));
			}
		}
		for property in &mut properties {
			property.required = set
				.iter()
				.any(|&id| self.nodes[id as usize].required.contains(&property.name));
		}
		info.properties = properties;
		info.types = types_of(types);
		info
	}

	/// What property `name` with subschema `id` is.
	fn property(&self, name: &str, id: Id) -> Property {
		let mut set = Vec::new();
		self.expand(id, None, &mut set, 0);
		let mut property = Property {
			name:        name.to_owned(),
			description: None,
			required:    false,
			deprecated:  false,
			types:       Vec::new(),
		};
		let mut types = 0;
		for &sub in &set {
			let node = &self.nodes[sub as usize];
			if property.description.is_none() {
				property.description = text_of(node.description.as_deref(), node.markdown.as_deref()).0;
			}
			property.deprecated |= node.deprecated;
			types |= node.types;
		}
		property.types = types_of(types);
		property
	}
}

/// [`Type`]s of [`ty`] bits.
fn types_of(bits: u8) -> Vec<Type> {
	[
		(ty::STRING, Type::String),
		(ty::NUMBER, Type::Number),
		(ty::INTEGER, Type::Integer),
		(ty::BOOLEAN, Type::Boolean),
		(ty::OBJECT, Type::Object),
		(ty::ARRAY, Type::Array),
		(ty::NULL, Type::Null),
	]
	.into_iter()
	.filter(|(bit, _)| bits & bit != 0)
	.map(|(_, t)| t)
	.collect()
}

/// The text to show for `description` (else `markdownDescription` as plain
/// text), without a trailing `See more: URL`, and the first link either
/// gives.
pub(super) fn text_of(
	description: Option<&str>,
	markdown: Option<&str>,
) -> (Option<String>, Option<String>) {
	let link = markdown
		.and_then(markdown_link)
		.or_else(|| description.and_then(bare_link));
	let link = link.or_else(|| markdown.and_then(bare_link));
	let text = match (description, markdown) {
		(Some(d), _) => Some(strip_tail(d)),
		(None, Some(m)) => Some(plain(&strip_tail(m))),
		(None, None) => None,
	};
	(text.filter(|t| !t.is_empty()), link)
}

/// The URL of the first `[text](url)` link.
fn markdown_link(text: &str) -> Option<String> {
	let start = text.find("](")? + 2;
	let end = text[start..].find(')')? + start;
	let url = text[start..end].trim();
	url.starts_with("http").then(|| url.to_owned())
}

/// The first `http(s)://` URL.
fn bare_link(text: &str) -> Option<String> {
	let start = text.find("https://").or_else(|| text.find("http://"))?;
	let url = text[start..]
		.split(|c: char| c.is_whitespace() || c == ')' || c == '>')
		.next()?;
	let url = url.trim_end_matches(['.', ',', ';', ':', '"', '\'']);
	Some(url.to_owned())
}

/// `text` without a link that ends it (a bare URL or a Markdown link) and
/// the label before it (`See more:`).
fn strip_tail(text: &str) -> String {
	let trimmed = text.trim_end();
	let markdown = trimmed
		.strip_suffix(')')
		.and_then(|t| t.rfind("](").and_then(|mid| t[..mid].rfind('[')));
	let bare = trimmed.rsplit(char::is_whitespace).next().and_then(|last| {
		let url = last.trim_start_matches(['(', '<']);
		url.starts_with("http").then(|| trimmed.len() - last.len())
	});
	let Some(cut) = markdown.or(bare) else {
		return trimmed.to_owned();
	};
	let mut rest = trimmed[..cut].trim_end();
	let lower = rest.to_ascii_lowercase();
	for label in
		["see more:", "see:", "more info:", "learn more:", "docs:", "reference:", "see more", "see"]
	{
		if lower.ends_with(label) {
			rest = rest[..rest.len() - label.len()].trim_end();
			break;
		}
	}
	rest.to_owned()
}

/// Markdown as plain text: links keep their text, emphasis and code marks go.
fn plain(markdown: &str) -> String {
	let mut out = String::with_capacity(markdown.len());
	let mut rest = markdown;
	while let Some(open) = rest.find('[') {
		let Some(close) = rest[open..].find("](").map(|c| c + open) else {
			break;
		};
		let Some(end) = rest[close..].find(')').map(|e| e + close) else {
			break;
		};
		out.push_str(&rest[..open]);
		out.push_str(&rest[open + 1..close]);
		rest = &rest[end + 1..];
	}
	out.push_str(rest);
	out.replace("**", "").replace("__", "").replace('`', "")
}
