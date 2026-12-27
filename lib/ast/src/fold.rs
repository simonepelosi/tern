//! AST-based code folding ranges.
//!
//! Walks a tree-sitter syntax tree to produce structural fold ranges for
//! declarations, blocks, control flow, imports, multi-line/consecutive
//! comments, JSX/HTML elements, and JSON/YAML/TOML containers.

#[cfg(native)]
use crate::{text::SourceText, walk};

/// Category of an AST fold range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FoldKind {
	/// A code block, declaration, control-flow body, element, or data container.
	Code,
	/// A block comment, doc comment, or run of consecutive line comments.
	Comment,
	/// A run of consecutive import / `use` / `#include` declarations.
	Imports,
}

/// One foldable line range (0-based inclusive).
///
/// Line `start_line` remains visible as the fold header; lines
/// `start_line + 1 ..= end_line` are hidden when folded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FoldRange {
	/// 0-based header line.
	pub start_line: usize,
	/// 0-based last line hidden by the fold.
	pub end_line:   usize,
	/// Semantic category of this fold.
	pub kind:       FoldKind,
}

/// Extracts sorted, deduplicated AST fold ranges from `tree` over `text`.
#[cfg(native)]
pub fn folds(tree: &tree_sitter::Tree, text: &impl SourceText) -> Vec<FoldRange> {
	let mut out: Vec<FoldRange> = Vec::new();
	let root = tree.root_node();
	walk::named(root, |node| collect_folds(node, text, &mut out));
	collect_group_folds(root, &mut out);

	// Deduplicate by start_line, preferring the widest fold (and non-comment if
	// tied).
	out.sort_unstable_by(|a, b| {
		a.start_line
			.cmp(&b.start_line)
			.then_with(|| b.end_line.cmp(&a.end_line))
	});
	out.dedup_by(|later, kept| later.start_line == kept.start_line);
	out
}

/// Adds `node`'s own fold; answers whether the nodes in it may have some.
#[cfg(native)]
fn collect_folds(
	node: tree_sitter::Node<'_>,
	text: &impl SourceText,
	out: &mut Vec<FoldRange>,
) -> bool {
	let start_row = node.start_position().row;
	let mut end_row = node.end_position().row;

	// If a node ends at column 0 of the next line (common for Python suites,
	// YAML block mappings, Markdown sections, or trailing-newline tokens), pull
	// end_row back to the last line actually occupied by the node.
	if node.end_position().column == 0 && end_row > start_row {
		end_row -= 1;
	}

	if end_row > start_row {
		let kind = node.kind();
		if let Some(fold_kind) = classify_fold_node(kind) {
			let skip_empty_delims = is_delimited_empty(node, text, start_row, end_row);
			if !skip_empty_delims {
				out.push(FoldRange {
					start_line: start_row,
					end_line:   end_row,
					kind:       fold_kind,
				});
			}
		}
	}

	// Single-line subtrees can't contain multi-line folds.
	end_row > start_row
}

/// Collects runs of consecutive import statements or consecutive single-line
/// comments under a container node.
#[cfg(native)]
fn collect_group_folds(root: tree_sitter::Node<'_>, out: &mut Vec<FoldRange>) {
	let mut stack = vec![root];
	while let Some(node) = stack.pop() {
		let mut cursor = node.walk();
		let mut import_run: Option<(usize, usize)> = None;
		let mut comment_run: Option<(usize, usize)> = None;

		let flush_imports = |run: &mut Option<(usize, usize)>, out: &mut Vec<FoldRange>| {
			if let Some((start, end)) = run.take()
				&& end > start
			{
				out.push(FoldRange {
					start_line: start,
					end_line:   end,
					kind:       FoldKind::Imports,
				});
			}
		};
		let flush_comments = |run: &mut Option<(usize, usize)>, out: &mut Vec<FoldRange>| {
			if let Some((start, end)) = run.take()
				&& end >= start + 2
			{
				out.push(FoldRange {
					start_line: start,
					end_line:   end,
					kind:       FoldKind::Comment,
				});
			}
		};

		for child in node.named_children(&mut cursor) {
			let kind = child.kind();
			let start_row = child.start_position().row;
			let mut end_row = child.end_position().row;
			if child.end_position().column == 0 && end_row > start_row {
				end_row -= 1;
			}

			if is_import_node(kind) {
				flush_comments(&mut comment_run, out);
				match &mut import_run {
					Some((_, last)) if start_row <= *last + 1 => *last = (*last).max(end_row),
					_ => {
						flush_imports(&mut import_run, out);
						import_run = Some((start_row, end_row));
					},
				}
			} else if is_line_comment_node(kind) && start_row == end_row {
				flush_imports(&mut import_run, out);
				match &mut comment_run {
					Some((_, last)) if start_row == *last + 1 => *last = end_row,
					_ => {
						flush_comments(&mut comment_run, out);
						comment_run = Some((start_row, end_row));
					},
				}
			} else {
				flush_imports(&mut import_run, out);
				flush_comments(&mut comment_run, out);
				if end_row > start_row && is_group_container(kind) {
					stack.push(child);
				}
			}
		}
		flush_imports(&mut import_run, out);
		flush_comments(&mut comment_run, out);
	}
}

#[cfg(native)]
fn is_delimited_empty(
	node: tree_sitter::Node<'_>,
	text: &impl SourceText,
	start_row: usize,
	end_row: usize,
) -> bool {
	if end_row != start_row + 1 {
		return false;
	}
	// If the closing line only contains a closing delimiter (e.g. `fn f()
	// {\n}`), folding it hides nothing meaningful.
	let line = text.line_text(end_row);
	let trimmed = line.trim();
	matches!(trimmed, "}" | "};" | "}," | "]" | "]," | "];" | ")" | ")," | ");")
		&& node.start_position().row == start_row
}

#[cfg(native)]
fn classify_fold_node(kind: &str) -> Option<FoldKind> {
	// Skip root / document nodes.
	if matches!(
		kind,
		"source_file"
			| "program"
			| "module"
			| "translation_unit"
			| "document"
			| "stream"
			| "fragment"
			| "stylesheet"
			| "compilation_unit"
	) {
		return None;
	}

	// Comments (multi-line block / doc comments).
	if kind.contains("comment") {
		return Some(FoldKind::Comment);
	}

	// Multi-line imports (e.g. `use foo::{a, b};` or `import (\n...\n)`).
	if is_import_node(kind) {
		return Some(FoldKind::Imports);
	}

	// Declarations, blocks, control flow, JSX/HTML, data containers.
	let is_code = matches!(
		kind,
		// Functions, methods, closures
		"function_item"
			| "function_declaration"
			| "function_definition"
			| "function_expression"
			| "generator_function"
			| "generator_function_declaration"
			| "arrow_function"
			| "method_definition"
			| "method_declaration"
			| "constructor_declaration"
			| "closure_expression"
			| "func_literal"
			| "lambda"
			// Types, traits, impls, classes, modules
			| "impl_item"
			| "trait_item"
			| "struct_item"
			| "enum_item"
			| "union_item"
			| "mod_item"
			| "macro_definition"
			| "class_declaration"
			| "class_definition"
			| "class_specifier"
			| "struct_specifier"
			| "enum_specifier"
			| "interface_declaration"
			| "enum_declaration"
			| "type_spec"
			| "struct_type"
			| "interface_type"
			| "namespace_definition"
			| "internal_module"
			| "module_declaration"
			| "record_declaration"
			// Control flow
			| "match_expression"
			| "match_block"
			| "match_arm"
			| "switch_statement"
			| "expression_switch_statement"
			| "type_switch_statement"
			| "select_statement"
			| "if_expression"
			| "if_statement"
			| "elif_clause"
			| "else_clause"
			| "for_expression"
			| "for_statement"
			| "for_in_statement"
			| "while_expression"
			| "while_statement"
			| "loop_expression"
			| "do_statement"
			| "try_statement"
			| "catch_clause"
			| "finally_clause"
			| "except_clause"
			| "with_statement"
			| "case_statement"
			// Blocks and literals
			| "block"
			| "compound_statement"
			| "statement_block"
			| "declaration_list"
			| "field_declaration_list"
			| "enum_variant_list"
			| "class_body"
			| "interface_body"
			| "object_type"
			| "object"
			| "array"
			| "array_expression"
			| "struct_expression"
			| "composite_literal"
			| "dictionary"
			| "list"
			| "tuple"
			| "set"
			| "arguments"
			| "parameters"
			| "formal_parameters"
			| "macro_invocation"
			// JSX / HTML / XML
			| "jsx_element"
			| "jsx_fragment"
			| "element"
			| "script_element"
			| "style_element"
			// CSS
			| "rule_set"
			| "media_statement"
			| "keyframes_statement"
			| "supports_statement"
			// YAML / TOML / JSON
			| "block_mapping"
			| "block_mapping_pair"
			| "block_sequence"
			| "flow_mapping"
			| "flow_sequence"
			| "table"
			| "table_array_element"
			| "inline_table"
			| "pair"
			// Markdown
			| "section"
			| "fenced_code_block"
			| "block_quote"
			// Shell
			| "subshell"
	);

	is_code.then_some(FoldKind::Code)
}

#[cfg(native)]
fn is_import_node(kind: &str) -> bool {
	kind.contains("import")
		|| matches!(
			kind,
			"use_declaration" | "using_directive" | "preproc_include" | "extern_crate_declaration"
		)
}

#[cfg(native)]
fn is_line_comment_node(kind: &str) -> bool {
	matches!(kind, "line_comment" | "comment")
}

#[cfg(native)]
fn is_group_container(kind: &str) -> bool {
	matches!(
		kind,
		"mod_item"
			| "declaration_list"
			| "block"
			| "namespace_definition"
			| "class_body"
			| "statement_block"
	)
}
