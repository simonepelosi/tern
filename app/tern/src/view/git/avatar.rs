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

use std::{cell::RefCell, collections::VecDeque, rc::Rc};

use stencil_git::{forge, repos::Repos};
use stencil_hash::HashMap;
use stencil_ui::{
	Document, ImageKey, NodeId, PaintCx, Painted, Props, RetainedComponent,
	gfx::{self, ImageData, ImageFormat},
};

use crate::view::Tern;

/// Most author avatar textures kept uploaded on `body` at once per window.
const MAX_AVATARS: usize = 256;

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
	/// Recency queue of email keys for bounded eviction.
	order:  VecDeque<String>,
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
		repos.avatar(self.host, email, self.github.clone());
	}

	/// Uploads `data` under lowercase `email` on `body`, evicting the oldest
	/// entries past [`MAX_AVATARS`].
	fn insert_image(&mut self, ui: &mut Document, body: NodeId, key: String, data: ImageData) {
		let old = self.images.borrow().get(&key).copied();
		let image = match old {
			Some(old) => ui.replace_image_for(body, old, data),
			None => ui.add_image_for(body, data),
		};
		if old.is_some() {
			if let Some(pos) = self.order.iter().position(|k| k == &key) {
				self.order.remove(pos);
			}
		}
		self.order.push_back(key.clone());
		self.images.borrow_mut().insert(key, image);
		while self.images.borrow().len() > MAX_AVATARS {
			let Some(oldest) = self.order.pop_front() else {
				break;
			};
			let evicted = self.images.borrow_mut().remove(&oldest);
			if let Some(evicted) = evicted {
				ui.release_image_for(body, evicted);
			}
		}
	}

	/// Releases every uploaded author avatar (memory pressure).
	pub fn clear(&mut self, ui: &mut Document) {
		if self.images.borrow().is_empty() {
			return;
		}
		let body = ui.body();
		let keys: Vec<ImageKey> = self.images.borrow_mut().drain().map(|(_, k)| k).collect();
		self.order.clear();
		for key in keys {
			ui.release_image_for(body, key);
		}
		self.rev += 1;
		ui.provide(body, AvatarRevision(self.rev));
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
			self.insert_image(ui, body, key, data);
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
	pub name:   String,
	/// Author email (used for lookup and tooltip).
	#[prop(into)]
	pub email:  String,
	/// Extra CSS classes (e.g. `"sm"`, `"lg"`, `"kg-av l1"`).
	#[prop(into)]
	pub class:  String,
	/// Shared uploaded-avatar image map.
	pub images: Images,
}

/// Live state for a mounted [`AuthorAvatar`].
pub struct AuthorAvatarState {
	email_key: Rc<RefCell<String>>,
	images:    Images,
	class:     String,
}

fn kit_avatar(props: &AuthorAvatar) -> stencil_kit::Avatar {
	stencil_kit::Avatar::new(stencil_kit::initials(&props.name))
		.kind(stencil_kit::AvatarKind::Disc)
		.class(format!("av-img {}", props.class))
		.title(format!("{} <{}>", props.name, props.email))
}

impl RetainedComponent for AuthorAvatar {
	type Action = std::convert::Infallible;
	type Props<'a> = Self;
	type State = AuthorAvatarState;

	fn mount(doc: &mut Document, parent: NodeId, props: Self) -> (NodeId, AuthorAvatarState) {
		let email_key = Rc::new(RefCell::new(props.email.trim().to_lowercase()));
		let root = doc.mount_component::<stencil_kit::Avatar>(parent, kit_avatar(&props));
		doc.set_painted(root, Disc {
			images: Rc::clone(&props.images),
			email:  Rc::clone(&email_key),
		});
		let state = AuthorAvatarState { email_key, images: props.images, class: props.class };
		(root, state)
	}

	fn patch(doc: &mut Document, root: NodeId, state: &mut AuthorAvatarState, props: Self) {
		if state.class != props.class {
			for token in state.class.split_whitespace() {
				doc.remove_class(root, token);
			}
			state.class = props.class.clone();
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
	use super::*;

	fn sample_image() -> ImageData {
		ImageData {
			width:  1,
			height: 1,
			format: ImageFormat::Rgba8Premul,
			bytes:  vec![255, 255, 255, 255],
		}
	}

	#[test]
	fn avatars_evict_oldest_past_cap_and_clear_releases_images() {
		let mut ui = Document::new();
		let body = ui.body();
		let mut avatars = Avatars::default();
		avatars.insert_image(&mut ui, body, "a0@example.com".into(), sample_image());
		let first = *avatars.images.borrow().get("a0@example.com").unwrap();

		for i in 1..=(MAX_AVATARS + 5) {
			avatars.insert_image(&mut ui, body, format!("a{i}@example.com"), sample_image());
		}
		assert_eq!(avatars.images.borrow().len(), MAX_AVATARS);
		assert!(!avatars.images.borrow().contains_key("a0@example.com"));
		assert!(
			!ui.release_image_for(body, first),
			"evicted avatar texture was already released from UI"
		);

		let latest_key = format!("a{}@example.com", MAX_AVATARS + 5);
		let latest = *avatars.images.borrow().get(&latest_key).unwrap();

		avatars.clear(&mut ui);
		assert!(avatars.images.borrow().is_empty());
		assert!(
			!ui.release_image_for(body, latest),
			"clear released remaining avatar textures from UI"
		);
	}
}
