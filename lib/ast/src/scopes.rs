//! Enclosing scope stack for Sticky Scroll and Symbol Breadcrumbs.
//!
//! Given a 0-based `line`, [`enclosing_scopes`] walks down the syntax tree to
//! find every multi-line structural scope (module, class, struct, enum, trait,
//! impl, function, method, control-flow block or data section) containing that
//! line, outermost first.

use std::ops::Range;

use crate::SymbolKind;
#[cfg(native)]
use crate::text::SourceText;

/// One enclosing scope header line (used by Sticky Scroll & Symbol
/// Breadcrumbs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeHeader {
	/// 0-based line where the scope header starts.
	pub line:       usize,
	/// 0-based last line of the scope (inclusive).
	pub end_line:   usize,
	/// Semantic kind of the scope.
	pub kind:       SymbolKind,
	/// Short symbol name (e.g. `Foo`, `parse`, `Display for Foo`).
	pub name:       String,
	/// Full display label for breadcrumbs (e.g. `impl Foo`, `fn parse`).
	pub display:    String,
	/// Byte range of the scope node in the document.
	pub byte_range: Range<usize>,
}

/// Returns the enclosing scopes containing 0-based `line`, outermost first.
///
/// For Sticky Scroll, a scope is included only when `scope.line < line` (or
/// `scope.line <= line` for breadcrumbs — callers filter by `scope.line <
/// top_line` for sticky scroll so a line does not duplicate itself).
#[cfg(native)]
pub fn enclosing_scopes(
	tree: &tree_sitter::Tree,
	text: &impl SourceText,
	line: usize,
) -> Vec<ScopeHeader> {
	let mut scopes = Vec::new();
	covering(tree, line, |node, start_row, end_row| {
		scopes.extend(node_to_scope(node, text, start_row, end_row));
	});
	// Deduplicate scopes that share the exact same header line (e.g., an export
	// wrapper around a class or a decorated function).
	scopes.dedup_by(|later, kept| later.line == kept.line);
	scopes
}

/// Invokes `visit(start_line, end_line)` for each enclosing multi-line scope
/// covering 0-based `line`, outermost first, without allocating on the heap.
///
/// Used by Sticky Scroll on the hot scroll path.
#[cfg(native)]
pub fn enclosing_scope_lines(
	tree: &tree_sitter::Tree,
	line: usize,
	mut visit: impl FnMut(usize, usize),
) {
	let mut last_line: Option<usize> = None;
	covering(tree, line, |node, start_row, end_row| {
		if scope_kind(node.kind()).is_some() && last_line != Some(start_row) {
			last_line = Some(start_row);
			visit(start_row, end_row);
		}
	});
}

/// Hands each multi-line node covering 0-based `line` to `visit` with its
/// first and last line, outermost first.
#[cfg(native)]
fn covering<'t>(
	tree: &'t tree_sitter::Tree,
	line: usize,
	mut visit: impl FnMut(tree_sitter::Node<'t>, usize, usize),
) {
	let mut cursor = tree.walk();
	loop {
		let node = cursor.node();
		let (start_row, end_row) = rows(node);
		if line < start_row || line > end_row {
			return;
		}
		if end_row > start_row {
			visit(node, start_row, end_row);
		}
		// Descend into the single named child covering `line`.
		if !cursor.goto_first_child() {
			return;
		}
		loop {
			let child = cursor.node();
			let (start_row, end_row) = rows(child);
			if child.is_named() && line >= start_row && line <= end_row {
				break;
			}
			if !cursor.goto_next_sibling() {
				return;
			}
		}
	}
}

/// The first and last line `node` has text on: one ending at a line's start
/// ends on the line before.
#[cfg(native)]
fn rows(node: tree_sitter::Node<'_>) -> (usize, usize) {
	let start = node.start_position().row;
	let end = node.end_position();
	if end.column == 0 && end.row > start {
		(start, end.row - 1)
	} else {
		(start, end.row)
	}
}

#[cfg(native)]
fn scope_kind(kind: &str) -> Option<SymbolKind> {
	Some(match kind {
		"mod_item" | "module_definition" => SymbolKind::Module,
		k if k.contains("namespace") || k == "internal_module" => SymbolKind::Namespace,
		"trait_item" => SymbolKind::Trait,
		"impl_item" => SymbolKind::Impl,
		k if k.contains("interface") || k.contains("protocol") => SymbolKind::Interface,
		k if k.contains("enum") && !k.contains("variant") && !k.contains("member") => {
			SymbolKind::Enum
		},
		k if (k.contains("struct") && k != "struct_expression")
			|| k == "union_item"
			|| k == "union_specifier" =>
		{
			SymbolKind::Struct
		},
		k if k.contains("class") && !k.ends_with("body") => SymbolKind::Class,
		"macro_definition" => SymbolKind::Macro,
		"function_item"
		| "function_declaration"
		| "function_definition"
		| "generator_function_declaration" => SymbolKind::Function,
		"method_definition" | "method_declaration" => SymbolKind::Method,
		"constructor_declaration" => SymbolKind::Constructor,
		"pair" | "block_mapping_pair" | "table" | "table_array_element" => SymbolKind::Property,
		"section" => SymbolKind::Heading,
		_ => return None,
	})
}

#[cfg(native)]
fn node_to_scope(
	node: tree_sitter::Node<'_>,
	text: &impl SourceText,
	start_row: usize,
	end_row: usize,
) -> Option<ScopeHeader> {
	let sym_kind = scope_kind(node.kind())?;

	let name = extract_scope_name(node, text, sym_kind)?;
	let display = match sym_kind {
		SymbolKind::Impl => format!("impl {name}"),
		SymbolKind::Function | SymbolKind::Method => format!("fn {name}"),
		SymbolKind::Struct => format!("struct {name}"),
		SymbolKind::Enum => format!("enum {name}"),
		SymbolKind::Trait => format!("trait {name}"),
		SymbolKind::Interface => format!("interface {name}"),
		SymbolKind::Class => format!("class {name}"),
		SymbolKind::Module => format!("mod {name}"),
		SymbolKind::Namespace => format!("namespace {name}"),
		SymbolKind::Macro => format!("macro {name}"),
		SymbolKind::Constructor | SymbolKind::Property | SymbolKind::Heading => name.clone(),
		_ => name.clone(),
	};

	Some(ScopeHeader {
		line: start_row,
		end_line: end_row,
		kind: sym_kind,
		name,
		display,
		byte_range: node.start_byte()..node.end_byte(),
	})
}

#[cfg(native)]
fn extract_scope_name(
	node: tree_sitter::Node<'_>,
	text: &impl SourceText,
	sym_kind: SymbolKind,
) -> Option<String> {
	if sym_kind == SymbolKind::Impl {
		let tr = node.child_by_field_name("trait");
		let ty = node.child_by_field_name("type");
		return match (tr, ty) {
			(Some(tr), Some(ty)) => Some(format!(
				"{} for {}",
				text.slice(tr.start_byte()..tr.end_byte()).trim(),
				text.slice(ty.start_byte()..ty.end_byte()).trim()
			)),
			(None, Some(ty)) => Some(text.slice(ty.start_byte()..ty.end_byte()).trim().to_owned()),
			_ => None,
		};
	}

	if sym_kind == SymbolKind::Heading {
		let line = text.line_text(node.start_position().row);
		let cleaned = line
			.trim()
			.trim_start_matches('#')
			.trim()
			.trim_end_matches('#')
			.trim();
		return (!cleaned.is_empty()).then(|| cleaned.to_owned());
	}

	if sym_kind == SymbolKind::Property {
		// JSON `pair` / YAML `block_mapping_pair` / TOML `table`.
		if let Some(key) = node.child_by_field_name("key") {
			let raw = text.slice(key.start_byte()..key.end_byte());
			let cleaned = raw.trim().trim_matches(['"', '\'']);
			return (!cleaned.is_empty()).then(|| cleaned.to_owned());
		}
		if matches!(node.kind(), "table" | "table_array_element") {
			let line = text.line_text(node.start_position().row);
			let cleaned = line.trim().trim_matches(['[', ']']).trim();
			return (!cleaned.is_empty()).then(|| cleaned.to_owned());
		}
		return None;
	}

	for field in ["name", "declarator", "type"] {
		if let Some(mut child) = node.child_by_field_name(field) {
			while let Some(inner) = child
				.child_by_field_name("declarator")
				.or_else(|| child.child_by_field_name("name"))
			{
				child = inner;
			}
			let s = text
				.slice(child.start_byte()..child.end_byte())
				.trim()
				.to_owned();
			if !s.is_empty() {
				return Some(s);
			}
		}
	}
	None
}
