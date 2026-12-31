//! The phone's edit menu over a terminal's touch selection.
//!
//! On a touch client ([`super::phone::client`]) a long press on a word in a
//! terminal selects it with handles
//! ([`stencil_termview::TermHost::touch_select`]); this module answers the
//! grid's [`TouchSelect`] moments: a light impact when the selection starts, a
//! selection tick per row a dragged handle crosses, and a glass pill in the
//! shape of iOS's edit menu hung from the selected rows
//! ([`Grid::selection_anchor`](stencil_termview::Grid::selection_anchor): above
//! them, below them when there is no room), which follows them as
//! the pane scrolls. It is paged: `Copy · Paste · Select Line · Select
//! Block · ▸`, then `◂ · Quote · Find “…” · Share… · ⋯` (Quote with a
//! docked composer, Share where the system shares; a lost host's text takes
//! no Paste, `term-select.css`). It pops in over .2s
//! (.96→1 and a fade), pages slide; it hides while a handle is dragged and
//! comes back when it is let go or the selection is tapped.

use std::rc::Rc;

use serde_json::{Value, json};
use stencil_i18n::tr;
use stencil_platform::ShareData;
use stencil_termview::{GridMenu, TouchSelect};
use stencil_ui::{Document, NodeId, Tag, ui};
use tern_icons::Icon;

use super::{
	Tern,
	commands::Command,
	touch::{self, Haptic},
};

/// The phone edit menu's stylesheet (`styles/term-select.css`): the glass
/// pill over a terminal's touch selection (`.ts-menu`) on `html.tn-touch`.
const SHEET: stencil_ui::Sheet = stencil_ui::sheet!("../../styles/term-select.css");

/// Registers the edit menu's [stylesheet](SHEET) with the window, once: the
/// menu rebuilds under the phone shell, so the policy is window-wide.
pub(in crate::view) fn install(app: &mut Tern) {
	stencil_kit::add_sheets(&mut app.ui, &[SHEET]);
}

/// The edit menu's state.
#[derive(Debug, Default)]
pub struct State {
	/// The menu showing, if any.
	menu: Option<Menu>,
}

/// A shown menu.
#[derive(Clone, Copy, Debug)]
struct Menu {
	/// The grid whose selection it acts on.
	pane:  u64,
	/// `.ts-menu`.
	root:  NodeId,
	/// Its two `.ts-page`s.
	pages: [NodeId; 2],
	/// The page showing (1 or 2).
	page:  u8,
}

/// The grid `id`'s touch selection changed: plays its haptic and shows,
/// hides or drops the menu.
pub fn event(app: &mut Tern, id: u64, what: TouchSelect) {
	match what {
		TouchSelect::Started => {
			touch::haptic(app, Haptic::Light);
			show(app, id);
		},
		TouchSelect::Released | TouchSelect::Tapped => show(app, id),
		TouchSelect::Row => touch::haptic(app, Haptic::Selection),
		TouchSelect::Grabbed | TouchSelect::Cleared => close(app),
	}
}

/// Selects the output of the latest finished command block showing in
/// grid `id` (shell integration's marks) and shows the handles and the
/// menu. False when no block's marks show.
pub fn select_output(app: &mut Tern, id: u64) -> bool {
	let Some(handle) = app.stage.grid_handle(id) else {
		return false;
	};
	let Tern { ui, session, .. } = app;
	let selected = session
		.pane_mut(id)
		.and_then(crate::session::Pane::navigable_mut)
		.and_then(|term| {
			handle.with_term(ui, Some(term), |grid, ui, term| {
				term.is_some_and(|t| grid.touch_select_output(ui, t))
			})
		})
		.unwrap_or(false);
	if selected {
		show(app, id);
	}
	selected
}

/// The menu for automation: its pane, page and the selected text.
pub fn state(app: &Tern) -> Value {
	app.phone_ui.term_select.menu.map_or(Value::Null, |m| {
		json!({
			"pane": m.pane,
			"page": m.page,
			"text": super::read::selection(app, m.pane),
		})
	})
}

/// Removes the menu.
pub(super) fn close(app: &mut Tern) {
	if let Some(menu) = app.phone_ui.term_select.menu.take()
		&& app.ui.contains(menu.root)
	{
		app.ui.remove(menu.root);
	}
}

/// Drops grid `id`'s touch selection and the menu.
fn end(app: &mut Tern, id: u64) {
	close(app);
	if let Some(handle) = app.stage.grid_handle(id) {
		let Tern { ui, session, .. } = app;
		let term = session
			.pane_mut(id)
			.and_then(crate::session::Pane::navigable_mut);
		handle.with_term(ui, term, |grid, ui, term| grid.end_touch_select(ui, term));
	}
}

/// Shows the menu's first page over grid `id`'s touch selection.
fn show(app: &mut Tern, id: u64) {
	close(app);
	super::chat_select::close(app);
	let Some(anchor) = app
		.stage
		.grid(&app.ui, id)
		.and_then(|g| g.selection_anchor())
	else {
		return;
	};
	let pane = app.session.mirror_host(id).unwrap_or(id);
	let quote = super::composer::reply_quote(app, pane);
	let find = super::read::selection(app, id).map(|text| {
		let line = text.lines().next().unwrap_or_default().trim();
		let short: String = line.chars().take(14).collect();
		let more = line.chars().count() > 14 || text.trim_end().contains('\n');
		tr!("phone.term_select.find_selection", short = short, suffix = if more { "…" } else { "" })
	});
	let ui = &mut app.ui;
	let (mut one, mut two) = (NodeId::default(), NodeId::default());
	let root = ui!(retain ui, anchor =>
		<div class="ts-menu">
			<div class="ts-pill" role="menu" aria-label={tr!("phone.term_select.edit")}
				on:pointerdown={|_, ev| ev.keep_focus()}>
				<div ref={&mut one} class="ts-page"/>
				<div ref={&mut two} class="ts-page"/>
			</div>
		</div>
	);
	item(app, one, &tr!("phone.term_select.copy"), "ts-copy", move |app| {
		if super::keys::copy(app, id) {
			touch::haptic(app, Haptic::Success);
		}
		close(app);
	});
	item(app, one, &tr!("phone.term_select.paste"), "ts-paste", move |app| {
		end(app, id);
		Command::Paste.run(app);
	});
	item(app, one, &tr!("phone.term_select.select_line"), "ts-line", move |app| {
		if let Some(handle) = app.stage.grid_handle(id) {
			let Tern { ui, session, .. } = app;
			if let Some(term) = session
				.pane_mut(id)
				.and_then(crate::session::Pane::navigable_mut)
			{
				handle.with_term(ui, Some(term), |grid, ui, term| {
					if let Some(term) = term {
						grid.touch_select_line(ui, term);
					}
				});
			}
		}
	});
	item(app, one, &tr!("phone.term_select.select_block"), "ts-block", move |app| {
		if let Some(handle) = app.stage.grid_handle(id) {
			let Tern { ui, session, .. } = app;
			if let Some(term) = session
				.pane_mut(id)
				.and_then(crate::session::Pane::navigable_mut)
			{
				handle.with_term(ui, Some(term), |grid, ui, term| {
					if let Some(term) = term {
						grid.touch_select_block(ui, term);
					}
				});
			}
		}
	});
	arrow(app, one, &tr!("phone.term_select.more"), "next", move |app| page(app, 2));
	arrow(app, two, &tr!("phone.term_select.back"), "prev", move |app| page(app, 1));
	if let Some(quoted) = quote {
		item(app, two, &tr!("phone.term_select.quote"), "ts-quote", move |app| {
			end(app, id);
			super::composer::reply(app, pane, &quoted);
		});
	}
	if let Some(label) = find {
		item(app, two, &label, "ts-find", move |app| {
			let text = super::read::selection(app, id).unwrap_or_default();
			end(app, id);
			super::find::open(app);
			super::find::set_query(app, text.lines().next().unwrap_or_default());
		});
	}
	if SHARES {
		item(app, two, &tr!("phone.term_select.share"), "ts-share", move |app| {
			let Some(text) = super::read::selection(app, id) else {
				return;
			};
			let at = app
				.phone_ui
				.term_select
				.menu
				.map_or_default(|m| app.ui.rect(m.root).raw());
			close(app);
			let anchor = at;
			app.system
				.share(ShareData { text: Some(text), ..ShareData::default() }, anchor);
		});
	}
	item(app, two, &tr!("phone.term_select.more_actions"), "ts-more", move |app| {
		let at = app
			.phone_ui
			.term_select
			.menu
			.map_or_default(|m| app.ui.rect(m.root).raw());
		close(app);
		let c = at.center();
		let selection_url = app
			.session
			.pane(id)
			.and_then(|p| p.term.as_ref().or(p.ended.as_ref()))
			.and_then(|term| term.screen().selection_url());
		let menu = GridMenu { x: c.x, y: c.y, selected: true, selection_url, ..GridMenu::default() };
		super::menus::pane_menu(app, pane, menu);
	});
	app.ui.set_attr(two, "hidden", true);
	// Told before the menu first paints, once its place over the selection
	// is known.
	app.ui.observe_size(root, |ui, root, _| fit(ui, root));
	app.phone_ui.term_select.menu = Some(Menu { pane: id, root, pages: [one, two], page: 1 });
}

/// How far a page's labels step down for room: two lines, 13px, 12px.
const STEPS: [&str; 3] = ["1", "2", "3"];

/// Sizes menu `root`'s shown page to the terminal: its labels in one line at
/// full size where they fit, else the first of [`STEPS`] that holds them
/// within a row's height, else the last.
pub(super) fn fit(ui: &mut Document, root: NodeId) {
	let Some(&pill) = ui.children(root).first() else {
		return;
	};
	ui.remove_attr(root, "data-step");
	ui.rect(root);
	let row = ui.box_size(root).h;
	for step in STEPS {
		let size = ui.box_size(pill);
		if ui.scroll_size(pill).w <= ui.client_size(pill).w + 0.5 && size.h <= row + 0.5 {
			return;
		}
		ui.set_attr(root, "data-step", step);
		ui.rect(root);
	}
}

/// Whether the system can share text here (`System::share` does nothing
/// on Android and Linux yet).
pub(super) const SHARES: bool = !cfg!(any(target_os = "android", target_os = "linux"));

/// Adds a menu item labelled `label` with class `class` (`ts-more`: the
/// ⋯ glyph instead of the label) to page `page`, running `run`.
pub(super) fn item(
	app: &mut Tern,
	page: NodeId,
	label: &str,
	class: &str,
	run: impl Fn(&mut Tern) + 'static,
) {
	let ui = &mut app.ui;
	let run = Rc::new(run);
	let node = ui.create(Tag::Button);
	ui.append(page, node);
	if class == "ts-more" {
		ui!(patch ui, node =>
			<button class="ts-item ts-icon tp-press" role="menuitem" aria-label={label.to_owned()}
				on:click={move |doc, _| {
					let run = Rc::clone(&run);
					super::defer(doc, move |app| run(app));
				}}><i:more/></button>
		);
	} else {
		ui!(patch ui, node =>
			<button class="ts-item tp-press" role="menuitem"
				on:click={move |doc, _| {
					let run = Rc::clone(&run);
					super::defer(doc, move |app| run(app));
				}}>{label}</button>
		);
	}
	ui.toggle_class(node, class, true);
}

/// Adds the paging arrow (`dir`: `next` or `prev`) to page `page`.
fn arrow(app: &mut Tern, page: NodeId, label: &str, dir: &str, run: impl Fn(&mut Tern) + 'static) {
	let ui = &mut app.ui;
	let run = Rc::new(run);
	let b = ui.create(Tag::Button);
	ui.append(page, b);
	ui!(patch ui, b =>
		<button class="ts-item ts-icon ts-arrow tp-press" role="menuitem" aria-label={label.to_owned()}
			on:click={move |doc, _| {
				let run = Rc::clone(&run);
				super::defer(doc, move |app| run(app));
			}}><i:chev-r/></button>
	);
	ui.toggle_class(b, dir, true);
}

/// Turns the menu to page `to` (1 or 2), sliding it in from its side.
fn page(app: &mut Tern, to: u8) {
	let Some(menu) = app.phone_ui.term_select.menu.as_mut() else {
		return;
	};
	menu.page = to;
	let (root, pages) = (menu.root, menu.pages);
	let ui = &mut app.ui;
	ui.toggle_class(root, "back", to == 1);
	ui.toggle_class(root, "paged", true);
	for (i, p) in pages.into_iter().enumerate() {
		if usize::from(to) == i + 1 {
			ui.remove_attr(p, "hidden");
		} else {
			ui.set_attr(p, "hidden", true);
		}
	}
	fit(ui, root);
}
