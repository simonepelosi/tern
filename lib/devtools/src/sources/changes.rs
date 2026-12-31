//! The Changes drawer: per stylesheet the devtools edited, a unified diff
//! of its original text against the current one (+/− line tints, old and new
//! line numbers), Revert per sheet, Copy all changes, Save patch, an empty
//! state. Unchanged texts keep their diff sections, even across a publication
//! from another process.

use std::{
	borrow::Cow,
	fmt::Write as _,
	path::{Component, Path},
	sync::Arc,
};

use stencil_diff::{Hunk, structured_patch_hunks};
use stencil_i18n::tr;
use stencil_icons::Icon;
use stencil_kit::{Empty, ToastLevel};
use stencil_ui::{Document, NodeId, Tag, ui};
use stencil_window::system::{DialogResult, FileFilter, SaveDialog, System};

use super::{Request, Sheet};
use crate::{
	link::{DrawerTab, Request as LinkRequest},
	view::{Front, FrontState, with_front},
};

/// Context lines around each change.
const CONTEXT: u32 = 3;

/// One edited sheet's section.
struct Section {
	/// The sheet.
	name:     String,
	/// Its original text when rendered.
	original: Arc<str>,
	/// Its current text when rendered.
	source:   Arc<str>,
	/// The section element.
	node:     NodeId,
}

/// The mounted drawer pane.
pub(super) struct Drawer {
	/// The section list.
	list:     NodeId,
	/// The summary in the bar.
	count:    NodeId,
	/// Copy all changes.
	copy:     NodeId,
	/// Save the patch.
	save:     NodeId,
	/// Shown with nothing edited.
	empty:    NodeId,
	/// Rendered sections, in first-edit order.
	sections: Vec<Section>,
	/// The model version rendered.
	seen:     Option<u64>,
}

impl Drawer {
	/// Mounts the drawer into `host`.
	pub(super) fn mount(ui: &mut Document, host: NodeId) -> Self {
		let (mut count, mut copy, mut save, mut list, mut empty) = Default::default();
		ui!(retain ui, host =>
			<div class="dt-changes">
				<div class="dt-chg-bar">
					<span ref={&mut count} class="dt-chg-count"/>
					<span class="dt-fill"/>
					<button ref={&mut copy} class="dt-chg-btn" title={tr!("changes.copy_all_title")}
						aria-label={tr!("changes.copy_all")}
						on:click={|doc, _| with_front(doc, |doc, dt| copy_all(doc, dt))}><i:copy/><span>{tr!("changes.copy_all")}</span></button>
					<button ref={&mut save} class="dt-chg-btn dt-chg-save"
						on:click={|doc, _| with_front(doc, |_, dt| {
							let patch = unified(dt);
							if !patch.is_empty() {
								dt.patch_to_save = Some(patch);
							}
						})}><i:save/><span>{tr!("changes.save_patch")}</span></button>
				</div>
				<div ref={&mut list} class="dt-chg-list" role="list" aria-label={tr!("changes.list_label")}/>
				<div ref={&mut empty}/>
			</div>
		);
		Empty::default()
			.title(tr!("changes.empty_title"))
			.body(tr!("changes.empty_body"))
			.skin(stencil_kit::EmptySkin {
				root: "dt-chg-empty",
				title: "dt-chg-empty-title",
				..Default::default()
			})
			.mount_into(ui, empty);
		Self { list, count, copy, save, empty, sections: Vec::new(), seen: None }
	}
}

/// The edited sheets: name, original and current text, in model order.
fn edited(dt: &FrontState) -> Vec<(String, Arc<str>, Arc<str>)> {
	dt.model()
		.sources
		.sheets
		.iter()
		.filter_map(|s| {
			let original = s.original.as_ref()?;
			Some((s.name.clone(), Arc::clone(original), Arc::clone(&s.source)))
		})
		.collect()
}

/// Renders the drawer while it shows and the model changed.
pub(super) fn render(ui: &mut Document, dt: &mut FrontState) {
	if !dt.view().drawer_shows(DrawerTab::Changes) {
		return;
	}
	let version = dt.model().sources.version;
	if dt.panels.sources.changes.seen == Some(version) {
		return;
	}
	dt.panels.sources.changes.seen = Some(version);
	let sheets = edited(dt);
	let d = &mut dt.panels.sources.changes;
	let mut kept = Vec::with_capacity(sheets.len());
	let mut old = std::mem::take(&mut d.sections);
	for (name, original, source) in sheets {
		let reuse = old
			.iter()
			.position(|s| s.name == name && s.original == original && s.source == source);
		let section = if let Some(at) = reuse {
			old.remove(at)
		} else {
			let node = section(ui, &name, &original, &source);
			Section { name, original, source, node }
		};
		// Appending in order moves kept sections into place.
		ui.append(d.list, section.node);
		kept.push(section);
	}
	for gone in old {
		ui.remove(gone.node);
	}
	let n = kept.len();
	d.sections = kept;
	let (added, removed) = d.sections.iter().fold((0, 0), |(a, r), s| {
		let (sa, sr) = stats(&s.original, &s.source);
		(a + sa, r + sr)
	});
	let summary = match n {
		0 => String::new(),
		n => tr!("changes.summary", count = n, added = added, removed = removed),
	};
	ui.set_text(d.count, &summary);
	ui.toggle_class(d.empty, "hidden", n > 0);
	ui.toggle_class(d.list, "hidden", n == 0);
	let no_changes = added == 0 && removed == 0;
	ui.toggle_class(d.copy, "hidden", no_changes);
	ui.toggle_class(d.save, "hidden", no_changes);
}

/// Added and removed line counts of `original` → `source`.
fn stats(original: &str, source: &str) -> (usize, usize) {
	structured_patch_hunks(original, source, Some(0))
		.iter()
		.flat_map(|h| &h.lines)
		.fold((0, 0), |(a, r), line| match line.as_bytes().first() {
			Some(b'+') => (a + 1, r),
			Some(b'-') => (a, r + 1),
			_ => (a, r),
		})
}

/// One sheet's section: head (name, counts, Revert) and its diff.
fn section(ui: &mut Document, name: &str, original: &str, source: &str) -> NodeId {
	let hunks = structured_patch_hunks(original, source, Some(CONTEXT));
	let (added, removed) = stats(original, source);
	let first = hunks.first().map_or(1, |h| h.new_start.max(1));
	let open_name = name.to_owned();
	let revert_name = name.to_owned();
	let root = ui.create(Tag::Section);
	let mut diff = NodeId::default();
	ui!(patch ui, root =>
		<section class="dt-chg-file" role="listitem" aria-label={name.to_owned()}>
			<div class="dt-chg-head">
				<button class="dt-chg-name" title={tr!("changes.open_in_sources")}
					on:click={move |doc, _| {
						let open_name = open_name.clone();
						with_front(doc, |doc, dt| dt.reveal_source(doc, &open_name, first, 1));
					}}>{name}</button>
				<span class="dt-chg-stat"><span class="add">{format!("+{added}")}</span>" "<span class="del">{format!("−{removed}")}</span></span>
				<span class="dt-fill"/>
				<button class="dt-chg-btn" title={tr!("changes.revert_title")}
					on:click={move |doc, _| {
						let revert_name = revert_name.clone();
						with_front(doc, |_, dt| {
							dt.send(LinkRequest::Sources(Request::Revert(revert_name.clone())));
						});
					}}><i:revert/><span>{tr!("changes.revert")}</span></button>
			</div>
			<div ref={&mut diff} class="dt-chg-diff"/>
		</section>
	);
	if hunks.is_empty() {
		ui!(retain ui, diff => <div class="dt-chg-same">{tr!("changes.same_text")}</div>);
	}
	for hunk in &hunks {
		diff_rows(ui, diff, hunk);
	}
	root
}

/// A hunk's header row and its line rows under `parent`.
fn diff_rows(ui: &mut Document, parent: NodeId, hunk: &Hunk) {
	let header = format!(
		"@@ -{},{} +{},{} @@",
		hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
	);
	let h = ui.create(Tag::Div);
	ui.append(parent, h);
	ui!(patch ui, h => <div class="dt-chg-hunk">{header}</div>);
	let (mut old, mut new) = (hunk.old_start, hunk.new_start);
	for line in &hunk.lines {
		let (sign, text) = line.split_at(line.chars().next().map_or_default(char::len_utf8));
		let (class, old_no, new_no) = match sign {
			"+" => {
				new += 1;
				("add", String::new(), (new - 1).to_string())
			},
			"-" => {
				old += 1;
				("del", (old - 1).to_string(), String::new())
			},
			" " => {
				old += 1;
				new += 1;
				("ctx", (old - 1).to_string(), (new - 1).to_string())
			},
			_ => continue,
		};
		let mark = match class {
			"add" => "+",
			"del" => "−",
			_ => " ",
		};
		let row = ui.create(Tag::Div);
		ui.append(parent, row);
		ui!(patch ui, row =>
			<div class="dt-chg-line">
				<span class="dt-chg-no" aria-hidden="true">{old_no}</span>
				<span class="dt-chg-no" aria-hidden="true">{new_no}</span>
				<span class="dt-chg-sign">{mark}</span>
				<span class="dt-chg-text">{text}</span>
			</div>
		);
		ui.add_class(row, class);
	}
}

/// Every edited sheet's changes as one unified diff.
pub(super) fn unified(dt: &FrontState) -> String {
	let mut out = String::new();
	for sheet in &dt.model().sources.sheets {
		let Some(original) = &sheet.original else {
			continue;
		};
		let hunks = structured_patch_hunks(original, &sheet.source, Some(CONTEXT));
		if hunks.is_empty() {
			continue;
		}
		let path = patch_path(sheet);
		let _ = writeln!(out, "--- a/{path}\n+++ b/{path}");
		for h in hunks {
			let _ = writeln!(
				out,
				"@@ -{},{} +{},{} @@",
				h.old_start - u32::from(h.old_lines == 0),
				h.old_lines,
				h.new_start - u32::from(h.new_lines == 0),
				h.new_lines,
			);
			for line in h.lines {
				out.push_str(&line);
				out.push('\n');
			}
		}
	}
	out
}

/// Use the actual checkout-relative source path when available, not the
/// cascade's display name. Shipping builds may have only the name.
fn patch_path(sheet: &Sheet) -> Cow<'_, str> {
	let path = sheet
		.file
		.as_deref()
		.filter(|path| {
			Path::new(path)
				.components()
				.all(|c| matches!(c, Component::Normal(_)))
		})
		.unwrap_or(&sheet.name);
	if cfg!(windows) {
		Cow::Owned(path.replace('\\', "/"))
	} else {
		Cow::Borrowed(path)
	}
}

/// Copies every change to the clipboard.
fn copy_all(ui: &mut Document, dt: &mut FrontState) {
	let text = unified(dt);
	if !text.is_empty() {
		dt.copy(ui, text);
	}
}

/// Exports the patch captured when Save was clicked, without changing its
/// sources.
pub(crate) fn save_patch(system: &mut System, patch: String) {
	system.save_file_then(
		SaveDialog {
			title: Some(tr!("changes.save_patch").into_owned()),
			button: Some(tr!("sources.save").into_owned()),
			name: Some("devtools-changes.patch".to_owned()),
			filters: vec![FileFilter {
				name:       tr!("changes.patch_file").into_owned(),
				extensions: vec!["patch".to_owned()],
			}],
			..SaveDialog::default()
		},
		patch.into_bytes().into(),
		|front: &mut Front, result| {
			if let DialogResult::Written(Err(error)) = result {
				stencil_kit::toast_level(
					&mut front.ui,
					ToastLevel::Error,
					&tr!("sources.save_failed", error = error.as_str()),
					"",
				);
			}
		},
	);
}
