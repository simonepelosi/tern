//! The toolbar and status: crumbs, location, status, ticks, fitting and the
//! chips.

use super::*;

impl FileView {
	/// Crumb `at` of the location (`button.ed-crumb`): what the host's
	/// browser opens under ([`EditorAction::Crumb`]); `None` past the folders.
	pub fn crumb(&self, at: Crumb) -> Option<NodeId> {
		match at {
			Crumb::File => Some(self.head.loc_name),
			Crumb::Folder(i) => self.head.crumbs.get(i).copied(),
		}
	}

	/// Puts `crumbs` in the location as folder crumbs (`.ed-step`: the
	/// button and its chevron), all shown until the bar is fitted again.
	pub(super) fn mount_crumbs(&mut self, ui: &mut UiDocument, crumbs: &[String]) {
		#[derive(Clone, Copy, PartialEq, Eq, Hash)]
		enum CrumbKey {
			Gap,
			Step(usize),
		}
		let root = self.root;
		let f = &mut self.head.fitting;
		f.parts.steps.clear();
		self.head.crumbs.clear();
		ui.add_class(self.head.trail, "kit-breadcrumbs");
		let rows = std::iter::once((self.head.trail, CrumbKey::Gap, String::new())).chain(
			crumbs
				.iter()
				.enumerate()
				.map(|(i, label)| (self.head.trail, CrumbKey::Step(i), label.clone())),
		);
		let out = std::cell::RefCell::new((NodeId::default(), Vec::new(), Vec::new()));
		let patch_entry = |ui: &mut UiDocument, node: NodeId, key: &CrumbKey, label: &String| {
			match *key {
				CrumbKey::Gap => {
					ui!(patch ui, node =>
						<span class="ed-step ed-gap" aria-hidden="true">"…"<i:chev-r class="ed-sep"/></span>
					);
					out.borrow_mut().0 = node;
				},
				CrumbKey::Step(i) => {
					let mut crumb = NodeId::default();
					ui!(patch ui, node =>
						<span class="ed-step">
							<button ref={&mut crumb} class="ed-crumb" aria-haspopup="tree" aria-expanded="false"
								on:pointerdown={|_, ev| ev.stop()}
								on:click={move |ui, ev| ui.emit(root, EditorAction::Crumb { at: Crumb::Folder(i), node: ev.current })}>
								{label.clone()}
							</button>
							<i:chev-r class="ed-sep"/>
						</span>
					);
					let mut out = out.borrow_mut();
					out.1.push(node);
					out.2.push(crumb);
				},
			}
		};
		ui.reconcile_children(
			self.head.trail,
			rows,
			|ui, _parent, key, label| {
				let node = ui.create(stencil_ui::Tag::Span);
				patch_entry(ui, node, key, label);
				node
			},
			|ui, node, key, label| {
				patch_entry(ui, node, key, label);
			},
		);
		let (gap, steps, crumb_nodes) = out.into_inner();
		f.parts.gap = gap;
		f.parts.steps = steps;
		self.head.crumbs = crumb_nodes;
		f.trail = fit::Trail::all(crumbs.len());
	}

	/// Whether the location field is being edited.
	pub fn editing_location(&self, ui: &UiDocument) -> bool {
		ui.focused() == Some(self.head.loc_in)
	}

	/// Gives the location field keyboard focus with its text selected (the
	/// app's ⌘L); in Rules mode the rules view's "check a path" field takes
	/// it instead.
	pub fn focus_location(&self, ui: &mut UiDocument) {
		if self.mode == Mode::Rules
			&& self
				.views
				.data
				.and_then(|h| h.with(ui, |ui, data| data.focus_check(ui)))
				.unwrap_or(false)
		{
			return;
		}
		let path = self.disk.shown.as_ref().map_or_default(|s| s.path.clone());
		ui.add_class(self.head.bar, "loc-edit");
		ui.set_input_value(self.head.loc_in, &path);
		ui.focus(self.head.loc_in);
		ui.select_input(self.head.loc_in);
	}

	/// Gives the location field focus holding `:` (⌃G: type a line, or
	/// `line:col`).
	pub fn focus_goto(&self, ui: &mut UiDocument) {
		ui.add_class(self.head.bar, "loc-edit");
		ui.set_input_value(self.head.loc_in, ":");
		ui.focus(self.head.loc_in);
		ui.select_input_range(self.head.loc_in, 1, 1);
	}

	/// Flashes the read-only lock (typing into a read-only file).
	pub fn flash_lock(&self, ui: &mut UiDocument) {
		let chips: Vec<NodeId> = ui.children(self.head.chips).to_vec();
		let lock = chips.into_iter().find(|&c| ui.has_class(c, "lock"));
		if let Some(lock) = lock {
			ui.add_class(lock, "flash");
			ui.after_for(self.root, 500.0, move |ui| {
				if ui.contains(lock) {
					ui.remove_class(lock, "flash");
				}
			});
		}
	}

	/// Shows `status`: toolbar, chips, bars, cards and the load hairline
	/// (only what changed since the last call). `now` is the app's clock
	/// (ms) for the skeleton delay and the chip's fade.
	pub fn status(&mut self, ui: &mut UiDocument, status: &Status, now: f64) {
		if self.disk.shown.as_ref() == Some(status) {
			// The keyboard may have come or gone.
			self.sync_touch(ui);
			return;
		}
		let first = self.disk.shown.is_none();
		let old = self.disk.shown.take().unwrap_or_default();
		if first || old.crumbs != status.crumbs {
			self.mount_crumbs(ui, &status.crumbs);
		}
		if first
			|| old.path != status.path
			|| old.preview != status.preview
			|| old.note != status.note
		{
			let name = if status.note {
				status.path.as_str()
			} else {
				Path::new(&status.path)
					.file_name()
					.and_then(|n| n.to_str())
					.unwrap_or(&status.path)
			};
			set_text(ui, self.head.loc_name, name);
			self.sync_location_title(ui, status);
			ui.set_attr(
				self.head.loc,
				"aria-label",
				tr!("file_toolbar.location_path", path = &status.path),
			);
			ui.toggle_class(self.head.loc, "preview", status.preview);
			ui.toggle_class(self.head.loc, "note", status.note);
			// A note's title names no file to browse beside.
			ui.set_attr(self.head.loc_name, "disabled", status.note);
		}
		let dirty_changed = first || old.dirty != status.dirty || old.saving != status.saving;
		if dirty_changed {
			let on = status.dirty || status.saving;
			ui.toggle_class(self.head.loc_dot, "on", on);
			ui.toggle_class(self.head.loc_dot, "saving", status.saving);
			if on {
				ui.remove_attr(self.head.loc_dot, "aria-hidden");
				ui.set_attr(self.head.loc_dot, "role", "img");
				ui.set_attr(
					self.head.loc_dot,
					"aria-label",
					if status.saving {
						tr!("file_status.saving")
					} else {
						tr!("file_status.edited")
					},
				);
				if status.saving {
					ui.set_attr(self.head.loc_dot, "title", tr!("file_status.saving_hint"));
				}
			} else {
				ui.remove_attr(self.head.loc_dot, "title");
				ui.set_attr(self.head.loc_dot, "aria-hidden", "true");
			}
		}
		let chips_changed = first
			|| old.new_file != status.new_file
			|| old.restored != status.restored
			|| old.updated != status.updated
			|| old.read_only != status.read_only
			|| old.fallback != status.fallback
			|| old.large != status.large;
		if dirty_changed
			|| chips_changed
			|| old.path != status.path
			|| old.crumbs != status.crumbs
			|| old.note != status.note
		{
			// Something in the bar changed width: measure it again.
			self.head.fitting.widths = None;
		}
		if first {
			self.sync_history_titles(ui);
		}
		ui.toggle_class(self.head.back, "on", status.back);
		ui.toggle_class(self.head.forward, "on", status.forward);
		ui.set_attr(self.head.back, "disabled", !status.back);
		ui.set_attr(self.head.forward, "disabled", !status.forward);
		if first
			|| old.load != status.load
			|| old.size != status.size
			|| old.modified != status.modified
		{
			self.sync_load(ui, status, now);
		}
		if first || old.bar != status.bar || old.save_failed != status.save_failed {
			self.sync_bar(ui, status.bar, status.save_failed.as_ref());
		}
		if chips_changed
			&& let Some(chip) = self.sync_chips(ui, status)
			&& !old.updated
		{
			self.head.updated = Some((now, chip));
		}
		if dirty_changed || chips_changed {
			self.sync_save_titles(ui, status);
		}
		ui.toggle_class(self.root, "read-only", status.read_only.is_some());
		// The facts' tooltip: the rest of what is known about the file.
		let tip = [
			status.size.map(crate::file::human_size),
			status
				.modified
				.as_ref()
				.map(|m| tr!("file_status.modified_at", when = m.as_str())),
		]
		.into_iter()
		.flatten()
		.collect::<Vec<_>>()
		.join(" · ");
		if tip.is_empty() {
			ui.remove_attr(self.head.facts, "title");
		} else {
			ui.set_attr(self.head.facts, "title", tip);
		}
		log_status(&old, status);
		self.disk.shown = Some(status.clone());
		self.sync_touch(ui);
	}

	/// Advances the shown view (caret blink, highlight batches, decoded
	/// frames, background measurements) and the block's own timers (the
	/// skeleton's delay, the updated chip's fade, the SVG redraw); returns
	/// whether frames are needed. `window`: the window has focus.
	pub fn tick(ui: &mut UiDocument, root: NodeId, now: f64, window: bool) -> bool {
		FileHandle::from_root(root).tick(ui, now, window)
	}

	pub(crate) fn tick_with(
		&mut self,
		ui: &mut UiDocument,
		doc: Option<&mut Document>,
		now: f64,
		window: bool,
	) -> bool {
		let _span = tracing::trace_span!("file_tick").entered();
		if ui
			.context::<EditorPolicy>(self.root)
			.is_some_and(|p| p.waker.is_some())
		{
			self.waker = policy_waker(ui, self.root);
		}
		let mut more = false;
		let text = matches!(self.mode, Mode::Text | Mode::Source);
		let mut md_out = None;
		if let Some(doc) = doc {
			// A place no show has applied yet (a mode switch).
			if self.fed.pending_anchor.is_some() && text {
				self.show(ui, Some(doc));
				more |= self.fed.pending_anchor.is_some();
			}
			if let Some(code) = self.views.code.filter(|_| text) {
				more |= code
					.with_data(ui, doc, |ui, c, d| c.tick(ui, d, now, window))
					.unwrap_or(false);
			}
			if let Some(md) = self
				.views
				.markdown
				.filter(|_| self.mode == Mode::Rendered && self.kind != Kind::Markup)
			{
				let mut out = Vec::new();
				let md_more = md
					.with_view(ui, |ui, ed| ed.tick(ui, doc, now, &mut out))
					.unwrap_or(false);
				more |= md_more;
				if !out.is_empty() {
					md_out = Some((md.root(), out));
				}
			}
			self.sync_git_chip(ui);
			if let Some(since) = self.fed.svg_since {
				if now - since >= SVG_REDRAW_MS {
					self.redraw_svg(ui, doc);
				} else {
					more = true;
				}
			}
			if let Some(since) = self.fed.diagram_since {
				if now - since >= DIAGRAM_REDRAW_MS {
					self.fed.diagram_since = None;
					let name = self.shown_path();
					if let Some(diagram) = self.views.diagram.as_mut() {
						diagram.show(ui, doc, &name);
					}
				} else {
					more = true;
				}
			}
			// A text model shows once its text loaded (a peek's status
			// follows its text).
			if self.mode == Mode::Model && self.fed.model_seen != Some(doc.version) {
				self.show_model_text(ui, doc);
			}
			if self.mode == Mode::Document && self.fed.doc_seen != Some(doc.version) {
				self.show_document_text(ui, doc);
			}
			self.tick_data(ui, Some(doc));
			self.sync_contents(ui, doc);
		} else {
			self.tick_data(ui, None);
		}
		if let Some((md_root, out)) = md_out {
			crate::markdown::report(ui, md_root, out);
		}
		more |= crate::media::tick(ui, &mut [&mut self.views.media], now);
		if let Some(hex) = self.views.hex.filter(|_| self.mode == Mode::Hex) {
			more |= hex
				.with(ui, |ui, h| h.tick(ui, now, window))
				.unwrap_or(false);
		}
		if let Some(docx) = self
			.views
			.docx
			.as_mut()
			.filter(|_| self.mode == Mode::Document)
		{
			more |= docx.tick(ui);
		}
		if let Some(markup) = self
			.views
			.markup
			.as_mut()
			.filter(|_| self.mode == Mode::Rendered && self.kind == Kind::Markup)
		{
			more |= markup.tick(ui);
		}
		if let Some(pdf) = self.views.pdf.filter(|_| self.mode == Mode::Pdf) {
			more |= pdf.with(ui, |ui, p| p.tick(ui, now)).unwrap_or(false);
		}
		if let Some(slides) = self.views.slides.filter(|_| self.mode == Mode::Slides) {
			more |= slides.with(ui, |ui, s| s.tick(ui)).unwrap_or(false);
		}
		if let Some(archive) = self.views.archive.filter(|_| self.mode == Mode::Archive) {
			more |= archive.with(ui, |ui, a| a.tick(ui)).unwrap_or(false);
		}
		if let Some(font) = self.views.font.as_mut().filter(|_| self.mode == Mode::Font) {
			more |= font.tick(ui);
		}
		if let Some(audio) = self.views.audio.filter(|_| self.mode == Mode::Audio) {
			more |= audio.tick(ui, now);
		}
		if let Some(video) = self.views.video.filter(|_| self.mode == Mode::Video) {
			more |= video.tick(ui, now);
		}
		more |= self.tick_facts(ui);
		self.sync_external(ui);
		if let Some(compare) = self.views.compare {
			more |= compare.with(ui, |ui, c| c.tick(ui)).unwrap_or(false);
		}
		more |= self.tick_disk_card(ui);
		if let Some(at) = self.disk.opening {
			if now - at >= SKELETON_MS {
				self.disk.opening = None;
				ui.add_class(self.frame.card, "skeleton-on");
			} else {
				more = true;
			}
		}
		if let Some((at, chip)) = self.head.updated {
			if now - at >= UPDATED_MS {
				self.head.updated = None;
				if ui.contains(chip) {
					ui.add_class(chip, "gone");
				}
			} else {
				more = true;
			}
		}
		more
	}

	/// Once the frame is laid out (the host's post-layout pass, `Doc::fit`):
	/// the rendered Markdown view lays its caret, selection and change
	/// marks over the text as this frame draws it
	/// ([`crate::markdown::MarkdownEditor::fit`]), and the toolbar gives
	/// way to the room this frame leaves it. Every host calls it each
	/// frame it calls [`Self::tick`], which forces no layout of its own.
	pub fn fit(&mut self, ui: &mut UiDocument, doc: Option<&Document>) {
		if let (Some(md), Some(doc)) = (
			self
				.views
				.markdown
				.filter(|_| self.mode == Mode::Rendered && self.kind != Kind::Markup),
			doc,
		) {
			md.with_view(ui, |ui, md| md.fit(ui, doc));
		}
		if let Some(pdf) = self.views.pdf.filter(|_| self.mode == Mode::Pdf) {
			pdf.with(ui, |ui, p| p.fit(ui));
		}
		if let Some(slides) = self.views.slides.filter(|_| self.mode == Mode::Slides) {
			slides.with(ui, |ui, s| s.fit(ui));
		}
		self.reclaim_focus(ui);
		self.fit_bar(ui);
	}

	/// Gives the shown view the keyboard when the toolbar control holding it
	/// was disabled or is out of this frame's layout: a control keeps focus
	/// while hidden, and typing would go nowhere.
	fn reclaim_focus(&mut self, ui: &mut UiDocument) {
		// On touch the text's focus raises the keyboard, which is the user's
		// to ask for.
		if self.touch.on {
			return;
		}
		let bar = self.head.bar;
		let Some(held) = ui.focused().filter(|&f| ui.ancestors(f).any(|a| a == bar)) else {
			return;
		};
		let shown = |node: NodeId| ui.rect_now(node).raw().w > 0.0;
		// A bar out of sight as a whole (a PiP strip) lost no control.
		if shown(bar) && (!shown(held) || ui.attr(held, "disabled").is_some()) {
			self.focus(ui);
		}
	}

	/// Relabels mounted controls after the host's keymap changes.
	pub fn refresh_keys(&mut self, ui: &mut UiDocument) {
		self.apply_chrome(ui);
		if let Some(data) = self.data().and_then(|h| h.view(ui)) {
			let outline = data.outline_handle();
			let rules = data.rules_handle();
			if let Some(outline) = outline {
				outline.with(ui, |ui, view| view.refresh_keys(ui));
			}
			if let Some(rules) = rules {
				rules.with(ui, |ui, view| view.refresh_keys(ui));
			}
		}
		self.refresh_status_keys(ui);
		self.patch_git_chip(ui);
	}

	fn save_keys(&self, ui: &UiDocument) -> Vec<Cow<'static, str>> {
		let keys = ui
			.context::<EditorPolicy>(self.root)
			.map(|p| p.save_keys)
			.unwrap_or(crate::host::default_save_keys);
		keys(ui, self.kind, self.mode)
	}

	fn sync_location_title(&self, ui: &mut UiDocument, status: &Status) {
		let keys = ui
			.context::<EditorPolicy>(self.root)
			.map(|p| p.location_keys)
			.unwrap_or(crate::host::default_location_keys);
		let title = shortcut_title(&status.path, &keys(ui, self.mode));
		ui.set_attr(self.head.loc, "title", title);
	}

	fn sync_history_titles(&self, ui: &mut UiDocument) {
		let keys = ui
			.context::<EditorPolicy>(self.root)
			.map(|p| p.history_keys)
			.unwrap_or(crate::host::default_history_keys);
		let back = shortcut_title(&tr!("file_toolbar.back"), &keys(ui, self.mode, false));
		let forward = shortcut_title(&tr!("file_toolbar.forward"), &keys(ui, self.mode, true));
		ui.set_attr(self.head.back, "title", back);
		ui.set_attr(self.head.forward, "title", forward);
	}

	fn sync_save_titles(&self, ui: &mut UiDocument, status: &Status) {
		let unsaved = status.dirty && !status.saving;
		if !unsaved && self.head.new_file.is_none() {
			return;
		}
		let keys = if status.read_only.is_some() {
			String::new()
		} else {
			stencil_kit::caps_label(&self.save_keys(ui), stencil_kit::shortcut_keymap())
		};
		if unsaved {
			ui.set_attr(
				self.head.loc_dot,
				"title",
				shortcut_title(&tr!("file_status.unsaved_hint"), &keys),
			);
		}
		if let Some(chip) = self.head.new_file {
			ui.set_attr(chip, "title", shortcut_title(&tr!("file_status.new_file_hint"), &keys));
		}
	}

	/// A rebind or mode switch can change whether Back, Forward, Save and the
	/// location field have a shortcut.
	fn refresh_status_keys(&mut self, ui: &mut UiDocument) {
		let Some(status) = &self.disk.shown else {
			return;
		};
		self.sync_history_titles(ui);
		self.sync_location_title(ui, status);
		self.sync_save_titles(ui, status);
		if !self.touch.on && matches!(status.bar, Bar::Deleted { .. }) {
			let failed = status.save_failed.clone();
			self.sync_bar(ui, status.bar, failed.as_ref());
		}
	}

	/// Applies the toolbar spec of the current kind and mode ([`chrome`]):
	/// the root's `data-kind`/`data-mode`, the view tools' visibility and
	/// the mode control (rebuilt when its options or the host's mode keys
	/// differ; else only its selection moves). A no-op while the spec and
	/// keys are the ones applied.
	pub(super) fn apply_chrome(&mut self, ui: &mut UiDocument) {
		if ui
			.context::<EditorPolicy>(self.root)
			.is_some_and(|p| p.waker.is_some())
		{
			self.waker = policy_waker(ui, self.root);
		}
		let mut spec = chrome(self.kind, self.mode, self.rendered);
		if matches!(self.kind, Kind::Model | Kind::Markup) && self.fed.binary {
			// A binary model or compressed markup file has no text buffer to show.
			spec.modes = &[];
		}
		if self.touch.on
			&& self.mode == Mode::Hex
			&& !self.fed.binary
			&& self.fed.hex_source.is_none()
		{
			// A text viewed as hex: the pill switches back to its text.
			spec.modes = match self.kind {
				Kind::Code => &[Mode::Hex, Mode::Text],
				Kind::Markdown
				| Kind::Vector
				| Kind::Markup
				| Kind::Diagram
				| Kind::Data
				| Kind::Manifest
				| Kind::Lockfile
				| Kind::Tasks
				| Kind::Rules => &[Mode::Hex, Mode::Source],
				_ => &[],
			};
		}
		if self.table {
			match (self.kind, self.mode) {
				(Kind::Code, Mode::Text | Mode::Table) => spec.modes = &[Mode::Table, Mode::Text],
				(Kind::Data, Mode::Outline | Mode::Source) => {
					spec.modes = &[Mode::Outline, Mode::Source, Mode::Table];
				},
				_ => {},
			}
		}
		if self.has_external_facts(ui) {
			spec.tools = true;
		}
		// The host's mode keys switch the view's own modes, not to its table.
		let keys = if spec.modes.contains(&Mode::Table) {
			""
		} else {
			crate::host::policy_mode_keys(ui, self.root)
		};
		let old = self.head.chrome.replace(spec);
		let keys_changed = self.head.mode_keys != keys;
		if keys_changed {
			keys.clone_into(&mut self.head.mode_keys);
		} else if old == Some(spec) {
			return;
		}
		if old.is_some_and(|old| old.kind != spec.kind || old.mode != spec.mode) {
			self.refresh_status_keys(ui);
		}
		ui.set_attr(self.root, "data-kind", kind_name(spec.kind));
		ui.set_attr(self.root, "data-mode", spec.mode.name());
		self.sync_contents_button(ui);
		ui.toggle_class(self.head.tools, "ed-off", !spec.tools);
		self.head.fitting.widths = None;
		self.sync_mode_toggle(ui, spec, &self.head.mode_keys);
		if let (Some(old), Some(seg)) = (old, self.head.seg)
			&& old.modes == spec.modes
			&& !keys_changed
		{
			seg.set_value(ui, spec.mode.name());
			return;
		}
		if let Some(old_seg) = self.head.seg.take() {
			ui.remove(old_seg.root);
		}
		if spec.modes.is_empty() {
			return;
		}
		let root = self.root;
		let mut seg = Segmented::<()>::default().value(spec.mode.name());
		for &mode in spec.modes {
			seg = if self.touch.on {
				// A thumb reads words: Preview | Source, Picture | Source.
				seg.option(mode.name(), touch_label(spec.kind, mode))
			} else {
				let title = shortcut_title(&mode_label(spec.kind, mode), &self.head.mode_keys);
				seg.icon_option(mode.name(), mode_icon(spec.kind, mode), title)
			};
		}
		let seg_root = ui.mount_component::<Segmented<()>>(self.head.modes, seg);
		let thumb = ui.children(seg_root)[0];
		let handle = SegmentedHandle { root: seg_root, thumb };
		ui.add_class(handle.root, "mode-seg");
		ui.set_attr(handle.root, "aria-label", tr!("file_toolbar.view"));
		ui.on_action::<stencil_kit::SegmentedAction>(seg_root, move |ui, action| {
			let stencil_kit::SegmentedAction::Select(value) = action;
			let Some(mode) = Mode::parse(value) else {
				return false;
			};
			ui.emit(root, EditorAction::Mode(mode));
			true
		});
		self.head.seg = Some(handle);
	}

	/// Syncs the folded mode control: one button switching to the mode
	/// not shown (`Show Source`, with the host's keys appended by
	/// [`shortcut_title`]), shown instead of the control when the block is
	/// narrow ([`fit::Step::Compact`]).
	pub(super) fn sync_mode_toggle(&self, ui: &mut UiDocument, spec: Chrome, keys: &str) {
		let root = self.root;
		let next = spec
			.modes
			.iter()
			.copied()
			.find(|&m| m != spec.mode)
			.map(|mode| {
				let label = show_mode_label(spec.kind, mode);
				let title = shortcut_title(&label, keys);
				(mode, label, title, mode_icon(spec.kind, mode))
			});
		ui!(patch ui, self.head.mode_t =>
			<span class="ed-mode-t">
				if let Some((next, label, title, ic)) = next {
					<button class="icon-btn" title={title} aria-label={label}
						on:pointerdown={|_, ev| ev.stop()}
						on:click={move |ui, _| { ui.emit(root, EditorAction::Mode(next)); }}>
						<i:{ic}/>
					</button>
				}
			</span>
		);
	}

	/// Syncs the card (skeleton, failure, metadata) and the load hairline.
	pub(super) fn sync_load(&mut self, ui: &mut UiDocument, status: &Status, now: f64) {
		ui.remove_class(self.frame.card, "skeleton-on");
		let (width, busy) = match status.load {
			Load::Opening => (0.0, true),
			Load::Loading { done, total } if total > 0 => {
				#[expect(clippy::cast_precision_loss, reason = "a percentage")]
				let pct = (done as f64 / total as f64 * 100.0).clamp(4.0, 100.0);
				(pct, true)
			},
			Load::Loading { .. } => (4.0, true),
			Load::Ready | Load::Failed(_) => (0.0, false),
		};
		ui.toggle_class(self.frame.prog, "on", busy);
		#[expect(clippy::cast_possible_truncation, reason = "a percentage")]
		let width = Length::Percent(width as f32);
		ui.style(self.frame.prog).set(P::Width, width);
		ui.toggle_class(self.root, "loading", busy && self.shows_skeleton());
		let mut content = CardContent::Empty;
		match &status.load {
			Load::Opening | Load::Loading { .. } if self.shows_skeleton() => {
				// Skeleton rows at the text's rhythm, shown only past the
				// delay so quick loads never flash it.
				self.disk.opening = Some(now);
				content = CardContent::Skeleton;
			},
			Load::Failed(failure) => {
				self.disk.opening = None;
				content = CardContent::Failed(failure, &status.path);
			},
			Load::Ready
				if matches!(self.kind, Kind::External | Kind::Unsupported)
					&& self.mode == Mode::Card =>
			{
				self.disk.opening = None;
				content = CardContent::Metadata { status, reason: None };
			},
			Load::Ready if self.mode == Mode::External => {
				self.disk.opening = None;
				if let Some(reason) = self
					.views
					.media
					.external()
					.and_then(|h| h.get(ui)?.unavailable())
					.map(str::to_owned)
				{
					self.render_card(ui, CardContent::Metadata { status, reason: Some(&reason) });
					return;
				}
			},
			_ => self.disk.opening = None,
		}
		self.render_card(ui, content);
	}

	/// Whether the loading state shows skeleton rows (text) rather than a
	/// quiet card (images show their own placeholder).
	pub(super) const fn shows_skeleton(&self) -> bool {
		self.mode.is_text() || matches!(self.mode, Mode::Hex)
	}

	/// Renders the card container (`Empty`, `Skeleton`, `Failed`, or
	/// `Metadata`).
	pub(super) fn render_card(&self, ui: &mut UiDocument, content: CardContent<'_>) {
		const WIDTHS: [f32; 12] =
			[62.0, 48.0, 71.0, 35.0, 0.0, 58.0, 44.0, 66.0, 27.0, 53.0, 0.0, 40.0];
		let root = self.root;
		let skeleton = matches!(content, CardContent::Skeleton);
		let shown = !matches!(content, CardContent::Empty);
		let failed = if let CardContent::Failed(failure, path) = content {
			let (title, actions) = failure_text(failure, path);
			// The title already says what a missing file or a folder is.
			let detail = (!matches!(failure.kind, FailureKind::NotFound | FailureKind::IsDirectory))
				.then_some(failure.detail.as_str());
			let buttons = actions
				.into_iter()
				.filter_map(|(label, action, quiet)| match action {
					FileAction::OpenOutside if self.touch.on => {
						Some((tr!("file_actions.open_in"), FileAction::Share, quiet))
					},
					FileAction::Reveal if self.touch.on => None,
					_ => Some((label, action, quiet)),
				});
			Some((title, detail, buttons))
		} else {
			None
		};
		let mut metadata = NodeId::default();
		ui!(patch ui, self.frame.card =>
			<div class="ed-card" class:on={shown} class:skeleton={skeleton}>
				if skeleton {
					for i in 0..WIDTHS.len(), key = i {
						<div class="ed-skel"/>
					}
				} else if let Some((title, detail, buttons)) = failed {
					<div class="ed-err" role="alert">
						<span class="ed-err-ic"><i:warn/></span>
						<div class="ed-err-t">{title}</div>
						if let Some(detail) = detail {
							<div class="ed-err-s">{detail}</div>
						}
						<div class="ed-err-row">
							for (i, (label, action, quiet)) in buttons.enumerate(), key = i {
								<button class="btn sm" class:quiet={quiet}
									on:click={move |ui, _| ui.emit(root, EditorAction::File(action))}>
									{label}
								</button>
							}
						</div>
					</div>
				} else if let CardContent::Metadata { .. } = content {
					<div ref={&mut metadata} class="ed-meta"/>
				}
			</div>
		);
		if skeleton {
			for (i, w) in WIDTHS.into_iter().enumerate() {
				let row = ui.children(self.frame.card)[i];
				ui.style(row).var("--w", Length::Percent(w));
			}
		} else if let CardContent::Metadata { status, reason } = content {
			self.render_metadata_card(ui, metadata, status, reason);
		}
	}

	/// The metadata card of a file no view here shows (`reason`: why the
	/// platform's reader or player cannot show it here).
	fn render_metadata_card(
		&self,
		ui: &mut UiDocument,
		metadata: NodeId,
		status: &Status,
		reason: Option<&str>,
	) {
		let root = self.root;
		let path = Path::new(&status.path);
		let name = path
			.file_name()
			.map_or_else(|| status.path.clone(), |n| n.to_string_lossy().into_owned());
		let (_, mut rows) = crate::facts::default_rows(path, status.size, status.modified.as_deref());
		let sheet = self.facts.sheet.as_ref();
		if let Some(kind) = sheet.and_then(|s| s.kind.as_deref())
			&& let Some(first) = rows.first_mut()
		{
			kind.clone_into(&mut first.value);
		}
		if let Some(sheet) = sheet {
			rows.extend(sheet.rows.iter().cloned());
		}
		let note: Cow<'static, str> = match reason {
			Some(reason) if !reason.is_empty() && self.touch.on => {
				tr!("file_metadata.phone_reason", reason = reason.trim_end_matches('.')).into()
			},
			Some(reason) if !reason.is_empty() => {
				tr!("file_metadata.desktop_reason", reason = reason.trim_end_matches('.')).into()
			},
			_ => match sheet.and_then(|s| s.note.as_deref()) {
				Some(note) => Cow::Owned(note.to_owned()),
				None if self.touch.on => tr!("file_metadata.phone_unavailable"),
				None if self.kind == Kind::External => tr!("file_metadata.external"),
				None => tr!("file_metadata.no_preview"),
			},
		};
		let opens_disassembler = ui
			.context::<EditorPolicy>(root)
			.is_some_and(|p| p.opens_disassembler);
		let disasm = !self.touch.on
			&& opens_disassembler
			&& self.kind == Kind::Unsupported
			&& sheet.is_some_and(|s| s.executable);
		let preview = sheet.and_then(|s| s.text_preview.as_deref());
		let cover_art = self.facts.cover;
		let mut cover_node = NodeId::default();
		let mut dl = NodeId::default();
		ui!(patch ui, metadata =>
			<div class="ed-meta">
				if cover_art.is_some() {
					<div ref={&mut cover_node} class="ed-meta-cover"/>
				} else {
					<span class="ed-meta-ic"><i:file/></span>
				}
				<div class="ed-meta-t">{name}</div>
				<dl ref={&mut dl} class="ed-meta-dl"/>
				if let Some(preview) = preview {
					<pre class="ed-meta-pre">{preview.to_owned()}</pre>
				}
				<div class="ed-meta-note">{note}</div>
				if self.touch.on {
					<div class="ed-err-row">
						<button class="btn ed-ph-open tp-press tp-btn" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Share))}>{tr!("file_actions.open_in")}</button>
						<button class="btn quiet tp-press tp-btn" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::ViewAsHex))}>{tr!("file_actions.view_as_hex")}</button>
					</div>
				} else if disasm {
					<div class="ed-err-row">
						<button class="btn sm" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::OpenInDisassembler))}>{"Open in Disassembler"}</button>
						<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::OpenOutside))}>{tr!("file_actions.open_in_default_app")}</button>
						<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Reveal))}>{tr!("file_actions.reveal")}</button>
						<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::ViewAsHex))}>{tr!("file_actions.view_as_hex")}</button>
					</div>
				} else {
					<div class="ed-err-row">
						<button class="btn sm" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::OpenOutside))}>{tr!("file_actions.open_in_default_app")}</button>
						<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Reveal))}>{tr!("file_actions.reveal")}</button>
						<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::ViewAsHex))}>{tr!("file_actions.view_as_hex")}</button>
					</div>
				}
			</div>
		);
		if let Some((key, size)) = cover_art {
			ui.set_painted(cover_node, crate::facts::CoverPaint { key, size });
		}
		patch_dl_rows(ui, dl, rows.iter().map(|r| (r.label.as_str(), r.value.as_str())));
	}

	/// Whether External, Audio or Video mode is actively showing media and has
	/// extracted facts to offer behind its toolbar `ⓘ` button.
	pub(super) fn has_external_facts(&self, ui: &UiDocument) -> bool {
		let active = match self.mode {
			Mode::External => self
				.views
				.media
				.external()
				.and_then(|h| h.get(ui)?.unavailable())
				.is_none(),
			Mode::Audio | Mode::Video => true,
			_ => false,
		};
		active
			&& self
				.facts
				.sheet
				.as_ref()
				.is_some_and(|s| !s.rows.is_empty() || s.cover.is_some())
	}

	/// Starts background facts extraction from in-memory `bytes` if not already
	/// running for the same bytes.
	pub(super) fn start_facts_bytes(&mut self, bytes: &Arc<[u8]>) {
		if crate::facts::PROVIDERS.is_empty() {
			return;
		}
		if let FactsSource::Bytes(prev) = &self.facts.source
			&& Arc::ptr_eq(prev, bytes)
		{
			return;
		}
		self.facts.source = FactsSource::Bytes(Arc::clone(bytes));
		self.facts.handle = Some(crate::facts::spawn_bytes(
			std::path::PathBuf::from(self.shown_path()),
			Arc::clone(bytes),
			self.waker.clone(),
		));
	}

	/// Starts background facts extraction from a paged
	/// [`crate::hex::ByteSource`].
	pub(super) fn start_facts_pages(&mut self, source: &Arc<dyn crate::hex::ByteSource>) {
		if crate::facts::PROVIDERS.is_empty() {
			return;
		}
		if let FactsSource::Pages(prev) = &self.facts.source
			&& Arc::ptr_eq(prev, source)
		{
			return;
		}
		self.facts.source = FactsSource::Pages(Arc::clone(source));
		self.facts.handle = Some(crate::facts::spawn_pages(
			std::path::PathBuf::from(self.shown_path()),
			Arc::clone(source),
			self.waker.clone(),
		));
	}

	/// Starts background facts extraction from a text `doc` (for text-based
	/// `Kind::Unsupported` files such as `.ics`, `.vcf`, `.pem` shown in Card
	/// mode).
	pub(super) fn start_facts_text(&mut self, doc: &Document) {
		if crate::facts::PROVIDERS.is_empty() {
			return;
		}
		if matches!(self.facts.source, FactsSource::Text(v) if v == doc.version) {
			return;
		}
		self.facts.source = FactsSource::Text(doc.version);
		let path = std::path::PathBuf::from(self.shown_path());
		#[cfg(not(target_arch = "wasm32"))]
		if doc.meta.lossy && path.is_file() {
			self.facts.handle = Some(crate::facts::spawn_local(path, self.waker.clone()));
			return;
		}
		let raw: Vec<u8> = stencil_textbuf::encoding::encode(&doc.text, &doc.meta.stored)
			.flat_map(|chunk| chunk.into_owned())
			.collect();
		self.facts.handle = Some(crate::facts::spawn_bytes(path, Arc::from(raw), self.waker.clone()));
	}

	/// Starts background facts extraction from a local file path (for External
	/// mode media on native targets).
	#[cfg(not(target_arch = "wasm32"))]
	pub(super) fn start_facts_local(&mut self, path: &Path) {
		if crate::facts::PROVIDERS.is_empty() {
			return;
		}
		if let FactsSource::Local(prev) = &self.facts.source
			&& prev.as_path() == path
		{
			return;
		}
		self.facts.source = FactsSource::Local(path.to_path_buf());
		self.facts.handle = Some(crate::facts::spawn_local(path.to_path_buf(), self.waker.clone()));
	}

	/// Drains the background facts worker, uploading cover art and updating the
	/// metadata card and External `ⓘ` button when facts arrive.
	pub(super) fn tick_facts(&mut self, ui: &mut UiDocument) -> bool {
		let Some(handle) = &self.facts.handle else {
			return false;
		};
		let mut out = None;
		let done = handle.drain(|item| out = Some(item));
		match out {
			Some(Some(output)) => {
				self.facts.handle = None;
				self.apply_facts_output(ui, output);
				false
			},
			Some(None) => {
				self.facts.handle = None;
				false
			},
			None if done => {
				self.facts.handle = None;
				false
			},
			None => {
				#[cfg(wasm)]
				work::drive(ui);
				true
			},
		}
	}

	/// Applies a finished [`crate::facts::FactsOutput`] to the view.
	pub(super) fn apply_facts_output(
		&mut self,
		ui: &mut UiDocument,
		output: crate::facts::FactsOutput,
	) {
		if let Some((old_key, _)) = self.facts.cover.take() {
			ui.release_image_for(self.root, old_key);
		}
		if let Some(bmp) = output.cover {
			let key = ui.add_mipmapped_image_for(self.root, gfx::ImageData {
				width:  bmp.width,
				height: bmp.height,
				format: gfx::ImageFormat::Rgba8Premul,
				bytes:  bmp.pixels,
			});
			let size = Size::new(bmp.width as f32, bmp.height as f32);
			self.facts.cover = Some((key, size));
		}
		self.facts.sheet = Some(output.sheet);
		self.refresh_facts_ui(ui);
	}

	/// Refreshes the metadata card (if shown) and the External `ⓘ` button.
	fn refresh_facts_ui(&mut self, ui: &mut UiDocument) {
		if let Some(status) = self.disk.shown.clone()
			&& status.load == Load::Ready
		{
			let card_mode =
				matches!(self.kind, Kind::External | Kind::Unsupported) && self.mode == Mode::Card;
			let unavail = (self.mode == Mode::External)
				.then(|| {
					self
						.views
						.media
						.external()
						.and_then(|h| h.get(ui)?.unavailable())
						.map(str::to_owned)
				})
				.flatten();
			if card_mode || unavail.is_some() {
				self.render_card(ui, CardContent::Metadata {
					status: &status,
					reason: unavail.as_deref(),
				});
			}
		}
		self.sync_facts_info_btn(ui);
		self.apply_chrome(ui);
	}

	/// Shows or hides the External `ⓘ` toolbar button in `self.head.tools`.
	pub(super) fn sync_facts_info_btn(&mut self, ui: &mut UiDocument) {
		if self.has_external_facts(ui) {
			let root = self.root;
			let btn = *self.facts.info_btn.get_or_insert_with(|| {
				let btn = IconButton::default()
					.icon(Icon::Info)
					.title(tr!("media_common.info_hint"))
					.mount_in(ui, self.head.tools);
				ui.add_class(btn, "ed-info-btn");
				ui.set_attr(btn, "aria-expanded", "false");
				ui.on(btn, EventKind::PointerDown, |_, ev| ev.stop());
				ui.on(btn, EventKind::Click, move |ui, _| {
					toggle_facts_popover(ui, root);
				});
				self.head.fitting.widths = None;
				btn
			});
			ui.remove_class(btn, "ed-off");
		} else {
			self.close_facts_info(ui);
			if let Some(btn) = self.facts.info_btn {
				ui.add_class(btn, "ed-off");
			}
		}
	}

	/// Opens or closes the External `ⓘ` facts popover; returns `(popover,
	/// button)` when opened so the caller can register top-layer light-dismiss.
	pub(super) fn toggle_facts_info(
		&mut self,
		ui: &mut UiDocument,
	) -> Option<(NodeId, Option<NodeId>)> {
		if self.facts.popover.is_some() {
			self.close_facts_info(ui);
			return None;
		}
		let sheet = self.facts.sheet.as_ref()?;
		let path = self.shown_path();
		let title = Path::new(&path)
			.file_name()
			.map_or_else(|| path.clone(), |n| n.to_string_lossy().into_owned());
		let pop = ui.create(stencil_ui::Tag::Div);
		ui.append(self.frame.body, pop);
		let mut cover = NodeId::default();
		let mut dl = NodeId::default();
		let cover_art = self.facts.cover;
		ui!(patch ui, pop =>
			<div class="ed-info ed-facts-info" role="dialog" aria-label={tr!("file_metadata.info_dialog")}>
				if cover_art.is_some() {
					<div ref={&mut cover} class="ed-meta-cover"/>
				}
				<div class="ed-info-t">{title}</div>
				<dl ref={&mut dl} class="ed-info-dl"/>
			</div>
		);
		if let Some((key, size)) = cover_art {
			ui.set_painted(cover, crate::facts::CoverPaint { key, size });
		}
		patch_dl_rows(
			ui,
			dl,
			sheet
				.rows
				.iter()
				.map(|r| (r.label.as_str(), r.value.as_str())),
		);
		self.facts.popover = Some(pop);
		if let Some(btn) = self.facts.info_btn {
			ui.set_attr(btn, "aria-expanded", "true");
			ui.add_class(btn, "on");
		}
		Some((pop, self.facts.info_btn))
	}

	/// Closes the External `ⓘ` popover if open.
	pub(super) fn close_facts_info(&mut self, ui: &mut UiDocument) {
		if let Some(pop) = self.facts.popover.take()
			&& ui.contains(pop)
		{
			ui.hide_top_layer(pop);
			ui.remove(pop);
		}
		if let Some(btn) = self.facts.info_btn
			&& ui.contains(btn)
		{
			ui.set_attr(btn, "aria-expanded", "false");
			ui.remove_class(btn, "on");
		}
	}

	/// Releases facts state, cover art upload and popover when resetting the
	/// view.
	pub(super) fn clear_facts(&mut self, ui: &mut UiDocument) {
		self.close_facts_info(ui);
		if let Some(btn) = self.facts.info_btn.take()
			&& ui.contains(btn)
		{
			ui.remove(btn);
		}
		self.facts.handle = None;
		self.facts.sheet = None;
		self.facts.source = FactsSource::None;
		if let Some((key, _)) = self.facts.cover.take() {
			ui.release_image_for(self.root, key);
		}
	}

	/// Syncs the conflict, deleted and save-failed bars.
	pub(super) fn sync_bar(&mut self, ui: &mut UiDocument, bar: Bar, failed: Option<&SaveFailed>) {
		ui.toggle_class(self.root, "barred", bar != Bar::None || failed.is_some());
		let root = self.root;
		let desktop_bar = if self.touch.on { Bar::None } else { bar };
		let save_keys = if matches!(desktop_bar, Bar::Deleted { .. }) {
			self.save_keys(ui)
		} else {
			Vec::new()
		};
		let disk_card = self.prepare_disk_card(if self.touch.on { bar } else { Bar::None });
		let mut disk_note = NodeId::default();
		let has_conflict = matches!(disk_card, Some((Bar::Conflict, _)));
		ui!(patch ui, self.frame.bars =>
			<div class="ed-bars">
				if let Some(failed) = failed {
					<div class="ed-conflict failed" role="alert">
						<span class="ed-bar-ic"><i:warn/></span>
						<span class="ed-bar-t">{tr!("file_failure.save")}</span>
						<span class="ed-bar-d">{failed.message.clone()}</span>
						<span class="ed-sp"/>
						<span>
							if failed.missing_parent {
								<button class="btn sm" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::CreateFolders))}>{tr!("file_actions.create_folders")}</button>
							} else {
								<button class="btn sm" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Retry))}>{tr!("file_actions.retry")}</button>
							}
						</span>
						<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::SaveAs))}>{tr!("file_actions.save_as")}</button>
					</div>
				}
				if let Some((card_bar, note_text)) = disk_card {
					match card_bar {
						Bar::Conflict => {
							<div class="ed-disk-card" role="alert">
								<span class="ed-dc-ic"><i:warn/></span>
								<div class="ed-dc-text">
									<div class="ed-dc-t">{tr!("file_disk.conflict_title")}</div>
									<div ref={&mut disk_note} class="ed-dc-d">{note_text}</div>
								</div>
								<div class="ed-dc-acts">
									<button class="ed-dc-btn tp-press tp-btn" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Compare))}>{tr!("file_actions.compare")}</button>
									<button class="ed-dc-btn tp-press tp-btn" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::KeepMine))}>{tr!("file_actions.keep_mine")}</button>
									<button class="ed-dc-btn primary tp-press tp-btn" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::UseDisk))}>{tr!("file_actions.use_disk")}</button>
								</div>
							</div>
						},
						Bar::Deleted { dirty } => {
							<div class="ed-disk-card deleted" role="alert">
								<span class="ed-dc-ic"><i:warn/></span>
								<div class="ed-dc-text">
									<div class="ed-dc-t">{tr!("file_disk.deleted_title")}</div>
									<div class="ed-dc-d">{if dirty { tr!("file_disk.deleted_dirty") } else { tr!("file_disk.deleted_clean") }}</div>
								</div>
								<div class="ed-dc-acts">
									<button class="ed-dc-btn tp-press tp-btn" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Close))}>{tr!("file_actions.close")}</button>
									<button class="ed-dc-btn primary tp-press tp-btn" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Recreate))}>{tr!("file_actions.save_to_recreate")}</button>
								</div>
							</div>
						},
						Bar::None => {},
					}
				}
				match desktop_bar {
					Bar::None => {},
					Bar::Conflict => {
						<div class="ed-conflict" role="alert">
							<span class="ed-bar-ic"><i:warn/></span>
							<span class="ed-bar-t">{tr!("file_disk.conflict_bar")}</span>
							<span class="ed-sp"/>
							<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Compare))}>{tr!("file_actions.compare")}</button>
							<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::KeepMine))}>{tr!("file_actions.keep_mine")}</button>
							<button class="btn sm" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::UseDisk))}>{tr!("file_actions.use_disk_version")}</button>
						</div>
					},
					Bar::Deleted { dirty } => {
						<div class="ed-conflict deleted" role="alert">
							<span class="ed-bar-ic"><i:trash/></span>
							<span class="ed-bar-t">{tr!("file_disk.deleted_bar")}</span>
							<span class="ed-sp"/>
							<span>
								<button class="btn sm" class:quiet={!dirty} on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Recreate))}>
									{tr!("file_actions.recreate")}
									if !save_keys.is_empty() {
										<Kbds keys={&save_keys}/>
									}
								</button>
							</span>
							<button class="btn sm quiet" on:click={move |ui, _| ui.emit(root, EditorAction::File(FileAction::Close))}>{tr!("file_actions.close")}</button>
						</div>
					},
				}
			</div>
		);
		self.disk.card.set_note(has_conflict.then_some(disk_note));
	}

	/// Syncs the toolbar chips; returns the "Updated from disk" chip when
	/// it was mounted now.
	fn sync_chips(&mut self, ui: &mut UiDocument, status: &Status) -> Option<NodeId> {
		let root = self.root;
		let mut new_chip = NodeId::default();
		let mut ro_chip = NodeId::default();
		let mut updated_chip = NodeId::default();
		ui!(patch ui, self.head.chips =>
			<span class="ed-chips">
				if let Some(reason) = &status.read_only {
					<Chip ref={&mut ro_chip} props={Chip::default()
						.class("ed-chip lock")
						.icon(Icon::Lock)
						.title(reason.clone())}/>
				}
				if status.new_file {
					<Chip ref={&mut new_chip} props={Chip::default()
						.class("ed-chip")
						.label(tr!("file_status.new_file"))}/>
				}
				if let Some(name) = &status.fallback {
					<button class="ed-chip warn" on:click={move |ui, ev| encoding_menu(ui, root, ev)}>
						<Chip props={Chip::default()
							.tone(ChipTone::Warning)
							.label(tr!("file_status.opened_as", name = name.as_str()))
							.title(tr!("file_status.opened_as_hint"))}/>
						<i:chev/>
					</button>
				}
				if let Some(reason) = &status.large {
					<Chip props={Chip::default()
						.class("ed-chip")
						.label(tr!("file_status.large_file"))
						.title(reason.clone())}/>
				}
				if status.restored {
					<Chip props={Chip::default()
						.class("ed-chip accent")
						.tone(ChipTone::Accent)
						.label(tr!("file_status.restored"))
						.title(tr!("file_status.restored_hint"))}/>
				}
				if status.updated {
					<Chip ref={&mut updated_chip} props={Chip::default()
						.class("ed-chip updated")
						.label(tr!("file_status.updated"))}/>
				}
			</span>
		);
		self.head.new_file = status.new_file.then_some(new_chip);
		if status.read_only.is_some() {
			ui.set_attr(ro_chip, "role", "img");
			ui.set_attr(ro_chip, "aria-label", tr!("file_status.read_only"));
		}
		status.updated.then_some(updated_chip)
	}
}

pub(super) enum CardContent<'a> {
	Empty,
	Skeleton,
	Failed(&'a Failure, &'a str),
	Metadata { status: &'a Status, reason: Option<&'a str> },
}

fn patch_dl_rows<'a>(
	ui: &mut UiDocument,
	dl: NodeId,
	rows: impl Iterator<Item = (&'a str, &'a str)>,
) {
	let entries: Vec<(NodeId, (usize, bool), String)> = rows
		.enumerate()
		.flat_map(|(i, (label, value))| {
			[(dl, (i, false), label.to_owned()), (dl, (i, true), value.to_owned())]
		})
		.collect();
	ui.reconcile_children(
		dl,
		entries,
		|ui, _parent, &(_i, is_dd), text| {
			let node = ui.create(if is_dd {
				stencil_ui::Tag::Dd
			} else {
				stencil_ui::Tag::Dt
			});
			ui.append_text(node, text);
			node
		},
		|ui, node, _key, text| {
			ui.set_text(node, text);
		},
	);
}

/// Opens or closes block `root`'s External `ⓘ` facts popover, wiring
/// top-layer light-dismiss when opened.
fn toggle_facts_popover(ui: &mut UiDocument, root: NodeId) {
	let opened = FileHandle::from_root(root)
		.with_view(ui, |ui, view| view.toggle_facts_info(ui))
		.flatten();
	if let Some((pop, btn)) = opened {
		ui.show_top_layer(
			pop,
			stencil_ui::top_layer::LayerTier::Popover,
			stencil_ui::top_layer::InputTrap::None,
		);
		if let Some(btn) = btn {
			ui.set_layer_anchor(
				pop,
				Some(stencil_ui::top_layer::AnchorPlacement {
					anchor: stencil_ui::top_layer::Anchor::Node(btn),
					prefer: stencil_ui::placement::Side::Below,
					gap:    4.0,
					margin: 8.0,
				}),
			);
		}
		ui.set_layer_light_dismiss(pop, btn);
		ui.on(pop, EventKind::Dismiss, move |ui, ev| {
			if ev.target == pop {
				ev.prevent();
				FileHandle::from_root(root).with_view(ui, |ui, view| {
					view.close_facts_info(ui);
				});
			}
		});
	}
}
