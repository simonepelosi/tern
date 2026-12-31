//! Author avatars.
//!
//! An initials disc on a per-person gradient (the kit's
//! presence avatars), replaced by the fetched Gravatar / GitHub picture
//! once the followed repository's host resolved it
//! ([`stencil_git::repos::Repos::avatar`]: in process here, by the host's
//! daemon elsewhere).
//!
//! Every mounted disc renders as a [`AuthorAvatar`] component and subscribes
//! to [`AvatarRevision`] on the document body; when a picture arrives it is
//! uploaded via [`Document::add_image_for`] (owned by `body`) and every live
//! disc repaints with it.

use std::{cell::RefCell, rc::Rc};

use stencil_git::{forge, repos::Repos};
use stencil_hash::HashMap;
use stencil_ui::{
	Document, ImageKey, NodeId, PaintCx, Painted, Props, RetainedComponent,
	gfx::{self, ImageData, ImageFormat},
};

use crate::view::Tern;

/// Uploaded pictures by lowercase email, shared with the painters.
pub type Images = Rc<RefCell<HashMap<String, ImageKey>>>;

/// Revision counter provided on the document body whenever new avatar pictures
/// arrive, so live [`AuthorAvatar`] components repaint.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AvatarRevision(u64);

/// The avatar registry.
#[derive(Default)]
pub struct Avatars {
	/// Uploaded pictures.
	images: Images,
	/// Bumped whenever a picture finishes uploading.
	rev:    u64,
	/// The followed repository's host, which fetches the pictures.
	host:   u8,
	/// The followed repository's GitHub `(owner, repo)`, for the API
	/// fallback.
	github: Option<(String, String)>,
}

impl Avatars {
	/// Shared map of uploaded avatar images.
	pub fn images(&self) -> Images {
		Rc::clone(&self.images)
	}

	/// Requests an avatar fetch for `email` on the followed repository's host.
	pub fn request(&self, repos: &Repos, email: &str) {
		let trimmed = email.trim();
		if trimmed.is_empty() {
			return;
		}
		let images = self.images.borrow();
		if images.contains_key(trimmed) || images.contains_key(&trimmed.to_lowercase()) {
			return;
		}
		repos.avatar(self.host, email, self.github.clone());
	}

	/// Uploads pictures that arrived from `repos`' hosts and notifies live
	/// discs; returns whether any arrived.
	pub fn poll(&mut self, ui: &mut Document, repos: &Repos) -> bool {
		let arrived = repos.avatars();
		if arrived.is_empty() {
			return false;
		}
		let body = ui.body();
		for (email, avatar) in &arrived {
			let key = email.trim().to_lowercase();
			let data = ImageData {
				width:  avatar.width,
				height: avatar.height,
				format: ImageFormat::Rgba8Premul,
				bytes:  avatar.pixels.iter().flat_map(|px| px.0).collect(),
			};
			let old = self.images.borrow().get(&key).copied();
			let image = match old {
				Some(old) => ui.replace_image_for(body, old, data),
				None => ui.add_image_for(body, data),
			};
			self.images.borrow_mut().insert(key, image);
		}
		self.rev += 1;
		ui.provide(body, AvatarRevision(self.rev));
		true
	}
}

/// Retained author avatar disc component.
#[derive(Clone, Props)]
pub struct AuthorAvatar {
	/// Author display name (used for initials and tooltip).
	#[prop(into)]
	pub name:       String,
	/// Author email (used for lookup and tooltip).
	#[prop(into)]
	pub email:      String,
	/// Extra CSS classes (e.g. `"sm"`, `"lg"`, `"kg-av l1"`).
	#[prop(into)]
	pub class:      String,
	/// Shared uploaded-avatar image map.
	pub images:     Images,
	/// Co-author display names shown alongside the primary author in the
	/// avatar tooltip.
	pub co_authors: Vec<String>,
}

/// Live state for a mounted [`AuthorAvatar`].
pub struct AuthorAvatarState {
	email_key: Rc<RefCell<String>>,
	images:    Images,
	class:     String,
}

/// Formats an avatar tooltip combining the primary author with any co-authors.
pub fn avatar_tooltip(name: &str, email: &str, co_authors: &[String]) -> String {
	let primary = if email.trim().is_empty() {
		name.to_owned()
	} else {
		format!("{name} <{email}>")
	};
	if co_authors.is_empty() {
		primary
	} else {
		format!("{primary}, {}", co_authors.join(", "))
	}
}

fn avatar_class(props: &AuthorAvatar) -> String {
	format!("av-img {}", props.class)
}

fn kit_avatar(props: &AuthorAvatar) -> stencil_kit::Avatar {
	stencil_kit::Avatar::new(stencil_kit::initials(&props.name))
		.kind(stencil_kit::AvatarKind::Disc)
		.class(avatar_class(props))
		.title(avatar_tooltip(&props.name, &props.email, &props.co_authors))
}

impl RetainedComponent for AuthorAvatar {
	type Action = std::convert::Infallible;
	type Props<'a> = Self;
	type State = AuthorAvatarState;

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, AuthorAvatarState) {
		let email_key = Rc::new(RefCell::new(props.email.trim().to_lowercase()));
		let class = avatar_class(&props);
		let root = doc.mount_component::<stencil_kit::Avatar>(parent, kit_avatar(&props));
		doc.set_painted(root, Disc {
			images: Rc::clone(&props.images),
			email:  Rc::clone(&email_key),
		});
		let state = AuthorAvatarState { email_key, images: props.images, class };
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut AuthorAvatarState, props: Self) {
		let next_class = avatar_class(&props);
		if state.class != next_class {
			for token in state.class.split_whitespace() {
				doc.remove_class(root, token);
			}
			state.class = next_class;
		}
		*state.email_key.borrow_mut() = props.email.trim().to_lowercase();
		state.images = props.images.clone();
		doc.patch_component::<stencil_kit::Avatar>(root, kit_avatar(&props));
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut AuthorAvatarState) {
		let _ = doc.use_context::<AvatarRevision>(root);
		let has_img = state
			.images
			.borrow()
			.contains_key(state.email_key.borrow().as_str());
		doc.toggle_class(root, "has-img", has_img);
		doc.mark_paint(root);
	}
}

/// Mounts an avatar disc for `name` <`email`> under `parent` with `class`
/// (sizes come from CSS: `.av-img` plus e.g. `.sm`).
pub fn mount(app: &mut Tern, parent: NodeId, name: &str, email: &str, class: &str) -> NodeId {
	app.git.avatars.request(&app.session.repos, email);
	let images = app.git.avatars.images();
	app.ui.mount_component::<AuthorAvatar>(
		parent,
		AuthorAvatar::default()
			.name(name)
			.email(email)
			.class(class)
			.images(images),
	)
}

/// One disc's picture, once uploaded.
struct Disc {
	images: Images,
	email:  Rc<RefCell<String>>,
}

impl Painted for Disc {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(key) = self
			.images
			.borrow()
			.get(self.email.borrow().as_str())
			.copied()
		else {
			return;
		};
		let Some(image) = cx.image(key) else {
			return;
		};
		let size = cx.content.raw().w.min(cx.content.raw().h);
		let rect = gfx::Rect::from_origin_size(cx.content.raw().origin(), gfx::Size::new(size, size));
		cx.scene
			.image(rect, gfx::Radii::all(size / 2.0), image, 1.0, gfx::Sampling::Linear);
	}
}

/// Points the pictures at the host of the repository the Files tabs follow
/// ([`super::focused_root`]: the focused git block's), and the GitHub
/// fallback at its github.com remote.
pub fn sync(app: &mut Tern) {
	let body = app.ui.body();
	app.ui.provide(body, AvatarRevision(app.git.avatars.rev));
	let root = super::focused_root(app);
	if let Some(root) = &root {
		app.git.avatars.host = root.host;
	}
	let github = root
		.and_then(|root| app.session.repos.get(&root))
		.and_then(|r| {
			r.snap
				.remotes
				.iter()
				.find(|remote| remote.name == "origin")
				.or_else(|| r.snap.remotes.first())
				.and_then(|remote| forge::github_repo(&remote.url))
		});
	app.git.avatars.github = github;
}

#[cfg(test)]
mod tests {
	use super::avatar_tooltip;

	#[test]
	fn tooltip_includes_co_authors_after_primary() {
		assert_eq!(avatar_tooltip("Ada", "ada@example.com", &[]), "Ada <ada@example.com>");
		assert_eq!(
			avatar_tooltip("Ada", "ada@example.com", &[
				String::from("Grace Hopper"),
				String::from("Linus")
			]),
			"Ada <ada@example.com>, Grace Hopper, Linus"
		);
	}
}
