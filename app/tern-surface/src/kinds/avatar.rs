//! Avatars (`docs/src/elements/data.md`): `avatar`, a person's, bot's or
//! provider's mark, and `avatars`, an overlapping stack of them.
//!
//! An `avatar` is a `circle` (the default: initials on the gradient its
//! `seed` picks, exactly the picker's marks) or a `square` (a squircle tile
//! tinted from the seed, initials in its ink). It shows its `icon` (any Tern
//! icon or `provider:<id>` logo) instead of the initials, the picture of its
//! `blob` over them, and a `status` tone dot ringed in the surface color.
//!
//! DOM: `span.sf-avatar.<variant>.s-<size>(role=img, aria-label, title) >
//! [span.av-face(--av-h) > [svg | initials, .sf-thumb],
//! span.av-dot[data-tone]]`;
//! `div.sf-avatars.s-<size>(role=group) > [div.av-stack > span.av*,
//! span.av.more(title), span.av-label]`, each `span.av` built like an avatar.

use serde_json::{Map, Value};
use stencil_term::{Kind, Node};
use stencil_ui::{Document, NodeId, Tag};
use tern_icons::Icon;

use crate::{
	icons,
	kinds::{media, picker},
	props::Props,
	view::{self, Cx, Mounted, Pass, State},
};

/// The props drawn, to skip identical redraws, and how many pictures (keys
/// `<id>#av<i>`) it may hold.
#[derive(Default)]
struct Drawn {
	props:  Option<Map<String, Value>>,
	thumbs: usize,
}

/// Builds or patches an `avatar` or `avatars` node.
pub fn render(cx: &mut Cx<'_>, node: &Node, m: &mut Mounted, pass: Pass) {
	let props = node.props();
	let drawn = m.state::<Drawn>();
	if !pass.first && drawn.props.as_ref() == Some(props) {
		return;
	}
	drawn.props = Some(props.clone());
	let had = drawn.thumbs;
	let el = m.el;
	let p = Props(props);
	// Each face that may show a picture, with its blob and corner radius.
	let faces = if node.kind() == Kind::Avatars {
		stack(cx.ui, el, p)
	} else {
		cx.ui.set_attr(el, "role", "img");
		let size = size(p.str("size"));
		vec![(draw(cx.ui, el, p, size), p.str("blob"), radius(p, size))]
	};
	for (i, &(face, blob, radius)) in faces.iter().enumerate() {
		media::thumb(cx, &thumb_key(node.id(), i), face, blob, radius);
	}
	for i in faces.len()..had {
		media::thumb_release(cx.ui, cx.st, &thumb_key(node.id(), i));
	}
	m.state::<Drawn>().thumbs = faces.len();
}

/// Lets go of the node's pictures.
pub fn unmount(ui: &mut Document, st: &mut State, id: Option<&str>, m: &Mounted) {
	let (Some(drawn), Some(id)) = (m.get::<Drawn>(), id) else {
		return;
	};
	for i in 0..drawn.thumbs {
		media::thumb_release(ui, st, &thumb_key(id, i));
	}
}

/// The picture key of face `i` of node `id`.
fn thumb_key(id: &str, i: usize) -> String {
	format!("{id}#av{i}")
}

/// The corner radius (px) of a face of avatar `p` at `size`.
fn radius(p: Props<'_>, size: &str) -> f32 {
	let side = match size {
		"s-xs" => 16.0,
		"s-sm" => 20.0,
		"s-lg" => 36.0,
		_ => 28.0,
	};
	if p.str("variant") == Some("square") {
		side * 0.3
	} else {
		side / 2.0
	}
}

/// The size class of `s` (default `md`).
fn size(s: Option<&str>) -> &'static str {
	match s {
		Some("xs") => "s-xs",
		Some("sm") => "s-sm",
		Some("lg") => "s-lg",
		_ => "s-md",
	}
}

/// Sets `class` on `el`, removing the other classes of `all`.
fn one_of(ui: &mut Document, el: NodeId, all: &[&str], class: &str) {
	for c in all {
		ui.toggle_class(el, c, *c == class);
	}
}

/// Draws avatar `p` into `el` (an `.sf-avatar` or a stack's `.av`) and
/// returns its face.
fn draw(ui: &mut Document, el: NodeId, p: Props<'_>, size: &str) -> NodeId {
	let square = p.str("variant") == Some("square");
	one_of(ui, el, &["circle", "square"], if square { "square" } else { "circle" });
	one_of(ui, el, &["s-xs", "s-sm", "s-md", "s-lg"], size);
	let text = p.str("text").unwrap_or_default();
	let seed = p.str("seed").filter(|s| !s.is_empty()).unwrap_or(text);
	let icon = p.str("icon").and_then(icons::named);
	let name = p.str("title").filter(|t| !t.is_empty()).unwrap_or(text);
	match name {
		"" => {
			ui.remove_attr(el, "aria-label");
			ui.remove_attr(el, "title");
		},
		name => {
			ui.set_attr(el, "aria-label", name.to_owned());
			ui.set_attr(el, "title", name.to_owned());
		},
	}
	let tone = p.str("status").filter(|t| crate::tokens::TONES.contains(t));
	let parts = std::iter::once((Tag::Span, "av-face")).chain(tone.map(|_| (Tag::Span, "av-dot")));
	let mut slots = view::slots(ui, el, parts);
	let (face, _) = slots.next().expect("avatar face");
	ui.set_attr(face, "aria-hidden", "true");
	ui.set_style(face, stencil_ui::InlineStyle::new());
	let blank = text.trim().is_empty() && icon.is_none();
	ui.toggle_class(el, "blank", blank);
	ui.toggle_class(el, "logo", icon.is_some() && !square);
	if blank {
		// No name and no icon: a quiet person glyph.
		picker::fill_mark(ui, face, "", "", Some(Icon::User));
		ui.remove_class(face, "logo");
	} else if square {
		ui.style(face).var("--av-h", stencil_kit::avatar_hue(seed));
		picker::fill_glyph(ui, face, text, icon);
	} else {
		picker::fill_mark(ui, face, text, seed, icon);
		ui.remove_class(face, "logo");
	}
	if let Some((dot, _)) = slots.next()
		&& let Some(tone) = tone
	{
		ui.set_attr(dot, "data-tone", tone.to_owned());
		ui.set_attr(dot, "aria-hidden", "true");
	}
	face
}

/// Draws an `avatars` stack into `el`; returns the shown faces with their
/// blobs and radii.
fn stack<'p>(ui: &mut Document, el: NodeId, p: Props<'p>) -> Vec<(NodeId, Option<&'p str>, f32)> {
	let size = size(p.str("size"));
	one_of(ui, el, &["s-xs", "s-sm", "s-md", "s-lg"], size);
	ui.set_attr(el, "role", "group");
	let items: Vec<Props<'_>> = p
		.arr("items")
		.iter()
		.filter_map(|v| v.as_object().map(Props))
		.collect();
	let shown = p
		.num("max")
		.filter(|n| *n >= 1.0)
		.map_or(items.len(), |n| (n as usize).min(items.len()));
	// A lone hidden avatar shows itself rather than a "+1".
	let shown = if items.len() == shown + 1 {
		items.len()
	} else {
		shown
	};
	let label = p.str("label").filter(|l| !l.is_empty());
	let names: Vec<&str> = items
		.iter()
		.map(|i| {
			i.str("title")
				.filter(|t| !t.is_empty())
				.or_else(|| i.str("text"))
				.unwrap_or_default()
		})
		.filter(|n| !n.is_empty())
		.collect();
	match label {
		Some(l) => ui.set_attr(el, "aria-label", l.to_owned()),
		None => ui.set_attr(el, "aria-label", names.join(", ")),
	}
	let parts =
		std::iter::once((Tag::Div, "av-stack")).chain(label.map(|_| (Tag::Span, "av-label")));
	let mut slots = view::slots(ui, el, parts);
	let (row, _) = slots.next().expect("avatar stack");
	let mut faces = Vec::with_capacity(shown);
	let people = items[..shown].iter().map(|&item| {
		let id = item
			.str("id")
			.or_else(|| item.str("seed"))
			.or_else(|| item.str("text"))
			.unwrap_or_default();
		(Some(id.to_owned()), Some(item))
	});
	let entries = people.chain((shown < items.len()).then_some((None, None)));
	let avatars = view::keyed_rows(ui, row, entries, |ui, item| {
		let av = ui.create(Tag::Span);
		ui.add_class(av, "av");
		if item.is_some() {
			ui.set_attr(av, "role", "img");
		} else {
			ui.add_class(av, "more");
		}
		av
	});
	for (more, item) in avatars {
		if let Some(item) = item {
			faces.push((draw(ui, more, item, size), item.str("blob"), radius(item, size)));
			continue;
		}
		let rest = &items[shown..];
		one_of(ui, more, &["s-xs", "s-sm", "s-md", "s-lg"], size);
		let names: Vec<&str> = rest
			.iter()
			.filter_map(|i| {
				i.str("title")
					.filter(|t| !t.is_empty())
					.or_else(|| i.str("text"))
			})
			.filter(|n| !n.is_empty())
			.collect();
		let title = if names.is_empty() {
			format!("{} more", rest.len())
		} else {
			names.join("\n")
		};
		ui.set_attr(more, "title", title.clone());
		ui.set_attr(
			more,
			"aria-label",
			format!("{} more: {}", rest.len(), title.replace('\n', ", ")),
		);
		let face = ui
			.children(more)
			.first()
			.copied()
			.unwrap_or_else(|| stencil_kit::Avatar::face(ui, more, "av-face"));
		ui.set_text(face, &format!("+{}", rest.len()));
	}
	if let Some(l) = label
		&& let Some((t, _)) = slots.next()
	{
		ui.set_attr(t, "aria-hidden", "true");
		ui.set_text(t, l);
	}
	faces
}
