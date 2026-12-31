//! The Session start-folder draft on the phone. The sheet owns the input
//! and suggestions; the shared editor saves the draft by Session ID.

use stencil_i18n::tr;
use stencil_ui::{Document, NodeId, ui};
use tern_icons::Icon;

use super::{
	Tern, defer,
	git::pathpick,
	menus::session_folder::{self, Editor},
	phone_sheet::{self, Dismiss, Parts, Spec},
};

#[derive(Clone)]
struct Pick(String);

/// The palette uses the same editor without an underlying action page.
pub(super) fn open(app: &mut Tern, id: u64) {
	let (name, value, source) = match session_folder::draft(app, id) {
		Ok(draft) => draft,
		Err(error) => return error.show(app),
	};
	phone_sheet::open(
		app,
		Spec::new(name)
			.dismiss(Dismiss::Cancel)
			.at(phone_sheet::Detent::Medium),
		move |app, parts| mount(app, parts, parts.page, None, id, &value, source),
	);
}

/// Back from the drawer's editor returns to the Session actions.
pub(super) fn push(app: &mut Tern, id: u64, parts: Parts, opener: NodeId) {
	let (name, value, source) = match session_folder::draft(app, id) {
		Ok(draft) => draft,
		Err(error) => return error.show(app),
	};
	phone_sheet::push(app, name, move |app, page| {
		mount(app, parts, page, Some(opener), id, &value, source);
	});
}

fn mount(
	app: &mut Tern,
	parts: Parts,
	page: NodeId,
	opener: Option<NodeId>,
	id: u64,
	value: &str,
	source: crate::browse::Source,
) {
	let ui = &mut app.ui;
	let mut input = NodeId::default();
	let mut suggestions = NodeId::default();
	let label = tr!("prefs.pages.start_folder");
	let editor = ui!(retain ui, page =>
		<section id="tn-ph-session-folder" class="ph-session-folder">
			<div class="ph-session-folder-field">
				<span id="tn-ph-session-folder-label" class="ph-session-folder-label">{label}</span>
				<input ref={&mut input} id="tn-ph-session-folder-input" type="text"
					aria-labelledby="tn-ph-session-folder-label"
					autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="done"/>
			</div>
			<div ref={&mut suggestions}/>
		</section>
	);
	let done = ui!(retain ui, parts.end =>
		<button id="tn-ph-session-folder-done" class="ps-done" type="button" data-preserve-focus=""
			on:click={move |doc, _| defer(doc, move |app| Editor::save(app, editor))}>
			{tr!("phone.sheet.done")}
		</button>
	);
	ui.set_attr(parts.done, "hidden", true);
	if opener.is_some() {
		ui.add_class(parts.root, "ph-session-folder-editing");
	}
	let picker = pathpick::mount_suggestions(app, input, suggestions, value, source, show_listing);
	Editor::bind(app, id, editor, picker, true);
	let ui = &mut app.ui;
	ui.on_action::<Pick>(editor, move |doc, Pick(value)| {
		let value = value.clone();
		defer(doc, move |app| {
			Editor::sync_browse(app, editor);
			pathpick::choose_suggestion(app, input, &value);
		});
		true
	});
	phone_sheet::on_leave(app, move |app| {
		pathpick::detach(&mut app.ui, picker);
		app.ui.take_state::<Editor>(editor);
		if let Some(opener) = opener
			&& phone_sheet::is_open(app)
		{
			app.ui.remove(done);
			app.ui.remove_attr(parts.done, "hidden");
			app.ui.remove_class(parts.root, "ph-session-folder-editing");
			app.ui.focus(opener);
		}
	});
}

fn show_listing(doc: &mut Document, suggestions: NodeId, paths: &[String], failed: bool) {
	let note = failed.then(|| tr!("stage.picker.could_not_list_the_folder"));
	ui!(patch doc, suggestions =>
		<div>
			if let Some(text) = note {
				<p class="ps-note" role="status">{text}</p>
			}
			if !paths.is_empty() {
				<h3 class="ps-section" id="tn-ph-session-folder-suggestions">{tr!("phone.start_folder.suggestions")}</h3>
				<div class="ps-group" role="group" aria-labelledby="tn-ph-session-folder-suggestions">
					for path in paths, key = path.clone() {
						<button class="ps-row ph-session-folder-suggestion" type="button"
							data-preserve-focus=""
							on:click={Pick(path.clone())}>
							<i:folder aria-hidden="true"/><span class="ps-lbl">{path.as_str()}</span>
						</button>
					}
				</div>
			}
		</div>
	);
}

/// Full renders can show a disconnected host even without a browse wake.
pub(super) fn sync_browse(app: &mut Tern) {
	if let Some(node) = app.ui.get_element_by_id("tn-ph-session-folder") {
		Editor::sync_browse(app, node);
	}
}
