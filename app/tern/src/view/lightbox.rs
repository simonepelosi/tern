//! The image lightbox: a click on an image in a program's surface shows it
//! large over the dimmed window.
//!
//! Images come from omp's attachments and tools' screenshots
//! (`tern_surface::Output::Zoom`), from figures' drawings and Markdown
//! images in its replies (`Output::Figure`, `Output::Diagram`,
//! `Output::Image`) and in notebooks (`super::notebook::output::Images::wire`),
//! and from the Expand button of (or a double-click on) a surface `media`
//! node's picture (`super::surface_media`).
//!
//! The image is the editor's [`ImageView`], hosted under [`BLOCK`]: it
//! opens fitted, pinches or takes the mouse wheel to zoom about the pointer,
//! two-finger scrolls or drags to pan (a drag with a fling), double-clicks
//! or smart-magnifies between fit and 100%, and takes the view's keys
//! (⌘+ / ⌘− / ⌘0, `f`, `i`, ⌘C). The images
//! beside the clicked one (a message's attachment row) come along: ←/→
//! and the side buttons step through them, the bar counting `2 / 3`. The
//! bar names the image and carries the zoom menu, Copy Image, Open (when
//! the program named the image's file or page) and Close. Esc, Close, a
//! press anywhere off the image (the margin, beside a fitted image) or
//! pulling an image that is not zoomed in up or down (dragged, or two
//! fingers on the trackpad: [`pull`]) closes it. Right-click: Copy image,
//! Copy color, Fit, Actual size, Open. The overlay is always dark (its own
//! `data-theme`), as photo viewers are.
//!
//! On the phone the lightbox is a full-screen viewer with the chat's way
//! back, a figure's Diagram | Source switch and a glass bar of Fit, 100%,
//! Copy and Share… ([`phone`]); there it also shows a 3D model fence large
//! ([`open_model`], `Output::Model`: a tap on the figure), turning it in a
//! [`MediaView`]'s model view hosted under [`MODEL`].
//!
//! DOM: `.tn-lb[role=dialog]` > `.tn-lb-bar` (`.tn-lb-name`, `.tn-lb-count`,
//! the view's tools, Copy Image, Open, Close), `.tn-lb-frame` (the view, or
//! `.tn-lb-err` when it cannot decode), `.tn-lb-nav.prev` / `.next`.

use std::{rc::Rc, sync::Arc};

use stencil_editor::{
	EditorAction, EditorPolicy, Handoff, ImageHandle, ImageView, Media, MediaHandle, MediaView,
	VideoFocus, VideoHandle, VideoView, Zoom,
	media::{copy_color, copy_image},
};
use stencil_i18n::tr;
use stencil_kit::{MenuItem, Popover, PopoverDismiss, PopoverFocus, PopoverHandle};
use stencil_markdown_view::MarkdownView;
use stencil_ui::{Document, Key, NodeId, ui};
use tern_icons::Icon;

use super::{Tern, file};

mod phone;
mod pull;

/// Events are routed through the owning dialog, never to its replacement.
#[derive(Clone, Copy)]
enum Action {
	Close,
	Step(bool),
	Copy,
	Open,
}

#[derive(PartialEq)]
struct Caption {
	name:  String,
	count: String,
	link:  bool,
}

/// One image the lightbox steps through.
#[derive(Clone)]
pub struct Shot {
	/// Its bytes.
	pub bytes:  Arc<[u8]>,
	/// What the program calls it (may be empty).
	pub name:   String,
	/// Its file or page, which Open hands to the system.
	pub href:   Option<String>,
	/// The fence it was drawn from (a figure's), which the phone's Source
	/// shows.
	pub source: Option<Fence>,
}

/// A figure's fence: its language and source.
#[derive(Clone, Debug)]
pub struct Fence {
	/// The fence's language, lowercased (`mermaid`, `svg`, `obj`).
	pub lang: String,
	/// Its source.
	pub text: String,
}

/// The open lightbox, if any.
#[derive(Default)]
pub struct Lightbox {
	/// The overlay.
	open:  Option<Gallery>,
	/// How many times the phone's 3D viewer opened (its hint shows the
	/// first few).
	hints: u8,
}

/// The gallery data and renderer endpoints shared by both presentations.
struct Gallery {
	layer: PopoverHandle,
	/// The dialog owns focus, pull gestures and the current renderer.
	root:  NodeId,
	/// The editor mounts each fresh renderer into these two slots.
	frame: NodeId,
	tools: NodeId,
	/// The phone's 3D viewer's model view.
	model: Option<MediaHandle>,
	/// The model's fence.
	fence: Option<Fence>,
	/// The phone's chrome.
	phone: Option<phone::Viewer>,
	/// The images (none for a model or a video).
	shots: Vec<Shot>,
	/// The one shown.
	at:    usize,
	/// The video shown ([`open_video`]) and the player it came from, which
	/// gets it back on close.
	video: Option<(VideoHandle, VideoHandle)>,
}

impl Gallery {
	fn image(&self, ui: &Document) -> Option<ImageHandle> {
		ui.state::<ImageHandle>(self.root).copied()
	}
}

fn actions(ui: &mut Document, root: NodeId) {
	ui.set_focus_boundary(root, true);
	ui.on_action::<Action>(root, move |doc, action| {
		let action = *action;
		super::defer(doc, move |app| {
			let Some(lb) = app.lightbox.open.as_ref().filter(|lb| lb.root == root) else {
				return;
			};
			match action {
				Action::Close => {
					close(app);
				},
				Action::Step(forward) => step(app, forward),
				Action::Copy => {
					if let Some(view) = lb.image(&app.ui) {
						copy_image(&mut app.ui, view.root());
					}
				},
				Action::Open => open_outside(app),
			}
		});
		true
	});
}

/// Whether the lightbox shows.
pub const fn is_open(app: &Tern) -> bool {
	app.lightbox.open.is_some()
}

/// Shows `shots[at]` over the window, replacing any lightbox.
pub fn open(app: &mut Tern, shots: Vec<Shot>, at: usize) {
	open_on(app, shots, at, false);
}

/// Shows `shots[at]`, on the phone on its Source when `source` (a diagram
/// that does not draw).
fn open_on(app: &mut Tern, shots: Vec<Shot>, at: usize, source: bool) {
	if shots.is_empty() {
		return;
	}
	close(app);
	super::menus::close(app);
	let at = at.min(shots.len() - 1);
	let gallery = shots.len() > 1;
	let on_phone = super::phone::on(app);
	let ui = &mut app.ui;
	let layer = layer(ui);
	let (root, frame, tools, phone) = if on_phone {
		let (root, frame, tools, viewer) = phone::mount(ui, layer.root, false, false);
		(root, frame, tools, Some(viewer))
	} else {
		let (root, frame, tools) = desktop(ui, layer.root);
		(root, frame, tools, None)
	};
	actions(ui, root);
	pull::wire(ui, root, frame);
	ui.toggle_class(root, "gallery", gallery);
	if gallery {
		ui.provide(root, stencil_code::CodePolicy {
			keeps: Some(Rc::new(|_, _, press| {
				let mods = press.mods;
				!mods.primary
					&& !mods.secondary
					&& !mods.alt
					&& matches!(press.latin_key(), Key::Left | Key::Right)
			})),
			..stencil_code::CodePolicy::default()
		});
	}
	app.lightbox.open = Some(Gallery {
		layer,
		root,
		frame,
		tools,
		phone,
		shots,
		at,
		model: None,
		fence: None,
		video: None,
	});
	show(app, at);
	if source {
		phone::set_source(app, true, false);
	}
	app.render();
}

/// The modal layer a lightbox lives in, closing it when dismissed.
fn layer(ui: &mut Document) -> PopoverHandle {
	let layer = Popover::new()
		.dismiss(PopoverDismiss::Modal)
		.focus(PopoverFocus::Restore)
		.open_window_with(ui, |doc| {
			super::defer(doc, |app| {
				close(app);
			});
		});
	ui.add_class(layer.root, "tn-lb-host");
	if let Some(backdrop) = ui.parent(layer.root) {
		ui.add_class(backdrop, "tn-lb-layer");
	}
	layer
}

/// The desktop's overlay: the bar over the frame, the side buttons.
fn desktop(ui: &mut Document, host: NodeId) -> (NodeId, NodeId, NodeId) {
	let mut name = NodeId::default();
	let mut count = NodeId::default();
	let mut tools = NodeId::default();
	let mut open = NodeId::default();
	let mut frame = NodeId::default();
	let root = ui!(retain ui, host =>
		<div class="tn-lb" data-theme="dark" role="dialog" aria-label={tr!("stage.lightbox.image")} tabindex="-1"
			on:keydown={|doc, ev| key(doc, ev)}
			on:pointerdown={|doc, ev| backdrop(doc, ev)}>
			<div class="tn-lb-bar" on:pointerdown={|doc, ev| bar_press(doc, ev)}>
				<span ref={&mut name} class="tn-lb-name"/>
				<span ref={&mut count} class="tn-lb-count"/>
				<span ref={&mut tools} class="tn-lb-tools"/>
				<button class="icon-btn tn-lb-copy" title={tr!("stage.lightbox.copy_image")} aria-label={tr!("stage.lightbox.copy_image")}
					on:click={Action::Copy}><i:copy/></button>
				<button ref={&mut open} class="btn sm tn-lb-open" title={tr!("stage.lightbox.open_in_its_app")}
					on:click={Action::Open}><i:open/>{tr!("stage.lightbox.open")}</button>
				<button class="icon-btn tn-lb-close" title={tr!("stage.lightbox.close_esc")} aria-label={tr!("stage.lightbox.close")}
					on:click={Action::Close}><i:x/></button>
			</div>
			<div ref={&mut frame} class="tn-lb-frame"/>
			<button class="icon-btn tn-lb-nav prev" title={tr!("stage.lightbox.previous_image")} aria-label={tr!("stage.lightbox.previous_image_2")}
				on:pointerdown={|_, ev| ev.stop()}
				on:click={Action::Step(false)}><i:chev-r/></button>
			<button class="icon-btn tn-lb-nav next" title={tr!("stage.lightbox.next_image")} aria-label={tr!("stage.lightbox.next_image_2")}
				on:pointerdown={|_, ev| ev.stop()}
				on:click={Action::Step(true)}><i:chev-r/></button>
		</div>
	);
	ui.watch_context::<Caption>(name, |doc, node| {
		if let Some(caption) = doc.context::<Caption>(node) {
			let name = caption.name.clone();
			doc.set_text(node, &name);
		}
	});
	ui.watch_context::<Caption>(count, |doc, node| {
		if let Some(caption) = doc.context::<Caption>(node) {
			let count = caption.count.clone();
			doc.set_text(node, &count);
		}
	});
	ui.watch_context::<Caption>(open, |doc, node| {
		let link = doc.context::<Caption>(node).is_some_and(|c| c.link);
		doc.toggle_class(node, "off", !link);
	});
	(root, frame, tools)
}

/// Shows mermaid diagram `source` large (a figure's Open).
///
/// Drawn for the overlay's dark theme as a vector, so it pans and zooms sharp.
/// On the phone it is named by its kind and its source is a segment away; a
/// source mermaid cannot draw opens on that segment.
pub fn open_diagram(app: &mut Tern, source: &str) {
	let on_phone = super::phone::on(app);
	let fence = Fence { lang: String::from("mermaid"), text: source.to_owned() };
	match stencil_diagram_view::diagram_svg(source, stencil_kit::Theme::Dark) {
		Some(svg) => {
			let name = if on_phone {
				phone::diagram_title(source)
			} else {
				tr!("stage.lightbox.mermaid_diagram").into_owned()
			};
			let shot =
				Shot { bytes: Arc::from(svg.into_bytes()), name, href: None, source: Some(fence) };
			open(app, vec![shot], 0);
		},
		None if on_phone => {
			let name = phone::diagram_title(source);
			let shot = Shot { bytes: Arc::from(Vec::new()), name, href: None, source: Some(fence) };
			open_on(app, vec![shot], 0, true);
		},
		None => {},
	}
}

/// Wires `view`'s Copy buttons and mermaid figures to Tern.
///
/// Copy buttons go to the clipboard and its mermaid figures'
/// Open and drawings to [`open_diagram`], as program surfaces do: for
/// Tern's own markdown (Carly's answers, notebooks), whose buttons else
/// say "Copied" and copy nothing.
pub fn hooked(view: MarkdownView) -> MarkdownView {
	view
		.on_copy(|doc, text| doc.copy(text.to_owned()))
		.on_open(|doc, _, source, fig| {
			// After the click finishes bubbling, as surfaces' figures open
			// it (their asks run after the event).
			let source = source.to_owned();
			doc.after_for(fig, 0.0, move |doc| {
				super::defer(doc, move |app| open_diagram(app, &source));
			});
		})
}

/// Shows standalone SVG figure `svg`, drawn from fence `source`, large (a
/// click on a figure's drawing): a vector, so it pans and zooms sharp.
pub fn open_figure(app: &mut Tern, svg: String, source: String) {
	let name = if super::phone::on(app) {
		stencil_diagram_view::figure::label(&source)
			.unwrap_or_else(|| tr!("stage.lightbox.svg_figure").into_owned())
	} else {
		tr!("stage.lightbox.svg_figure").into_owned()
	};
	let fence = Fence { lang: String::from("svg"), text: source };
	let shot = Shot { bytes: Arc::from(svg.into_bytes()), name, href: None, source: Some(fence) };
	open(app, vec![shot], 0);
}

/// Shows 3D model fence `source` (in `lang`) in the phone's 3D viewer (a
/// tap on its figure).
///
/// Drag turns it, pinch zooms; Reset, Spin, Source and
/// Copy below ([`phone`]). Nothing off the phone, where the figure turns in
/// place.
pub fn open_model(app: &mut Tern, lang: &str, source: String) {
	if !super::phone::on(app) {
		return;
	}
	close(app);
	super::menus::close(app);
	let hint = app.lightbox.hints < phone::HINTS;
	app.lightbox.hints = app.lightbox.hints.saturating_add(1);
	let waker = file::editor_host::waker(app);
	let ui = &mut app.ui;
	let layer = layer(ui);
	let (root, frame, tools, viewer) = phone::mount(ui, layer.root, true, hint);
	actions(ui, root);
	let bytes: Arc<[u8]> = Arc::from(source.as_bytes());
	let mut view = MediaView::new(frame, tools);
	view.show(ui, Media::Model(&bytes), &format!("fence.{lang}"), &waker);
	if let Some(model) = view.model() {
		model.with(ui, |ui, model| model.focus(ui));
	}
	let model = MediaHandle::mount_view(ui, view);
	let model_root = model.root();
	let no_files = tr!("stage.lightbox.avatar_no_files").into_owned();
	ui.on_action::<EditorAction>(model_root, move |doc, action| match action {
		EditorAction::Asset(path) => {
			let path = path.clone();
			let msg = no_files.clone();
			model.with(doc, |doc, m| m.asset(doc, &path, Err(msg)));
			true
		},
		_ => false,
	});
	let title = phone::model_title(lang, &source);
	ui.set_attr(root, "aria-label", tr!("stage.lightbox.model_label", title = &title));
	ui.provide(root, Caption { name: title, count: String::new(), link: false });
	app.lightbox.open = Some(Gallery {
		layer,
		root,
		frame,
		tools,
		model: Some(model),
		fence: Some(Fence { lang: lang.to_owned(), text: source }),
		phone: Some(viewer),
		shots: Vec::new(),
		at: 0,
		video: None,
	});
	app.render();
}

/// Shows a video large over the window, going on from `from`.
///
/// A media slot's or file view's full-screen button (or `f` on its player)
/// opens it. Its player's own button (Exit full screen) and `f` close it
/// like Esc; closing hands where it got to back to `back`, the player it
/// came from.
pub fn open_video(app: &mut Tern, from: Handoff, name: String, back: VideoHandle) {
	close(app);
	super::menus::close(app);
	let headless = app.session.ephemeral();
	let waker = file::editor_host::waker(app);
	let ui = &mut app.ui;
	let layer = layer(ui);
	let (root, frame, tools) = desktop(ui, layer.root);
	actions(ui, root);
	ui.add_class(root, "video");
	ui.provide(root, EditorPolicy {
		video_focus: Some(VideoFocus {
			large:  true,
			toggle: Rc::new(|doc: &mut Document, node: NodeId| doc.emit(node, Action::Close)),
		}),
		..EditorPolicy::default()
	});
	let video = VideoHandle::mount(ui, frame, &waker);
	video.with(ui, |ui, v| {
		v.set_headless(headless);
		v.resume(ui, from);
		v.focus(ui);
	});
	ui.set_attr(root, "aria-label", name.clone());
	ui.provide(root, Caption { name, count: String::new(), link: false });
	app.lightbox.open = Some(Gallery {
		layer,
		root,
		frame,
		tools,
		model: None,
		fence: None,
		phone: None,
		shots: Vec::new(),
		at: 0,
		video: Some((video, back)),
	});
	app.render();
}

/// Shows image `at` in a fresh view (opening fitted).
fn show(app: &mut Tern, at: usize) {
	let waker = file::editor_host::waker(app);
	let Tern { ui, lightbox, .. } = app;
	let Some(lb) = lightbox.open.as_mut() else {
		return;
	};
	let Some(shot) = lb.shots.get(at) else {
		return;
	};
	lb.at = at;
	pull::reset(ui, lb.root);
	if let Some(view) = ui.take_state::<ImageHandle>(lb.root) {
		view.unmount(ui);
	} else {
		failure(ui, lb.frame, None);
	}
	let view = ImageHandle::mount(ui, lb.frame, lb.tools);
	let view_root = view.root();
	let policy_waker = waker.clone();
	ui.provide(view_root, EditorPolicy {
		waker: Some(Rc::new(move |_, _| policy_waker.clone())),
		..EditorPolicy::default()
	});
	ui.on_action::<EditorAction>(view_root, move |doc, action| match action {
		EditorAction::Menu { x, y, at: stencil_code::MenuContext::Image { pixel } } => {
			let (x, y, pixel) = (*x, *y, *pixel);
			super::defer(doc, move |app| {
				if app.lightbox.open.as_ref().and_then(|lb| lb.image(&app.ui)) == Some(view) {
					menu(app, x, y, pixel.is_some());
				}
			});
			true
		},
		EditorAction::CopyImage(data) => {
			let data = data.clone();
			super::defer(doc, move |app| app.system.set_clipboard(data));
			true
		},
		EditorAction::Feel(feel) => {
			let feel = *feel;
			super::defer(doc, move |app| file::code_host::feel(app, feel));
			true
		},
		_ => false,
	});
	let name = if shot.name.is_empty() {
		tr!("stage.lightbox.image")
	} else {
		std::borrow::Cow::Borrowed(shot.name.as_str())
	};
	view.with(ui, |ui, v| {
		v.set_wheel_zoom(true);
		v.load(ui, Arc::clone(&shot.bytes), &name, &waker);
		v.focus(ui);
	});
	ui.set_state(lb.root, view);
	ui.set_attr(
		lb.root,
		"aria-label",
		tr!("stage.lightbox.image_2", name = AsRef::<str>::as_ref(&name),),
	);
	let count = if lb.phone.is_none() && lb.shots.len() > 1 {
		format!("{} / {}", at + 1, lb.shots.len())
	} else {
		String::new()
	};
	ui.provide(lb.root, Caption { name: name.into_owned(), count, link: shot.href.is_some() });
	if lb.phone.is_some() {
		phone::shown(app);
	}
}

/// Steps to the next (`forward`) or previous image, wrapping around.
fn step(app: &mut Tern, forward: bool) {
	let Some(lb) = app.lightbox.open.as_ref() else {
		return;
	};
	let n = lb.shots.len();
	if n < 2 {
		return;
	}
	let at = if forward {
		(lb.at + 1) % n
	} else {
		(lb.at + n - 1) % n
	};
	show(app, at);
	app.render();
}

/// Hands the shown image's file or page to the system.
fn open_outside(app: &mut Tern) {
	let Some(href) = app
		.lightbox
		.open
		.as_ref()
		.and_then(|lb| lb.shots.get(lb.at))
		.and_then(|s| s.href.clone())
	else {
		return;
	};
	close(app);
	app.system.open_url(&href);
}

/// The gallery's CodePolicy reserves plain arrows for stepping; the layer owns
/// Esc.
fn key(doc: &mut Document, ev: &mut stencil_ui::Event) {
	let plain = !ev.mods.primary && !ev.mods.secondary && !ev.mods.alt;
	let forward = match ev.key {
		Some(Key::Left) if plain => false,
		Some(Key::Right) if plain => true,
		_ => return,
	};
	ev.prevent();
	ev.stop();
	doc.emit(ev.current, Action::Step(forward));
}

/// A press on the bar's own empty space closes the lightbox like the margin;
/// one on its name or buttons stays.
fn bar_press(doc: &mut Document, ev: &mut stencil_ui::Event) {
	if ev.target == ev.current {
		doc.emit(ev.current, Action::Close);
	}
	ev.stop();
}

/// A press anywhere that is not the image (the dimmed margin, the frame
/// around a fitted image, the stage beside it) closes the lightbox; the
/// bar, buttons and popovers stop their own presses or are not bare.
fn backdrop(doc: &mut Document, ev: &mut stencil_ui::Event) {
	let bare = ev.target == ev.current
		|| doc.has_class(ev.target, "tn-lb-frame")
		|| doc
			.state::<ImageHandle>(ev.current)
			.and_then(|v| v.get(doc))
			.is_some_and(|v| v.bare_at(doc, ev.target, ev.x, ev.y));
	if bare {
		ev.stop();
		doc.emit(ev.current, Action::Close);
	}
}

fn failure(ui: &mut Document, frame: NodeId, message: Option<(&str, &str)>) {
	ui!(patch ui, frame =>
		<div class="tn-lb-frame">
			if let Some((title, detail)) = message {
				<div class="tn-lb-err" role="status">
					<span class="tn-lb-err-t">{title}</span>
					<span class="tn-lb-err-s">{detail}</span>
				</div>
			}
		</div>
	);
}

/// Advances the view (decodes landing, camera motion); a view that cannot
/// show its image gives way to a card saying why. True while it needs
/// frames.
pub fn tick(app: &mut Tern) -> bool {
	let now = app.ui.now;
	let more = {
		let Tern { ui, lightbox, .. } = app;
		let Some(lb) = lightbox.open.as_mut() else {
			return false;
		};
		let mut more = false;
		if let Some(view) = lb.image(ui) {
			more |= view.tick(ui, now);
			if let Some(detail) = view
				.get(ui)
				.and_then(ImageView::failure)
				.map(|f| f.detail.clone())
			{
				ui.take_state::<ImageHandle>(lb.root);
				view.unmount(ui);
				let mermaid = lb.phone.is_some()
					&& lb
						.shots
						.get(lb.at)
						.and_then(|s| s.source.as_ref())
						.is_some_and(|f| f.lang == "mermaid");
				let (title, detail) = if mermaid {
					(
						tr!("stage.lightbox.mermaid_failed"),
						tr!("stage.lightbox.mermaid_source").into_owned(),
					)
				} else {
					(tr!("stage.lightbox.image_failed"), detail)
				};
				failure(ui, lb.frame, Some((&title, &detail)));
				more = false;
			}
		}
		if let Some(model) = lb.model {
			more |= stencil_editor::media::tick_handles(ui, &[model], now);
		}
		if let Some((video, _)) = lb.video {
			more |= video.tick(ui, now);
		}
		more
	};
	phone::tick(app) | more
}

/// The image's context menu at viewport (`x`, `y`); `pixel`: the pointer
/// is over the image (Copy color applies).
pub fn menu(app: &mut Tern, x: f32, y: f32, pixel: bool) {
	let Some(view) = app.lightbox.open.as_ref().and_then(|lb| lb.image(&app.ui)) else {
		return;
	};
	let view_root = view.root();
	let mut items = vec![
		MenuItem::new(tr!("stage.lightbox.copy_image"))
			.lead(tern_icons::Icon::Copy)
			.sub(super::menus::spelled("cmd+c"))
			.on_click(move |doc| copy_image(doc, view_root)),
	];
	if pixel {
		items.push(
			MenuItem::new(tr!("stage.lightbox.copy_color"))
				.lead(tern_icons::Icon::Image)
				.sub(super::menus::spelled("shift+cmd+c"))
				.on_click(move |doc| copy_color(doc, view_root)),
		);
	}
	let zoom = |icon: tern_icons::Icon, title: String, to: Zoom| super::menus::RowButton {
		icon,
		title,
		on: false,
		run: Rc::new(move |app: &mut Tern| {
			view.with(&mut app.ui, |doc, v| v.zoom(doc, to, None));
			app.render();
		}),
	};
	items.push(MenuItem::separator());
	items.push(super::menus::icon_row(tr!("stage.lightbox.zoom"), tern_icons::Icon::ZoomIn, vec![
		zoom(
			tern_icons::Icon::Fit,
			format!("{}  {}", tr!("stage.lightbox.fit"), super::keymap::chord_label("cmd+0")),
			Zoom::Fit,
		),
		zoom(tern_icons::Icon::ZoomIn, tr!("stage.lightbox.actual_size").into_owned(), Zoom::Hundred),
	]));
	let href = app
		.lightbox
		.open
		.as_ref()
		.is_some_and(|lb| lb.shots.get(lb.at).is_some_and(|s| s.href.is_some()));
	if href {
		items.push(MenuItem::separator());
		items.push(
			MenuItem::new(tr!("stage.lightbox.open_in_its_app_2"))
				.lead(tern_icons::Icon::Open)
				.on_click(|doc| super::defer(doc, open_outside)),
		);
	}
	super::menus::open_at(app, x, y, items);
}

/// Closes the lightbox and gives focus back to what had it before (else
/// the grid); whether it was open.
pub fn close(app: &mut Tern) -> bool {
	let Some(mut lb) = app.lightbox.open.take() else {
		return false;
	};
	pull::stop(&mut app.ui, lb.root);
	if let Some(view) = app.ui.take_state::<ImageHandle>(lb.root) {
		view.unmount(&mut app.ui);
	}
	if let Some(model) = lb.model.take() {
		model.unmount(&mut app.ui);
	}
	if let Some((video, back)) = lb.video.take() {
		let left = video.get(&app.ui).and_then(VideoView::handoff);
		video.unmount(&mut app.ui);
		if let Some(left) = left {
			back.with(&mut app.ui, |ui, v| v.resume(ui, left));
		}
	}
	lb.layer.close(&mut app.ui);
	let focused = app.ui.focused();
	super::stage::return_focus(app, focused);
	app.render();
	true
}

/// Whether the shown image (or model) is on screen, or its card is: what
/// scenarios settle on; true without a lightbox.
pub fn settled(app: &Tern) -> bool {
	app.lightbox.open.as_ref().is_none_or(|lb| {
		lb.image(&app.ui)
			.is_none_or(|v| v.get(&app.ui).is_none_or(ImageView::settled))
			&& lb
				.model
				.is_none_or(|m| m.get(&app.ui).is_none_or(|m| m.settled(&app.ui)))
			&& lb
				.video
				.is_none_or(|(v, _)| v.get(&app.ui).is_none_or(VideoView::settled))
	})
}

/// What the lightbox shows, for `state`.
pub fn state(app: &Tern) -> serde_json::Value {
	let Some(lb) = app.lightbox.open.as_ref() else {
		return serde_json::Value::Null;
	};
	let img = lb.image(&app.ui).and_then(|v| v.get(&app.ui));
	let mut state = serde_json::json!({
		"at": lb.at,
		"count": lb.shots.len(),
		"name": lb.shots.get(lb.at).map(|s| s.name.clone()),
		"zoom": img.map(|v| v.facts().zoom),
		"rect": img.and_then(ImageView::image_rect),
		"failed": img.is_none() && lb.model.is_none() && lb.video.is_none(),
		"video": lb.video.is_some(),
	});
	if lb.phone.is_some() {
		state["phone"] = phone::state(lb, &app.ui);
	}
	state
}
