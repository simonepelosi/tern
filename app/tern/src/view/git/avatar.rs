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

/// Shared map of uploaded avatar textures and refcounted mounted disc emails,
/// so every [`AuthorAvatar`] automatically tracks visibility for
/// memory-pressure recovery without changing call sites.
#[derive(Default)]
struct Store {
	images:  HashMap<String, ImageKey>,
	mounted: HashMap<String, usize>,
}

/// Uploaded pictures by lowercase email, shared with the painters.
#[derive(Clone, Default)]
pub struct Images(Rc<RefCell<Store>>);

impl Images {
	/// Whether an uploaded texture is currently cached for lowercase `email`.
	pub fn contains(&self, email: &str) -> bool {
		self.0.borrow().images.contains_key(email)
	}

	fn inc_mounted(&self, key: &str) {
		if !key.is_empty() {
			*self
				.0
				.borrow_mut()
				.mounted
				.entry(key.to_owned())
				.or_insert(0) += 1;
		}
	}

	fn dec_mounted(&self, key: &str) {
		if key.is_empty() {
			return;
		}
		let mut store = self.0.borrow_mut();
		if let Some(count) = store.mounted.get_mut(key) {
			if *count <= 1 {
				store.mounted.remove(key);
			} else {
				*count -= 1;
			}
		}
	}
}

/// Revision counter provided on the document body whenever new avatar pictures
/// arrive, so live [`AuthorAvatar`] components repaint.
#[derive(Clone, Copy, PartialEq, Eq)]
struct AvatarRevision(u64);

/// The avatar registry.
#[derive(Default)]
pub struct Avatars {
	/// Uploaded pictures and mounted-disc tracking.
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
		self.images.clone()
	}

	/// Requests an avatar fetch for `email` on the followed repository's host.
	pub fn request(&self, repos: &Repos, email: &str) {
		let trimmed = email.trim();
		if trimmed.is_empty() {
			return;
		}
		let store = self.images.0.borrow();
		if store.images.contains_key(trimmed) || store.images.contains_key(&trimmed.to_lowercase()) {
			return;
		}
		repos.avatar(self.host, email, self.github.clone());
	}

	/// Uploads `data` under lowercase `email` on `body`, evicting the oldest
	/// entries past [`MAX_AVATARS`] and returning evicted email keys so the
	/// background cache can allow reloading them later.
	fn insert_image(
		&mut self,
		ui: &mut Document,
		body: NodeId,
		key: String,
		data: ImageData,
	) -> Vec<String> {
		let old = self.images.0.borrow().images.get(&key).copied();
		let image = match old {
			Some(old) => ui.replace_image_for(body, old, data),
			None => ui.add_image_for(body, data),
		};
		if old.is_some()
			&& let Some(pos) = self.order.iter().position(|k| k == &key)
		{
			self.order.remove(pos);
		}
		self.order.push_back(key.clone());
		self.images.0.borrow_mut().images.insert(key, image);
		let mut evicted_keys = Vec::new();
		while self.images.0.borrow().images.len() > MAX_AVATARS {
			let Some(oldest) = self.order.pop_front() else {
				break;
			};
			if let Some(evicted) = self.images.0.borrow_mut().images.remove(&oldest) {
				ui.release_image_for(body, evicted);
				evicted_keys.push(oldest);
			}
		}
		evicted_keys
	}

	/// Releases every uploaded author avatar (memory pressure), forgets prior
	/// fetcher deduplication, and re-requests avatars still mounted on screen.
	pub fn clear(&mut self, ui: &mut Document, repos: &Repos) {
		repos.forget_avatars();
		if !self.images.0.borrow().images.is_empty() {
			let body = ui.body();
			let keys: Vec<ImageKey> = self
				.images
				.0
				.borrow_mut()
				.images
				.drain()
				.map(|(_, k)| k)
				.collect();
			self.order.clear();
			for key in keys {
				ui.release_image_for(body, key);
			}
			self.rev += 1;
			ui.provide(body, AvatarRevision(self.rev));
		}
		let visible: Vec<String> = self.images.0.borrow().mounted.keys().cloned().collect();
		for email in visible {
			self.request(repos, &email);
		}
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
			for evicted in self.insert_image(ui, body, key, data) {
				repos.forget_avatar(self.host, &evicted);
			}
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
		let key = props.email.trim().to_lowercase();
		props.images.inc_mounted(&key);
		let email_key = Rc::new(RefCell::new(key));
		let class = avatar_class(&props);
		let root = doc.mount_component::<stencil_kit::Avatar>(parent, kit_avatar(&props));
		doc.set_painted(root, Disc { images: props.images.clone(), email: Rc::clone(&email_key) });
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
		let next = props.email.trim().to_lowercase();
		let prev = state.email_key.borrow().clone();
		if prev != next {
			state.images.dec_mounted(&prev);
			props.images.inc_mounted(&next);
			*state.email_key.borrow_mut() = next;
		}
		state.images = props.images.clone();
		doc.patch_component::<stencil_kit::Avatar>(root, kit_avatar(&props));
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut AuthorAvatarState) {
		let _ = doc.use_context::<AvatarRevision>(root);
		let has_img = state
			.images
			.0
			.borrow()
			.images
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

impl Drop for Disc {
	fn drop(&mut self) {
		self.images.dec_mounted(self.email.borrow().as_str());
	}
}

impl Painted for Disc {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let Some(key) = self
			.images
			.0
			.borrow()
			.images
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
		let first = *avatars
			.images
			.0
			.borrow()
			.images
			.get("a0@example.com")
			.unwrap();

		for i in 1..=(MAX_AVATARS + 5) {
			avatars.insert_image(&mut ui, body, format!("a{i}@example.com"), sample_image());
		}
		assert_eq!(avatars.images.0.borrow().images.len(), MAX_AVATARS);
		assert!(
			!avatars
				.images
				.0
				.borrow()
				.images
				.contains_key("a0@example.com")
		);
		assert!(
			!ui.release_image_for(body, first),
			"evicted avatar texture was already released from UI"
		);

		let latest_key = format!("a{}@example.com", MAX_AVATARS + 5);
		let latest = *avatars.images.0.borrow().images.get(&latest_key).unwrap();

		let repos = Repos::new(
			&stencil_git::settings::GitSettings::default(),
			stencil_thread::Later::default(),
		);
		avatars.clear(&mut ui, &repos);
		assert!(avatars.images.0.borrow().images.is_empty());
		assert!(
			!ui.release_image_for(body, latest),
			"clear released remaining avatar textures from UI"
		);
	}

	/// Evicted avatars and avatars cleared under memory pressure forget their
	/// prior deduplication in the background fetcher and reload from the disk
	/// cache on re-request (with mounted discs re-requested automatically on
	/// memory-pressure clear).
	#[cfg(desktop)]
	#[test]
	fn evicted_and_cleared_avatars_reload_from_background_cache() {
		use sha2::Digest as _;

		let dir = tempfile::tempdir().expect("tempdir");
		let cache = dir.path().join("avatars-v1");
		std::fs::create_dir_all(&cache).expect("cache dir");
		let rgba =
			vec![255u8; (stencil_git::avatars::SIZE * stencil_git::avatars::SIZE * 4) as usize];
		let email = "a0@example.com";
		let mut hasher = sha2::Sha256::new();
		hasher.update(email.as_bytes());
		let hash: String = hasher
			.finalize()
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect();
		std::fs::write(cache.join(format!("{hash}.rgba")), &rgba).expect("write cached rgba");

		let mut repos = Repos::new(
			&stencil_git::settings::GitSettings::default(),
			stencil_thread::Later::default(),
		);
		let (wake_tx, wake_rx) = flume::unbounded();
		repos.set_wake(stencil_thread::Wake::Channel(wake_tx));
		repos.run_here(Some(dir.path().to_path_buf()), || None);

		let mut ui = Document::new();
		let body = ui.body();
		let mut avatars = Avatars::default();
		// Mount a live disc for a0@example.com so memory-pressure clear knows it
		// is visible.
		ui.mount_component::<AuthorAvatar>(
			body,
			AuthorAvatar::default()
				.name("Alice")
				.email(email)
				.class("sm")
				.images(avatars.images()),
		);

		// 1. Initial fetch loads from disk cache.
		avatars.request(&repos, email);
		wake_rx
			.recv_timeout(std::time::Duration::from_secs(5))
			.expect("initial avatar arrival");
		assert!(avatars.poll(&mut ui, &repos));
		assert!(avatars.images.0.borrow().images.contains_key(email));

		// 2. Evicting past MAX_AVATARS forgets a0 in the background fetcher so
		//    returning to it reloads the picture.
		for i in 1..=(MAX_AVATARS + 2) {
			let evicted =
				avatars.insert_image(&mut ui, body, format!("a{i}@example.com"), sample_image());
			for old in evicted {
				repos.forget_avatar(avatars.host, &old);
			}
		}
		assert!(!avatars.images.0.borrow().images.contains_key(email), "a0 evicted past cap");
		avatars.request(&repos, email);
		wake_rx
			.recv_timeout(std::time::Duration::from_secs(5))
			.expect("evicted avatar reloads from disk cache");
		assert!(avatars.poll(&mut ui, &repos));
		assert!(avatars.images.0.borrow().images.contains_key(email), "evicted avatar recovered");

		// 3. Memory-pressure clear releases textures, forgets all, and
		//    automatically re-requests mounted discs.
		avatars.clear(&mut ui, &repos);
		assert!(avatars.images.0.borrow().images.is_empty());
		wake_rx
			.recv_timeout(std::time::Duration::from_secs(5))
			.expect("mounted avatar re-requested after clear");
		assert!(avatars.poll(&mut ui, &repos));
		assert!(
			avatars.images.0.borrow().images.contains_key(email),
			"mounted on-screen avatar recovered after memory pressure"
		);
	}
}
