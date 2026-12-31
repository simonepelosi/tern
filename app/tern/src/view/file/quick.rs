//! Quick Look on the phone (files-open-01): a long press on a path (a chat
//! chip, a terminal link, a path in a file) lifts the file at its line as a
//! card ([`super::super::quicklook`]), with a menu under it: Open · Show in
//! Files · Add to message · Copy path · Share. A tap on the card's Open, or
//! a plain tap on the path, opens the file as a page.

use stencil_code::LineRange;
use stencil_kit::MenuItem;
use stencil_ui::gfx::Rect;
use tern_icons::Icon;

use super::{FileRef, Return, open_page, phone::show_in_files};
use crate::{
	plugins,
	view::{
		Tern, menus, quicklook,
		touch::{self, Haptic},
	},
};

/// How far under the card its menu buds (px).
const MENU_GAP: f32 = 8.0;

/// Lifts `file` at `line` out of the viewport box `from` (the
/// path pressed) as the Quick Look card, its menu under it.
///
/// A medium impact as it lifts. `back` names the way back for Open's page.
/// False when there is nothing to show.
pub fn quick_look(
	app: &mut Tern,
	file: FileRef,
	line: Option<LineRange>,
	from: Rect,
	back: Option<Return>,
) -> bool {
	let Some(owner) = app.session.focus_id() else {
		return false;
	};
	let target = stencil_code::OpenTarget::Path {
		path: file.path.to_string_lossy().into_owned(),
		line,
		col: None,
		fragment: None,
	};
	if !quicklook::open(app, owner, &target, from) {
		return false;
	}
	touch::haptic(app, Haptic::Medium);
	let under = quicklook::card(app).map_or(from, |card| app.ui.rect(card).raw());
	let path = file.path.to_string_lossy().into_owned();
	let back = std::rc::Rc::new(std::cell::RefCell::new(back));
	let (open, shown, shared, copied, added) =
		(file.clone(), file.clone(), file, path.clone(), path);
	let items = vec![
		MenuItem::new(stencil_i18n::tr!("files_carly.file_quick.open"))
			.lead(Icon::Open)
			.on_click(move |doc| {
				let open = open.clone();
				let back = std::rc::Rc::clone(&back);
				crate::view::defer(doc, move |app| {
					quicklook::close(app);
					touch::haptic(app, Haptic::Selection);
					open_page(app, open, line, plugins::Origin::Link, back.borrow_mut().take());
				});
			}),
		MenuItem::new(stencil_i18n::tr!("files_carly.file_quick.show_in_files"))
			.lead(Icon::Folder)
			.on_click(move |doc| {
				let shown = shown.clone();
				crate::view::defer(doc, move |app| {
					quicklook::close(app);
					touch::haptic(app, Haptic::Selection);
					show_in_files(app, &shown);
				});
			}),
		MenuItem::new(stencil_i18n::tr!("files_carly.file_quick.add_to_message"))
			.lead(Icon::PathInsert)
			.on_click(move |doc| {
				let added = added.clone();
				crate::view::defer(doc, move |app| {
					quicklook::close(app);
					touch::haptic(app, Haptic::Selection);
					app.paste_into(owner, &format!("@{added} "), Vec::new());
				});
			}),
		MenuItem::new(stencil_i18n::tr!("files_carly.file_quick.copy_path"))
			.lead(Icon::Copy)
			.sub(line.map_or_default(|l| format!(":{l}")))
			.on_click(move |doc| {
				let text = line.map_or_else(|| copied.clone(), |l| format!("{copied}:{l}"));
				crate::view::defer(doc, move |app| {
					quicklook::close(app);
					touch::haptic(app, Haptic::Selection);
					super::copy_text(app, &text);
				});
			}),
		MenuItem::new(stencil_i18n::tr!("files_carly.file_quick.share"))
			.lead(Icon::Share)
			.on_click(move |doc| {
				let shared = shared.clone();
				crate::view::defer(doc, move |app| {
					quicklook::close(app);
					touch::haptic(app, Haptic::Selection);
					share(app, &shared, under);
				});
			}),
	];
	menus::open_at(app, under.x, under.y + under.h + MENU_GAP, items);
	true
}

/// Hands `file` to the system's share sheet, anchored at `anchor`.
fn share(app: &mut Tern, file: &FileRef, anchor: Rect) {
	let local = crate::session::hosts::on_this_machine(file.host);
	let data = stencil_window::ShareData {
		title: Some(file.name().to_owned()),
		text:  (!local).then(|| file.path.to_string_lossy().into_owned()),
		urls:  Vec::new(),
		files: if local {
			vec![file.path.clone()]
		} else {
			Vec::new()
		},
	};
	app.system.share(data, anchor);
}
