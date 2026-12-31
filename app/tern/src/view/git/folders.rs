//! The phone's folder picker sheet (git-repo-11): where a Clone puts the
//! repository, chosen instead of typed.
//!
//! It opens on the folder the form names, on the form's host: this
//! machine's folders list at once, a remote host's through its daemon as
//! they arrive ([`poll`]). The folder's path heads the page over Enclosing
//! folder and its folders (repositories marked with a branch); a tap goes
//! into one, and the white Clone here at its foot hands the folder back to
//! the form. Cancel leaves the form as it was.

use std::{path::Path, rc::Rc};

use stencil_i18n::tr;
use stencil_ui::{NodeId, ui};
use tern_icons::Icon;

use super::pathpick::{self, Entry, Kind};
use crate::{
	browse::Source,
	daemon::client::{Depth, Listing},
	view::{
		Tern,
		phone_sheet::{self, Dismiss, Spec},
		touch::{self, Haptic},
	},
};

/// Action emitted when tapping a folder row inside the sheet.
#[derive(Clone)]
struct GoFolder(String);

/// What the folder picker hands the chosen folder (typed form, ending in
/// `/`) to.
pub type OnPick = Rc<dyn Fn(&mut Tern, String)>;

/// The open folder picker.
pub struct Folders {
	/// The folder shown, as typed (`~/work/`, ending in `/`).
	dir:     String,
	/// Where it lists.
	source:  Source,
	/// The sheet's page.
	page:    NodeId,
	/// A remote listing still arriving.
	pending: Option<Listing>,
	/// Takes the chosen folder.
	pick:    OnPick,
}

/// Opens the picker on `dir` (typed form; `~/` when empty) of `source`;
/// Clone here hands the folder shown to `pick`.
pub fn open(app: &mut Tern, source: Source, dir: &str, pick: impl Fn(&mut Tern, String) + 'static) {
	let pick: OnPick = Rc::new(pick);
	let dir = folder_of(dir);
	let spec = Spec::new(tr!("git.folders.clone_into"))
		.skins(super::PHONE_SKINS)
		.sub(dir.clone())
		.dismiss(Dismiss::Cancel)
		.large_only()
		.class("gp-folders")
		.on_close(|app: &mut Tern| app.git.folders = None);
	phone_sheet::open(app, spec, move |app, parts| {
		app.ui.on_action::<GoFolder>(parts.page, |doc, act| {
			let dir = act.0.clone();
			crate::view::defer(doc, move |app| go(app, dir));
			true
		});
		app.git.folders = Some(Folders { dir, source, page: parts.page, pending: None, pick });
		phone_sheet::primary(&mut app.ui, parts.foot, &tr!("git.folders.clone_here"), |doc| {
			crate::view::defer(doc, choose);
		});
		fill(app);
	});
}

/// `text` as a folder: ending in `/`, `~/` when empty.
fn folder_of(text: &str) -> String {
	match text.trim() {
		"" | "~" => String::from("~/"),
		t if t.ends_with('/') => t.to_owned(),
		t => format!("{t}/"),
	}
}

/// Lists the folder shown: at once on this machine, else asks its host
/// (the rows come with [`poll`]).
fn fill(app: &mut Tern) {
	let Some(f) = app.git.folders.as_mut() else {
		return;
	};
	if let Source::Remote(client) = &f.source {
		let path = pathpick::expand(&f.dir, Some(Path::new("~")));
		let depth = Depth::Children { hidden: false };
		f.pending = Some(client.list_dir(&path.to_string_lossy(), depth, true));
		render(app, None, None);
		return;
	}
	f.pending = None;
	let home = Some(crate::session::home_dir());
	let path = pathpick::expand(&f.dir, home.as_deref());
	let entries = pathpick::list(&path, "", Kind::Dir);
	let missing = (!path.is_dir()).then(|| tr!("git.folders.value_does_not_exist", value = &f.dir));
	render(app, Some(entries), missing);
}

/// Shows a remote listing once it is complete.
pub fn poll(app: &mut Tern) {
	let Some(f) = app.git.folders.as_mut() else {
		return;
	};
	let Some(listing) = &f.pending else {
		return;
	};
	let (mut listed, done) = listing.drain();
	if !done {
		return;
	}
	let error = listing.error();
	f.pending = None;
	listed.retain(|e| e.dir && !e.name().starts_with('.'));
	let mut entries: Vec<Entry> = listed
		.iter()
		.map(|e| Entry { name: e.name().to_owned(), dir: true, repo: false, meta: None })
		.collect();
	entries.sort_by_key(|e| e.name.to_lowercase());
	render(app, Some(entries), error);
	app.render();
}

/// Fills the page: the folder over Enclosing folder and `entries` (`None`:
/// still listing; `note`: why it could not list).
fn render(app: &mut Tern, entries: Option<Vec<Entry>>, note: Option<String>) {
	let Some(f) = app.git.folders.as_ref() else {
		return;
	};
	let (page, dir) = (f.page, f.dir.clone());
	let up = parent(&dir);
	let empty = match &entries {
		None => Some(tr!("git.folders.listing").into_owned()),
		Some(list) if list.is_empty() => {
			Some(note.unwrap_or_else(|| tr!("git.folders.no_folders_here").into_owned()))
		},
		Some(_) => None,
	};
	let rows = entries.unwrap_or_default().into_iter().map(|entry| {
		let into = format!("{dir}{}/", entry.name);
		let icon = if entry.repo {
			Icon::Branch
		} else {
			Icon::Folder
		};
		(entry.name, into, icon)
	});
	ui!(patch &mut app.ui, page =>
		<div>
			<div class="gp-fhere"><i:folder-open/><span>{dir.clone()}</span></div>
			<div class="ps-group" role="group" aria-label={tr!("git.folders.folders")}>
				if let Some(up) = up {
					<button class="ps-row" type="button" on:click={GoFolder(up)}>
						<i:arrow-up aria-hidden="true"/>
						<span class="ps-lbl">{tr!("git.folders.enclosing_folder")}</span>
					</button>
				}
				for (name, into, icon) in rows, key = into.clone() {
					<button class="ps-row" type="button" on:click={GoFolder(into)}>
						<i:{icon} aria-hidden="true"/>
						<span class="ps-lbl">{name}</span>
						<span class="ps-chev" aria-hidden="true"><i:chev-r/></span>
					</button>
				}
			</div>
			if let Some(text) = empty {
				<p class="gp-fnone">{text}</p>
			}
		</div>
	);
}

/// The folder holding `dir` (typed form), if it has one.
fn parent(dir: &str) -> Option<String> {
	let trimmed = dir.trim_end_matches('/');
	if trimmed.is_empty() {
		return None;
	}
	if trimmed == "~" {
		let home = crate::session::home_dir();
		return home.parent().map(|p| folder_of(&p.display().to_string()));
	}
	let at = trimmed.rfind('/')?;
	Some(folder_of(&trimmed[..=at]))
}

/// Shows folder `dir`.
fn go(app: &mut Tern, dir: String) {
	let Some(f) = app.git.folders.as_mut() else {
		return;
	};
	f.dir.clone_from(&dir);
	touch::haptic(app, Haptic::Selection);
	phone_sheet::retitle(app, tr!("git.folders.clone_into"), Some(dir));
	fill(app);
}

/// Clone here: hands the folder shown to the form and closes.
fn choose(app: &mut Tern) {
	let Some(f) = app.git.folders.take() else {
		return;
	};
	phone_sheet::close(app);
	touch::haptic(app, Haptic::Selection);
	(f.pick)(app, f.dir);
	app.render();
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn folders_end_in_a_slash_and_climb_to_their_parent() {
		assert_eq!(folder_of(""), "~/");
		assert_eq!(folder_of("~/work"), "~/work/");
		assert_eq!(parent("~/work/rust/").as_deref(), Some("~/work/"));
		assert_eq!(parent("/srv/").as_deref(), Some("/"));
		assert_eq!(parent("/"), None);
	}
}
