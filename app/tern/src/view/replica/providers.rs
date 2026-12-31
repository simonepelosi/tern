//! Source tokens resolve only inside this mounted replica. Inline descriptors
//! are data; privileged descriptors can only ask Tern to present its own source
//! picker.
use std::{collections::HashMap, rc::Rc};

use serde::Deserialize;
use serde_json::Value;
use stencil_i18n::tr;
use stencil_kit::MenuItem;
use stencil_markdown_view::{Builder, Hooks};
use stencil_math::Size;
use stencil_termview::{BidiMode, mini::Mini};
use stencil_ui::{Document, NodeId, Tag, ui};
use stencil_webview::{WebDocument, WebProfile};
use tern_plugins::{catalog::NativeResources, replica::NativeLeases};

use super::{Instance, View};
use crate::{
	session::{
		Body, Pane, Session,
		hosts::{HostId, HostState, host_of},
	},
	view::{Tern, menus, stage},
};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
enum Spec<'a> {
	Code {
		text: &'a str,
		#[serde(default)]
		lang: &'a str,
	},
	Diff {
		text: &'a str,
	},
	Markdown {
		text: &'a str,
	},
	Terminal {},
	Web {},
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Resource {
	Terminal,
	Web,
}
impl Resource {
	pub(crate) fn named(name: &str) -> Result<Self, String> {
		match name {
			"terminal" => Ok(Self::Terminal),
			"web" => Ok(Self::Web),
			_ => Err("unknown native resource kind".into()),
		}
	}

	pub(crate) fn permission(self) -> &'static str {
		match self {
			Self::Terminal => "terminal.embed",
			Self::Web => "web.embed",
		}
	}

	fn declared(self, policy: NativeResources) -> bool {
		match self {
			Self::Terminal => policy.terminal,
			Self::Web => policy.web,
		}
	}

	fn label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Terminal => tr!("blocks.replica.share_terminal"),
			Self::Web => tr!("blocks.replica.share_web"),
		}
	}
}

#[derive(Clone, PartialEq, Eq)]
enum Identity {
	Terminal(u64),
	Web { tab: u64, sent: u64, address: String },
}
// Android currently has no page engine here. iOS and the Windows WebView2
// fallback ignore Private; a plugin must never inherit the app's cookie store.
const PRIVATE_WEB: bool = cfg!(any(target_os = "linux", target_os = "macos"));
struct Active {
	source:      u64,
	incarnation: u64,
	identity:    Identity,
	terminal:    Option<Mini>,
}
struct Leaf {
	root:       NodeId,
	descriptor: Value,
	resource:   Option<Resource>,
	active:     Option<Active>,
}

#[derive(Clone, Copy)]
struct Pick {
	button: NodeId,
	kind:   Resource,
}
#[derive(Default)]
pub(super) struct Leaves(HashMap<String, Leaf>, u64);

/// Who a native leaf is for: a plugin's pane, or a window entry's mount
/// with no pane behind it. Either way the user picks a source on the
/// recipient's own connection, and the grant lives as long as the instance
/// and its connection.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(wasm, allow(dead_code, reason = "browsers run no window entries"))]
pub(crate) enum Recipient {
	/// A plugin pane's instance.
	Pane(u64),
	/// Window mount `id` of plugin `plugin`, on host `host`'s connection.
	Mount {
		/// The plugin.
		plugin: String,
		/// Its `tern.ui.mount` id.
		id:     String,
		/// The connection its leaves may come from.
		host:   HostId,
	},
}
impl Recipient {
	fn host(&self) -> HostId {
		match self {
			Self::Pane(pane) => host_of(*pane),
			Self::Mount { host, .. } => *host,
		}
	}
}

pub(super) fn incarnation(session: &Session, pane: u64) -> Option<u64> {
	link_incarnation(session, host_of(pane))
}

/// The live link's incarnation of host `host`: a reconnect changes it, and
/// every grant made under the old one lapses.
pub(super) fn link_incarnation(session: &Session, host: HostId) -> Option<u64> {
	let link = &session.host(host)?.link;
	matches!(link.state, HostState::Connected | HostState::Stalled).then_some(link.incarnation)
}
fn page(pane: &Pane) -> Option<(u64, u64, &str)> {
	let Body::Browser(tabs) = &pane.body else {
		return None;
	};
	let page = tabs.shown();
	Some((tabs.shown_key(), page.sent, &page.url))
}
fn identity(pane: &Pane, kind: Resource) -> Option<Identity> {
	match kind {
		Resource::Terminal if matches!(pane.body, Body::Program) && pane.plugin.is_none() => {
			Some(Identity::Terminal(pane.term.as_ref()?.screen_id()))
		},
		Resource::Web if PRIVATE_WEB => {
			let (tab, sent, address) = page(pane)?;
			let url = url::Url::parse(address).ok()?;
			(matches!(url.scheme(), "https" | "http")
				&& url.has_host()
				&& url.username().is_empty()
				&& url.password().is_none())
			.then(|| Identity::Web { tab, sent, address: address.to_owned() })
		},
		_ => None,
	}
}
#[derive(Clone, Copy)]
pub(super) struct TextLook {
	pub cell: Size,
	pub font: u16,
	pub tab:  u8,
}

pub(in crate::view) fn metrics(session: &Session) -> Size {
	let font = f32::from(session.settings.font_size);
	Size::new(font * 0.6, font * 1.4)
}
impl Leaves {
	pub(super) fn clear(&mut self, doc: &mut Document) {
		for (_, leaf) in self.0.drain() {
			if doc.contains(leaf.root) {
				doc.remove(leaf.root);
			}
		}
	}

	#[cfg(native)]
	pub(super) fn stop_sharing(&mut self, doc: &mut Document) {
		for leaf in self.0.values_mut().filter(|l| l.active.is_some()) {
			leaf.release(doc);
		}
	}

	/// Validate the complete descriptor set before creating/replacing any native
	/// resource.
	pub(super) fn sync(
		&mut self,
		ui: &mut Document,
		recipient: &Recipient,
		data: &Value,
		policy: NativeResources,
		look: TextLook,
		mut tree: Option<&mut Instance>,
	) -> Result<NativeLeases, String> {
		let defs = data
			.get("nativeLeaves")
			.map(|v| v.as_object().ok_or("nativeLeaves must be an object"))
			.transpose()?;
		let mut grants = NativeLeases::default();
		if self.0.is_empty() && defs.is_none() {
			return Ok(grants);
		}
		if defs.is_some_and(|d| d.len() > 64) {
			return Err("too many native leaves".into());
		}
		let mut changed = Vec::new();
		for (token, value) in defs.into_iter().flatten() {
			if token.is_empty() || token.len() > 128 {
				return Err("invalid native leaf token".into());
			}
			if self
				.0
				.get(token)
				.is_some_and(|old| &old.descriptor == value)
			{
				continue;
			}
			let spec = Spec::deserialize(value).map_err(|e| e.to_string())?;
			match spec {
				Spec::Code { text, lang } if lang.len() > 64 || text.len() > 256 << 10 => {
					return Err("code leaf exceeds input limit".into());
				},
				Spec::Diff { text } | Spec::Markdown { text } if text.len() > 256 << 10 => {
					return Err("native leaf exceeds input limit".into());
				},
				Spec::Terminal {} if !policy.terminal => {
					return Err("terminal.embed not declared".into());
				},
				Spec::Web {} if !policy.web => return Err("web.embed not declared".into()),
				_ => (),
			}
			changed.push((token, value, spec));
		}
		self.0.retain(|token, _| {
			if defs.is_some_and(|d| d.contains_key(token)) {
				return true;
			}
			if let Some(tree) = tree.as_mut() {
				tree.revoke(ui, token);
			}
			false
		});
		for (token, value, spec) in changed {
			let root = if let Some(old) = self.0.remove(token) {
				// Changing a descriptor ends the grant, including any picker
				// opened from it. The replica's lease root stays in place.
				slot(ui, old.root, None, false);
				old.root
			} else {
				let root = ui.create(Tag::Div);
				let result = match tree.as_mut() {
					Some(t) => t.grant(ui, token.clone(), root),
					None => grants.grant(token.clone(), root),
				};
				if let Err(error) = result {
					ui.remove(root);
					return Err(error);
				}
				root
			};
			let resource = match spec {
				Spec::Terminal {} => Some(Resource::Terminal),
				Spec::Web {} => Some(Resource::Web),
				_ => None,
			};
			let body = slot(ui, root, resource, resource.is_none());
			match spec {
				Spec::Code { text, .. } | Spec::Markdown { text } => {
					let body = body.expect("inline document slot");
					ui.add_class(body, "md");
					let hooks = Hooks {
						on_copy: Some(Rc::new(|doc, text| doc.copy(text.to_owned()))),
						..Hooks::default()
					};
					let mut fills = Vec::new();
					let mut builder = Builder::new(ui, &hooks, &mut fills)
						.inline_only()
						.lazy(true);
					match spec {
						Spec::Code { lang, .. } => {
							builder.literal_code(body, lang, text);
						},
						_ => {
							builder.build(body, &stencil_markdown::parse(text, &Default::default()));
						},
					}
					if !fills.is_empty() {
						ui.set_state(body, fills);
					}
				},
				Spec::Diff { text } => {
					tern_surface::kinds::diff::mount_patch(
						ui,
						body.expect("inline diff slot"),
						text,
						look.font,
						look.cell,
						look.tab,
					);
				},
				Spec::Terminal {} | Spec::Web {} => {
					let token = token.clone();
					let recipient = recipient.clone();
					ui.on_action::<Pick>(root, move |doc, &Pick { button, kind }| {
						if doc.contains(button) && doc.parent(button) == Some(root) {
							let recipient = recipient.clone();
							let token = token.clone();
							super::super::defer(doc, move |app| {
								choose(app, &recipient, button, &token, kind);
							});
						}
						true
					});
				},
			}
			self.0.insert(token.clone(), Leaf {
				root,
				descriptor: value.clone(),
				resource,
				active: None,
			});
		}
		Ok(grants)
	}

	pub(super) fn refresh(
		&mut self,
		ui: &mut Document,
		session: &Session,
		host: HostId,
		visible: bool,
		cell: Option<Size>,
	) {
		if self.0.is_empty() {
			return;
		}
		let epoch = link_incarnation(session, host);
		// A language change relabels each share button in place; the lease
		// root, its picker and any active share stay as they are.
		let locale = stencil_i18n::revision();
		let relabel = std::mem::replace(&mut self.1, locale) != locale;
		for leaf in self.0.values_mut() {
			if relabel && leaf.resource.is_some() && ui.contains(leaf.root) {
				slot(ui, leaf.root, leaf.resource, leaf.active.is_some());
			}
			let Some(active) = &mut leaf.active else {
				continue;
			};
			let source = session.pane(active.source);
			let valid = epoch == Some(active.incarnation)
				&& ui.contains(leaf.root)
				&& match (&active.identity, source) {
					(Identity::Terminal(id), Some(p)) => {
						p.term.as_ref().is_some_and(|t| t.screen_id() == *id)
					},
					(Identity::Web { tab, sent, address }, Some(p)) => {
						page(p) == Some((*tab, *sent, address.as_str()))
					},
					_ => false,
				};
			if !valid {
				leaf.release(ui);
				continue;
			}
			if visible && let Some(mini) = &mut active.terminal {
				let screen = source.unwrap().term.as_ref().unwrap().screen();
				mirror(
					ui,
					mini,
					screen,
					session.settings.font_size,
					cell.unwrap_or_else(|| metrics(session)),
					session.settings.terminal_bidi.bidi(),
				);
			}
		}
	}
}

/// The lease owns the picker and an opaque render slot. Revoking a grant
/// unmounts the slot, not the picker or the replica's lease root.
fn slot(
	ui: &mut Document,
	root: NodeId,
	resource: Option<Resource>,
	populated: bool,
) -> Option<NodeId> {
	let mut body = None;
	ui!(patch ui, root =>
		<div>
			if let Some(kind) = resource {
				if kind == Resource::Web && !PRIVATE_WEB {
					<div>{tr!("blocks.replica.private_web_unavailable")}</div>
				} else {
					<button on:click={move |doc, ev| {
						ev.stop();
						doc.emit(ev.current, Pick { button: ev.current, kind });
					}}>{kind.label()}</button>
				}
			}
			if populated {
				<div ref={&mut body}/>
			}
		</div>
	);
	body
}

fn mirror(
	doc: &mut Document,
	mini: &mut Mini,
	screen: &stencil_term::Screen,
	font: u16,
	cell: Size,
	bidi: BidiMode,
) {
	doc.memo::<Mini, _>(
		mini.root(),
		(screen.shown().version(), screen.display_offset(), font, cell, bidi),
		|doc, _| {
			mini.set_cell(doc, font, cell, cell.w);
			mini.mirror(doc, screen, bidi);
		},
	);
}

impl Leaf {
	fn owns(&self, doc: &Document, button: NodeId) -> bool {
		doc.contains(button) && doc.parent(button) == Some(self.root)
	}

	fn release(&mut self, doc: &mut Document) {
		if self.active.take().is_some() && doc.contains(self.root) {
			slot(doc, self.root, self.resource, false);
		}
	}
}

/// The leaves of `recipient`'s live instance.
#[cfg_attr(wasm, allow(unused_variables, reason = "browsers run no window entries"))]
fn leaves_mut<'a>(
	stage: &'a mut stage::Stage,
	plugins: &'a mut crate::plugins::Window,
	recipient: &Recipient,
) -> Option<&'a mut Leaves> {
	match recipient {
		Recipient::Pane(pane) => stage.registered_mut::<View>(*pane).map(|v| &mut v.leaves),
		#[cfg(native)]
		Recipient::Mount { plugin, id, .. } => plugins.mount_mut(plugin, id).map(|m| &mut m.leaves),
		#[cfg(wasm)]
		Recipient::Mount { .. } => None,
	}
}

fn choose(app: &mut Tern, recipient: &Recipient, button: NodeId, token: &str, kind: Resource) {
	let Some(epoch) = link_incarnation(&app.session, recipient.host()) else {
		return;
	};
	let owner = match recipient {
		Recipient::Pane(pane) => app
			.session
			.pane(*pane)
			.and_then(|p| p.plugin.as_ref())
			.map(|p| p.kind.clone()),
		Recipient::Mount { plugin, .. } => Some(plugin.clone()),
	};
	let Some(owner) = owner else {
		return;
	};
	let mut rows = Vec::new();
	for pane in &app.session.panes {
		if host_of(pane.id) != recipient.host() {
			continue;
		}
		let Some(pin) = identity(pane, kind) else {
			continue;
		};
		let source = pane.id;
		let token = token.to_owned();
		let target = match &pin {
			Identity::Web { address, .. } => address.clone(),
			_ => pane.label(),
		};
		let recipient = recipient.clone();
		rows.push(
			MenuItem::new(tr!(
				"blocks.replica.share_with",
				target = target.as_str(),
				owner = owner.as_str()
			))
			.on_click(move |doc| {
				let recipient = recipient.clone();
				let token = token.clone();
				let pin = pin.clone();
				super::super::defer(doc, move |app| {
					if let Err(error) =
						attach(app, &recipient, &token, kind, source, Some((button, epoch, &pin)))
					{
						tracing::warn!(%error, "native resource unavailable");
					}
				});
			}),
		);
	}
	if rows.is_empty() {
		rows.push(MenuItem::new(tr!("blocks.replica.no_shareable_panes")));
	} else if leaves_mut(&mut app.stage, &mut app.plugins, recipient)
		.is_some_and(|l| l.0.get(token).is_some_and(|l| l.active.is_some()))
	{
		let token = token.to_owned();
		let recipient = recipient.clone();
		rows.push(MenuItem::new(tr!("blocks.replica.stop_sharing")).on_click(move |doc| {
			let recipient = recipient.clone();
			let token = token.clone();
			super::super::defer(doc, move |app| {
				if let Some(leaf) = leaves_mut(&mut app.stage, &mut app.plugins, &recipient)
					.and_then(|l| l.0.get_mut(&token))
					&& leaf.owns(&app.ui, button)
				{
					leaf.release(&mut app.ui);
				}
			});
		}));
	}
	menus::toggle_below(app, button, rows);
}

pub(crate) fn attach_from_window(
	app: &mut Tern,
	caller: &str,
	recipient: u64,
	token: &str,
	kind: Resource,
	source: u64,
) -> Result<(), String> {
	let owner = app
		.session
		.pane(recipient)
		.and_then(|p| p.plugin.as_ref())
		.and_then(|p| p.kind.split_once('.'))
		.map(|(owner, _)| owner);
	if owner != Some(caller) {
		return Err("recipient is not this plugin's pane".into());
	}
	attach(app, &Recipient::Pane(recipient), token, kind, source, None)
}

/// Shares `source` with window mount `id` of plugin `caller` (its window
/// entry's `cx`): only a mount of its own, a resource it declared and a
/// pane on that mount's connection.
#[cfg(native)]
pub(crate) fn attach_mount_from_window(
	app: &mut Tern,
	caller: &str,
	id: &str,
	token: &str,
	kind: Resource,
	source: u64,
) -> Result<(), String> {
	let host = app
		.plugins
		.mount_mut(caller, id)
		.map(|m| m.host_id())
		.ok_or("no such mount of this plugin")?;
	let recipient = Recipient::Mount { plugin: caller.to_owned(), id: id.to_owned(), host };
	attach(app, &recipient, token, kind, source, None)
}

fn attach(
	app: &mut Tern,
	recipient: &Recipient,
	token: &str,
	kind: Resource,
	source: u64,
	pick: Option<(NodeId, u64, &Identity)>,
) -> Result<(), String> {
	if host_of(source) != recipient.host() {
		return Err("native resource is on another connection".into());
	}
	let epoch = link_incarnation(&app.session, recipient.host()).ok_or("recipient disconnected")?;
	let cell = stage::cell(app).unwrap_or_else(|| metrics(&app.session));
	// The recipient's own authority first: its instance, its declaration,
	// its connection; only then what the source exposes.
	let leaves = match recipient {
		Recipient::Pane(pane) => {
			let (bundle, model) = app.session.plugin_ui(*pane).ok_or("recipient unmounted")?;
			if !kind.declared(bundle.native_resources) {
				return Err("resource not declared by recipient".into());
			}
			let view = app
				.stage
				.registered_mut::<View>(*pane)
				.filter(|v| {
					v.epoch == model.epoch && v.hash == bundle.hash && v.connection == Some(epoch)
				})
				.ok_or("recipient instance expired")?;
			#[cfg(native)]
			if view.instance.as_ref().is_none_or(|i| !i.enabled()) {
				return Err("recipient instance is not running".into());
			}
			&mut view.leaves
		},
		#[cfg(wasm)]
		Recipient::Mount { .. } => return Err("browsers run no window mounts".into()),
		#[cfg(native)]
		Recipient::Mount { plugin, id, .. } => {
			let mount = app
				.plugins
				.mount_mut(plugin, id)
				.ok_or("recipient unmounted")?;
			if !kind.declared(mount.policy()) {
				return Err("resource not declared by recipient".into());
			}
			if mount.connection() != Some(epoch) || !mount.enabled() {
				return Err("recipient instance expired".into());
			}
			&mut mount.leaves
		},
	};
	let src = app.session.pane(source).ok_or("source pane closed")?;
	let id = identity(src, kind).ok_or("source does not expose a supported resource")?;
	let leaf = leaves
		.0
		.get_mut(token)
		.filter(|l| l.resource == Some(kind) && app.ui.contains(l.root))
		.ok_or("unknown resource request in this instance")?;
	if pick.is_some_and(|(button, before, pin)| {
		!leaf.owns(&app.ui, button) || before != epoch || pin != &id
	}) {
		return Err("resource selection expired".into());
	}
	leaf.release(&mut app.ui);
	let body = slot(&mut app.ui, leaf.root, leaf.resource, true).expect("granted resource slot");
	let terminal = match &id {
		Identity::Terminal(_) => {
			let screen = src.term.as_ref().unwrap().screen();
			let mut mini = Mini::mount(&mut app.ui, body, 4);
			let settings = &app.session.settings;
			let bidi = settings.terminal_bidi.bidi();
			mirror(&mut app.ui, &mut mini, screen, settings.font_size, cell, bidi);
			Some(mini)
		},
		Identity::Web { address, .. } => {
			let ui = &mut app.ui;
			let page = ui!(retain ui, body =>
				<div style="position:relative;width:100%;height:280px" on:native={move |doc, ev| {
					if let Some(stencil_webview::WebEvent::Failed(error)) = stencil_webview::WebEvent::of(ev) {
						doc.set_web_hidden(ev.current, true);
						doc.set_text(body, error);
					}
				}}/>
			);
			app.ui.set_web_profile(page, &WebProfile::Private);
			if let Some((_, proxy)) = crate::view::browser::route(&app.session, source) {
				app.ui.set_web_proxy(page, Some(&proxy));
			}
			app.ui.set_web_isolated(page, true);
			app.ui.embed_web(page, address);
			None
		},
	};
	leaf.active = Some(Active { source, incarnation: epoch, identity: id, terminal });
	Ok(())
}

#[cfg(test)]
mod tests {
	use serde_json::json;
	use tern_plugins::replica::Tree;

	use super::*;

	fn look() -> TextLook {
		TextLook { cell: Size::new(8., 16.), font: 13, tab: 4 }
	}

	#[test]
	fn native_leaf_model_cannot_nominate_a_file_url_or_other_pane() {
		let mut ui = Document::new();
		let mut leaves = Leaves::default();
		let policy = NativeResources { terminal: true, web: true };
		for descriptor in [
			json!({"kind":"web","url":"https://malicious.test"}),
			json!({"kind":"terminal","pane":1}),
			json!({"kind":"code","path":"/private"}),
		] {
			let data = json!({"nativeLeaves":{"rogue":descriptor}});
			assert!(
				leaves
					.sync(&mut ui, &Recipient::Pane(1), &data, policy, look(), None)
					.is_err()
			);
		}
		let data = json!({"nativeLeaves":{"rogue":{"kind":"web"}}});
		assert!(
			leaves
				.sync(&mut ui, &Recipient::Pane(1), &data, NativeResources::default(), look(), None)
				.is_err()
		);
		assert!(ui.web_slots().next().is_none());
	}

	#[test]
	fn native_leaf_inline_sources_render_without_active_urls_or_io() {
		use tern_plugins::replica::UiOp;
		let mut ui = stencil_ui::Document::new();
		let body = ui.body();
		let mut leaves = Leaves::default();
		let data = json!({"nativeLeaves":{
			"md":{"kind":"markdown","text":"# Notes\n[read](file:///private.txt)\n![badge](https://example.test/badge.png)"},
			"code":{"kind":"code","lang":"html","text":"<img src=\"file:///private.txt\">"},
			"patch":{"kind":"diff","text":"@@ -1 +1 @@\n-old\n+new\n"}
		}});
		let grants = leaves
			.sync(&mut ui, &Recipient::Pane(1), &data, NativeResources::default(), look(), None)
			.unwrap();
		let host = tern_plugins::replica::cap::Host { leases: grants, ..Default::default() };
		let mut tree = Tree::mount_with(&mut ui, body, host).unwrap();
		for key in ["md", "code", "patch"] {
			tree
				.patch(&mut ui, &[
					UiOp::El(key.into(), String::new(), "section".into()),
					UiOp::Embed(key.into(), "native".into(), key.into()),
				])
				.unwrap();
		}
		assert!(ui.text_content(tree.node("md").unwrap()).contains("Notes"));
		assert!(
			ui.query_all_in(tree.root(), "a[href],img[src]")
				.unwrap()
				.is_empty()
		);
		assert!(
			ui.text_content(tree.node("code").unwrap())
				.contains("<img src=\"file:///private.txt\">")
		);
		let patch = ui.query_all_in(tree.root(), ".sf-diff-body").unwrap()[0];
		tree.unmount(&mut ui);
		assert!(!ui.contains(patch));
	}
}
