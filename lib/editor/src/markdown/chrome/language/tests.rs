//! The language chip in a mounted editor: the menu opens on the chip,
//! inside the pane, and choosing rewrites only the fence's info.

use stencil_ui::{Key, gfx::Rect};

use super::{LANGS, choose};
use crate::markdown::tests::{App, app, frame};

const DOC: &str = "Code:\n\n```rust title=\"a.rs\"\nfn main() {}\n```\n\nAfter.\n";

/// Where the chip of the code block at `pos` is drawn.
fn chip_rect(app: &mut App, pos: usize) -> Rect {
	app.with(|md, ui, _| {
		let dom = md.editor.view().node_dom(pos).expect("drawn");
		let head = ui.children(dom).first().copied().expect("head");
		let chip = ui.children(head).first().copied().expect("label");
		ui.rect_now(chip).raw()
	})
}

/// Clicks the chip of the code block at `pos`.
fn click_chip(app: &mut App, pos: usize) {
	let r = chip_rect(app, pos);
	app.click(r.x + r.w / 2.0, r.y + r.h / 2.0);
	frame(app, 50.0);
	// The menu takes the focus once the press is done.
	app.ui.run_callbacks();
}

/// The position before the first code block.
fn code_pos(app: &mut App) -> usize {
	app.md().editor.state().doc.child(0).node_size()
}

#[test]
fn choosing_a_language_rewrites_only_the_fence_info() {
	let mut app = app(DOC);
	let pos = code_pos(&mut app);
	click_chip(&mut app, pos);
	app.with(|md, ui, _| {
		let m = md
			.chrome
			.language
			.as_ref()
			.expect("the chip opened the menu");
		assert_eq!(m.langs[m.index], "rust", "the current language is highlighted");
		let pop = ui.rect_now(m.pop).raw();
		let pane = crate::markdown::chrome::place::pane(ui, md.root);
		assert!(pop.y >= pane.y && pop.bottom() <= pane.bottom() + 0.5, "{pop:?} in {pane:?}");
	});
	let k = LANGS.iter().position(|&l| l == "python").expect("listed");
	choose(&mut app.ui, app.md.root(), k);
	assert!(app.md().chrome.language.is_none());
	assert_eq!(app.text(), DOC.replace("```rust", "```python"));
}

/// The menu was placed at its capped height, then grew to the whole room
/// above the chip: over the block and past the pane's foot. The block is
/// drawn again before the menu is placed, as when its highlights land then:
/// the menu was left where it was made, below the text, and revealing its
/// row scrolled the document, which closed it.
#[test]
fn the_menu_of_a_block_near_the_foot_opens_above_it_inside_the_pane() {
	let filler = "Text.\n\n".repeat(16);
	let mut app = app(&format!("{filler}```rust\nfn main() {{}}\n```\n"));
	let pos = app.with(|md, _, _| {
		let doc = &md.editor.state().doc;
		(0..16).map(|i| doc.child(i).node_size()).sum()
	});
	let r = chip_rect(&mut app, pos);
	app.click(r.x + r.w / 2.0, r.y + r.h / 2.0);
	app.with(|md, ui, _| {
		let hooks = crate::markdown::hooks(ui, md.root);
		md.editor
			.view_mut()
			.redraw(ui, pos, &mut md.kit.views(&hooks));
	});
	frame(&mut app, 50.0);
	app.ui.run_callbacks();
	frame(&mut app, 66.0);
	app.with(|md, ui, _| {
		let menu = md
			.chrome
			.language
			.as_ref()
			.expect("opening it does not scroll the document, which closes it");
		let pop = ui.rect_now(menu.pop).raw();
		let pane = crate::markdown::chrome::place::pane(ui, md.root);
		let block = md.editor.view().node_dom(pos).expect("drawn");
		let block = ui.rect_now(block).raw();
		assert!(pane.bottom() - block.y < pop.h, "{block:?} has no room below in {pane:?}");
		assert!(pop.y >= pane.y && pop.bottom() <= block.y + 8.0, "{pop:?} over {block:?}");
	});
}

/// A grammar the user installed was highlighted but never offered.
#[test]
fn the_users_own_grammars_are_offered() {
	let file =
		std::env::temp_dir().join(format!("stencil-lang-{}.sublime-syntax", std::process::id()));
	std::fs::write(
		&file,
		"%YAML 1.2\n---\nname: Systemd\nfile_extensions: [service]\nscope: \
		 source.systemd\ncontexts:\n  main:\n    - match: '^\\['\n      scope: keyword.section\n",
	)
	.expect("a grammar");
	stencil_highlight::user_syntaxes(vec![file.clone()]);
	let mut app = app(DOC);
	let pos = code_pos(&mut app);
	click_chip(&mut app, pos);
	std::fs::remove_file(&file).expect("removed");
	let k = app
		.md()
		.chrome
		.language
		.as_ref()
		.expect("open")
		.langs
		.iter()
		.position(|lang| lang == "systemd")
		.expect("listed");
	choose(&mut app.ui, app.md.root(), k);
	assert_eq!(app.text(), DOC.replace("```rust", "```systemd"));
}

#[test]
fn keys_move_without_wrapping_and_enter_chooses() {
	let mut app = app(DOC);
	let pos = code_pos(&mut app);
	click_chip(&mut app, pos);
	app.key(Key::Home);
	app.key(Key::Up);
	assert_eq!(app.md().chrome.language.as_ref().expect("open").index, 0, "no wrap at the top");
	app.key(Key::End);
	app.key(Key::Down);
	let m = app.md().chrome.language.as_ref().expect("open");
	assert_eq!(m.index, LANGS.len() - 1, "no wrap at the end");
	app.key(Key::Home);
	app.key(Key::Down);
	app.key(Key::Enter);
	assert_eq!(app.text(), DOC.replace("```rust", "```bash"));
}

#[test]
fn add_a_language_shows_only_for_hosts_that_add_and_asks_the_host() {
	let mut app = app(DOC);
	let pos = code_pos(&mut app);
	click_chip(&mut app, pos);
	app.key(Key::End);
	assert_eq!(
		app.md().chrome.language.as_ref().expect("open").index,
		LANGS.len() - 1,
		"no row after the languages",
	);
	app.key(Key::Escape);

	app.set_adds(true);
	click_chip(&mut app, pos);
	app.key(Key::End);
	assert_eq!(
		app.md().chrome.language.as_ref().expect("open").index,
		LANGS.len(),
		"\"Add a language…\" is the last row",
	);
	app.key(Key::Enter);
	assert_eq!(app.added(), 1, "choosing it asks the host");
	assert!(app.md().chrome.language.is_none(), "and closes the menu");
	assert_eq!(app.text(), DOC, "without editing the block");
}

#[test]
fn the_row_under_the_pointer_is_the_one_enter_chooses() {
	let mut app = app(DOC);
	let pos = code_pos(&mut app);
	click_chip(&mut app, pos);
	// To the top, where the row hovered shows.
	app.key(Key::Home);
	frame(&mut app, 66.0);
	let k = LANGS.iter().position(|&l| l == "bash").expect("listed");
	let r = app.with(|md, ui, _| {
		let pop = md.chrome.language.as_ref().expect("open").pop;
		let mut rows = Vec::new();
		let mut stack = vec![pop];
		while let Some(node) = stack.pop() {
			if ui.has_class(node, "ck-item") && ui.text_content(node) == "bash" {
				rows.push(node);
			}
			stack.extend(ui.children(node).iter().copied());
		}
		let row = rows.first().copied().expect("the bash row");
		ui.rect_now(row).raw()
	});
	app.hover(r.x + r.w / 2.0, r.y + r.h / 2.0);
	assert_eq!(
		app.md().chrome.language.as_ref().expect("open").index,
		k,
		"the list's highlight reaches the menu"
	);
	app.key(Key::Enter);
	assert_eq!(app.text(), DOC.replace("```rust", "```bash"));
}

#[test]
fn escape_closes_without_editing() {
	let mut app = app(DOC);
	let pos = code_pos(&mut app);
	click_chip(&mut app, pos);
	app.key(Key::Escape);
	assert!(app.md().chrome.language.is_none());
	assert_eq!(app.text(), DOC);
}
