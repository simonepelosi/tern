//! Showing the file: the views by mode, editing, positions, focus and compare.

use std::rc::Rc;

use super::*;

impl FileView {
	/// Puts the caret at the start of the text view's top line and gives
	/// it the keyboard: the pill's Edit.
	pub fn begin_edit(&mut self, ui: &mut UiDocument, doc: &Document) {
		if let Some(at) = self.position(ui, doc) {
			let caret = stencil_textbuf::Selection::caret(at.top);
			self.restore(ui, Some(doc), Position { selection: caret, ..at });
		}
		self.focus(ui);
		self.sync_touch(ui);
	}

	/// Opens the shown view's find bar (the pill's Find): with its replace
	/// row in an editable text.
	pub fn open_find(&mut self, ui: &mut UiDocument, doc: Option<&Document>) {
		match self.mode {
			Mode::Rendered if self.kind != Kind::Markup => {
				if let (Some(md), Some(doc)) = (self.views.markdown, doc) {
					md.with_view(ui, |ui, md| md.open_find(ui, doc, false));
				}
			},
			Mode::Hex => {
				if let Some(hex) = self.views.hex {
					hex.with(ui, |ui, hex| hex.open_find(ui));
				}
			},
			Mode::Table => {
				if let Some(table) = self.views.csv {
					table.with(ui, |ui, table| table.open_find(ui));
				}
			},
			Mode::Pdf => {
				if let Some(pdf) = self.views.pdf {
					pdf.with(ui, |ui, pdf| pdf.open_find(ui));
				}
			},
			Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules => {
				if let Some(data) = self.views.data {
					data.with(ui, |ui, data| data.open_find(ui));
				}
			},
			_ => {},
		}
	}

	/// The shown view's find bar while it is open
	/// ([`stencil_code::find::FindBar::open_root`]). The filters of tables and
	/// data views are no bars.
	pub fn find_bar(&self, ui: &UiDocument) -> Option<NodeId> {
		match self.mode {
			Mode::Text | Mode::Source => self.views.code?.view(ui)?.find_bar(),
			Mode::Rendered => self.views.markdown?.view(ui)?.find_bar(),
			Mode::Hex => self.views.hex?.get(ui)?.find_bar(),
			Mode::Pdf => self.views.pdf?.get(ui)?.find_bar(),
			_ => None,
		}
	}

	/// Applies the host's text settings to the text views (now, and to
	/// views mounted later).
	pub fn set_prefs(&mut self, ui: &mut UiDocument, doc: Option<&Document>, prefs: Prefs) {
		if self.prefs.as_ref() == Some(&prefs) {
			return;
		}
		let editing_changed = self.markdown_editing() != prefs.markdown_editing;
		if let (Some(code), Some(doc)) = (self.views.code, doc) {
			code.with_view(ui, |ui, code| apply_prefs(ui, code, doc, &prefs, self.kind));
		}
		if let Some(md) = self.views.markdown {
			md.with_view(ui, |ui, md| {
				md.set_cursor(ui, prefs.cursor);
				md.set_ime(ui, prefs.ime);
				md.set_math_input(prefs.math_input);
				if let Some(doc) = doc {
					md.set_editable(ui, prefs.markdown_editing && !doc.read_only());
				}
			});
		}
		if let Some(hex) = self.views.hex {
			hex.with(ui, |ui, hex| hex.set_font(ui, prefs.font));
		}
		let had_git = self.text_bases().is_some();
		self.prefs = Some(prefs);
		if let Some(doc) = doc
			&& had_git != self.text_bases().is_some()
		{
			self.feed_git(ui, doc);
		}
		if editing_changed && self.touch.on && self.mode == Mode::Rendered {
			self.sync_touch(ui);
		}
	}

	pub(super) fn markdown_editing(&self) -> bool {
		self.prefs.as_ref().is_none_or(|p| p.markdown_editing)
	}

	/// Shows `doc` (text kinds; `None` until its metadata arrived) in the
	/// current mode. Cheap when nothing changed: views replay only the
	/// document's changes since the version they show.
	pub fn show(&mut self, ui: &mut UiDocument, doc: Option<&Document>) {
		self.show_as(ui, doc, None);
	}

	/// [`Self::show`] with `doc`'s Markdown read ahead
	/// ([`crate::markdown::Parsed`], parsed off the UI thread from the text
	/// `doc` holds): a rendered view showing for the first time takes the
	/// parsed tree instead of parsing the text here. Any other mode, and a
	/// view already showing, ignore it.
	pub fn show_parsed(
		&mut self,
		ui: &mut UiDocument,
		doc: &Document,
		parsed: crate::markdown::Parsed,
	) {
		self.show_as(ui, Some(doc), Some(parsed));
	}

	/// [`Self::show`], a rendered view's first text taken from `parsed`
	/// when the host read it ahead.
	pub(super) fn show_as(
		&mut self,
		ui: &mut UiDocument,
		doc: Option<&Document>,
		parsed: Option<crate::markdown::Parsed>,
	) {
		let _span = tracing::trace_span!("file_show", mode = ?self.mode).entered();
		self.apply_chrome(ui);
		self.sync_views(ui);
		let Some(doc) = doc else {
			return;
		};
		if self.fed.binary {
			self.fed.binary = false;
			self.head.chrome = None;
			self.apply_chrome(ui);
		}
		if self.mode == Mode::Card {
			self.start_facts_text(doc);
		}
		let root = self.root;
		match self.mode {
			Mode::Model => self.show_model_text(ui, doc),
			Mode::Document => self.show_document_text(ui, doc),
			Mode::Rendered if self.kind == Kind::Markup => {
				let name = self.shown_path();
				let waker = self.waker.clone();
				self.ensure_markup(ui).show_text(ui, doc, &name, &waker);
			},
			Mode::Rendered => {
				let (body, waker) = (self.frame.body, self.waker.clone());
				let source = Rc::clone(&self.source);
				let fresh = self.views.markdown.is_none();
				let md = *self.views.markdown.get_or_insert_with(|| {
					crate::markdown::MarkdownHandle::mount(ui, body, source, waker)
				});
				let git_bases = if fresh {
					self.text_bases().cloned()
				} else {
					None
				};
				let prefs = self.prefs.as_ref();
				let editable = self.markdown_editing() && !doc.read_only();
				let touch_on = self.touch.on;
				let pending = self.fed.pending_anchor.take();
				md.with_view(ui, |ui, md| {
					if git_bases.is_some() {
						md.set_git_bases(git_bases);
					}
					if fresh && let Some(prefs) = prefs {
						md.set_cursor(ui, prefs.cursor);
						md.set_ime(ui, prefs.ime);
						md.set_math_input(prefs.math_input);
					}
					if fresh {
						md.set_touch(ui, touch_on);
					}
					md.set_editable(ui, editable);
					match parsed {
						Some(parsed) => md.show_parsed(ui, doc, parsed),
						None => md.show(ui, doc),
					}
					if let Some((at, y, sel)) = pending {
						if let Some(sel) = sel {
							md.take_selection(sel);
						}
						md.set_anchor(ui, doc, crate::markdown::Anchor { offset: at, y });
					}
				});
			},
			Mode::Text | Mode::Source => {
				let fresh = self.views.code.is_none();
				let (kind, prefs) = (self.kind, self.prefs.clone());
				let pending = self.fed.pending_anchor.take();
				let git = if fresh {
					self.text_bases().cloned()
				} else {
					None
				};
				let blame = if fresh && !self.git.blame.is_empty() {
					Some(self.git.blame.clone())
				} else {
					None
				};
				let atoms = if fresh && !self.atoms.is_empty() {
					Some(self.atoms.clone())
				} else {
					None
				};
				let code = self.ensure_code(ui);
				code.with_view(ui, |ui, code| {
					if fresh && let Some(prefs) = prefs.as_ref() {
						apply_prefs(ui, code, doc, prefs, kind);
					}
					if let Some(atoms) = atoms {
						code.set_atoms(ui, doc, atoms);
					}
					if git.is_some() {
						code.set_git_bases(ui, doc, git);
					}
					if let Some(blame) = blame {
						code.set_blame(ui, blame);
					}
					code.show(ui, doc);
					if let Some((at, y, sel)) = pending {
						// The caret lands now, laid out or not, so keys typed
						// before the first layout go where it was carried to.
						if let Some(sel) = sel {
							code.set_selections(ui, doc, stencil_textbuf::Selections::single(sel));
							// The toolbar's facts follow the caret carried over.
							ui.after_for(root, 0.0, move |ui| {
								ui.emit(root, EditorAction::SelectionSynced);
							});
						}
						// A view not laid out yet scrolls there at its first
						// tick after layout.
						code.place(ui, doc, at, y);
					}
				});
				if self.kind == Kind::Vector && self.mode == Mode::Source {
					// The drawing beside the source follows once edits rest.
					let first = self.views.media.image().is_none();
					self.ensure_image(ui);
					if first {
						self.redraw_svg(ui, doc);
					} else if self.fed.svg_seen != Some(doc.version) && self.fed.svg_since.is_none() {
						self.fed.svg_since = Some(ui.now);
					}
				}
				if self.kind == Kind::Diagram && self.mode == Mode::Source && !self.touch.on {
					// The diagram preview beside the source follows once edits rest.
					let loaded = self
						.disk
						.shown
						.as_ref()
						.is_none_or(|s| s.load == Load::Ready);
					if loaded {
						let first = self.views.diagram.is_none();
						let name = self.shown_path();
						if first {
							self.ensure_diagram(ui).show(ui, doc, &name);
							self.fed.diagram_since = None;
						} else if self
							.views
							.diagram
							.as_ref()
							.is_some_and(|d| d.needs_update(doc, &name))
							&& self.fed.diagram_since.is_none()
						{
							self.fed.diagram_since = Some(ui.now);
						}
					}
				}
			},
			Mode::Diagram => {
				let loaded = self
					.disk
					.shown
					.as_ref()
					.is_none_or(|s| s.load == Load::Ready);
				if loaded {
					let name = self.shown_path();
					self.ensure_diagram(ui).show(ui, doc, &name);
					self.fed.diagram_since = None;
				}
			},
			Mode::Image if self.kind == Kind::Vector => {
				self.ensure_image(ui);
				if self.fed.svg_seen != Some(doc.version) {
					self.redraw_svg(ui, doc);
				}
			},
			Mode::Hex if self.fed.hex_seen != Some(doc.version) => {
				// Text viewed as hex: its bytes as they would be saved.
				let span = tracing::debug_span!("encode_for_hex", bytes = doc.text.len()).entered();
				let bytes: Vec<u8> = stencil_textbuf::encoding::encode(&doc.text, &doc.meta.stored)
					.flat_map(|chunk| chunk.into_owned())
					.collect();
				drop(span);
				self.fed.hex_seen = Some(doc.version);
				self.fed.hex_source = None;
				let waker = self.waker.clone();
				let font = self.prefs.as_ref().map(|p| p.font);
				let hex = self.ensure_hex(ui);
				hex.with(ui, |ui, hex| {
					if let Some(font) = font {
						hex.set_font(ui, font);
					}
					hex.set_bytes(ui, Arc::from(bytes), waker);
				});
			},
			Mode::Table if self.touch.on => {
				let sep =
					crate::table::separator(self.disk.shown.as_ref().map_or("", |s| s.path.as_str()));
				let body = self.frame.body;
				let end = self.touch.parts.end;
				let fresh = self.views.csv.is_none();
				let table = *self
					.views
					.csv
					.get_or_insert_with(|| crate::table::TableView::mount(ui, body, root, end));
				table.with(ui, |ui, table| {
					if fresh {
						table.reveal(ui, true);
					}
					table.show(ui, doc, sep);
				});
				if fresh {
					// The pill's Find now has a view to search, its end a `+`.
					self.sync_touch(ui);
				}
			},
			Mode::Archive => {
				let bytes: Arc<[u8]> = Arc::from(doc.text.text(0..doc.text.len()).as_bytes());
				let name = self.shown_path();
				self
					.ensure_archive(ui)
					.with(ui, |ui, archive| archive.show(ui, &bytes, &name));
			},
			Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules => self.show_data(ui, doc),
			_ => {},
		}
		if let Some(compare) = self.views.compare {
			let waker = &self.waker;
			compare.with(ui, |_, compare| compare.show(doc, waker));
		}
		self.sync_merge(ui, doc);
	}

	/// Shows a binary file's `bytes` (images, hex); cheap when they are the
	/// bytes already shown.
	pub fn show_bytes(&mut self, ui: &mut UiDocument, bytes: &Arc<[u8]>) {
		if !self.fed.binary {
			self.fed.binary = true;
			self.head.chrome = None;
		}
		if self.kind == Kind::Markup && self.mode == Mode::Source {
			// Binary/compressed markup (e.g. gzipped man pages) has no text buffer
			// for Source mode; fall back to Rendered even if rendered-default is
			// off.
			self.mode = Mode::Rendered;
			self.head.chrome = None;
		}
		self.apply_chrome(ui);
		self.sync_views(ui);
		if matches!(self.mode, Mode::Card | Mode::External | Mode::Audio | Mode::Video)
			|| self.kind == Kind::Unsupported
		{
			self.start_facts_bytes(bytes);
		}
		let same = |shown: &Option<Arc<[u8]>>| shown.as_ref().is_some_and(|s| Arc::ptr_eq(s, bytes));
		match self.mode {
			Mode::Model => {
				self.ensure_model(ui);
				self.fed.model_seen = None;
				let name = self.shown_path();
				self
					.views
					.media
					.show(ui, Media::Model(bytes), &name, &self.waker);
			},
			Mode::Image => {
				self.ensure_image(ui);
				let name = self.shown_path();
				self
					.views
					.media
					.show(ui, Media::Picture(bytes), &name, &self.waker);
			},
			Mode::Document => {
				self.fed.doc_seen = None;
				let name = self.shown_path();
				let waker = self.waker.clone();
				self.ensure_docx(ui).show(ui, bytes, &name, &waker);
			},
			Mode::Rendered if self.kind == Kind::Markup => {
				let name = self.shown_path();
				let waker = self.waker.clone();
				self.ensure_markup(ui).show_bytes(ui, bytes, &name, &waker);
			},
			Mode::Pdf => {
				let waker = self.waker.clone();
				self
					.ensure_pdf(ui)
					.with(ui, |ui, pdf| pdf.show(ui, bytes, &waker));
			},
			Mode::Slides => {
				let waker = self.waker.clone();
				self
					.ensure_slides(ui)
					.with(ui, |ui, slides| slides.show(ui, bytes, &waker));
			},
			Mode::Archive => {
				let name = self.shown_path();
				self
					.ensure_archive(ui)
					.with(ui, |ui, archive| archive.show(ui, bytes, &name));
			},
			Mode::Font => {
				let waker = self.waker.clone();
				self.ensure_font(ui).show(ui, bytes, &waker);
			},
			Mode::Audio => {
				let name = self.shown_path();
				self
					.ensure_audio(ui)
					.with(ui, |ui, audio| audio.show_bytes(ui, bytes, &name));
			},
			Mode::Video => {
				let name = self.shown_path();
				self
					.ensure_video(ui)
					.with(ui, |ui, video| video.show_bytes(ui, bytes, &name));
			},
			Mode::Outline if self.kind == Kind::BinaryData => self.show_data_bytes(ui, bytes),
			Mode::Hex if !same(&self.fed.hex_bytes) => {
				self.fed.hex_bytes = Some(Arc::clone(bytes));
				self.fed.hex_source = None;
				let waker = self.waker.clone();
				let font = self.prefs.as_ref().map(|p| p.font);
				let hex = self.ensure_hex(ui);
				hex.with(ui, |ui, hex| {
					if let Some(font) = font {
						hex.set_font(ui, font);
					}
					hex.set_bytes(ui, Arc::clone(bytes), waker);
				});
			},
			_ => {},
		}
	}

	/// Streams a local audio or video file straight from disk without loading
	/// its bytes into RAM. Cheap no-op when `path` is unchanged.
	pub fn show_media_path(&mut self, ui: &mut UiDocument, path: &std::path::Path) {
		if !self.fed.binary {
			self.fed.binary = true;
			self.head.chrome = None;
		}
		self.apply_chrome(ui);
		self.sync_views(ui);
		#[cfg(not(target_arch = "wasm32"))]
		if matches!(self.mode, Mode::Audio | Mode::Video) {
			self.start_facts_local(path);
		}
		match self.mode {
			Mode::Audio => {
				let name = self.shown_path();
				self
					.ensure_audio(ui)
					.with(ui, |ui, audio| audio.show_path(ui, path, &name));
			},
			Mode::Video => {
				self
					.ensure_video(ui)
					.with(ui, |ui, video| video.show_path(ui, path));
			},
			_ => {},
		}
	}

	/// Shows a file paged from `source` in the hex view (a binary or a text
	/// past the text limit on this machine); cheap when it is the source
	/// already shown.
	pub fn show_pages(&mut self, ui: &mut UiDocument, source: &Arc<dyn crate::hex::ByteSource>) {
		self.apply_chrome(ui);
		self.sync_views(ui);
		if self.kind == Kind::Unsupported || self.mode == Mode::Card {
			self.start_facts_pages(source);
		}
		if self.mode != Mode::Hex
			|| self
				.fed
				.hex_source
				.as_ref()
				.is_some_and(|s| Arc::ptr_eq(s, source))
		{
			return;
		}
		self.fed.hex_source = Some(Arc::clone(source));
		self.fed.hex_bytes = None;
		let waker = self.waker.clone();
		let font = self.prefs.as_ref().map(|p| p.font);
		let hex = self.ensure_hex(ui);
		hex.with(ui, |ui, hex| {
			if let Some(font) = font {
				hex.set_font(ui, font);
			}
			hex.set_source(ui, Arc::clone(source), waker);
		});
	}

	/// Redraws the SVG drawing from `doc`'s source.
	pub(super) fn redraw_svg(&mut self, ui: &mut UiDocument, doc: &Document) {
		let _span = tracing::trace_span!("redraw_svg", bytes = doc.text.len()).entered();
		self.fed.svg_seen = Some(doc.version);
		self.fed.svg_since = None;
		let text = doc.text.text(0..doc.text.len());
		let waker = self.waker.clone();
		self
			.ensure_image(ui)
			.with(ui, |ui, img| img.set_svg_source(ui, &text, &waker));
	}

	/// Shows the mounted view the mode shows and hides the others (they
	/// keep their state for the way back).
	pub(super) fn sync_views(&mut self, ui: &mut UiDocument) {
		let text = matches!(self.mode, Mode::Text | Mode::Source);
		let svg_split = self.kind == Kind::Vector && self.mode == Mode::Source && !self.touch.on;
		let diagram_split = self.kind == Kind::Diagram && self.mode == Mode::Source && !self.touch.on;
		if let Some(code) = self.views.code {
			ui.toggle_class(code.root(), "ed-off", !text);
		}
		if let Some(md) = self.views.markdown {
			let off = self.mode != Mode::Rendered || self.kind == Kind::Markup;
			ui.toggle_class(md.root(), "ed-off", off);
			if let Some(find_host) = md.find_host(ui) {
				ui.toggle_class(find_host, "ed-off", off);
			}
		}
		if let Some(hex) = self.views.hex {
			ui.toggle_class(hex.root(), "ed-off", self.mode != Mode::Hex);
		}
		if let Some(docx) = &self.views.docx {
			ui.toggle_class(docx.root(), "ed-off", self.mode != Mode::Document);
		}
		if let Some(markup) = &self.views.markup {
			ui.toggle_class(
				markup.root(),
				"ed-off",
				!(self.mode == Mode::Rendered && self.kind == Kind::Markup),
			);
		}
		if let Some(pdf) = self.views.pdf {
			let off = self.mode != Mode::Pdf;
			ui.toggle_class(pdf.root(), "ed-off", off);
			if let Some(tools) = pdf.get(ui).map(PdfView::tools) {
				ui.toggle_class(tools, "ed-off", off);
			}
		}
		if let Some(slides) = self.views.slides {
			let off = self.mode != Mode::Slides;
			ui.toggle_class(slides.root(), "ed-off", off);
			if let Some(tools) = slides.get(ui).map(SlidesView::tools) {
				ui.toggle_class(tools, "ed-off", off);
			}
		}
		if let Some(archive) = self.views.archive {
			ui.toggle_class(archive.root(), "ed-off", self.mode != Mode::Archive);
		}
		if let Some(font) = &self.views.font {
			ui.toggle_class(font.root(), "ed-off", self.mode != Mode::Font);
		}
		if let Some(audio) = self.views.audio {
			ui.toggle_class(audio.root(), "ed-off", self.mode != Mode::Audio);
		}
		if let Some(video) = self.views.video {
			ui.toggle_class(video.root(), "ed-off", self.mode != Mode::Video);
		}
		if let Some(diagram) = &self.views.diagram {
			ui.toggle_class(diagram.root(), "ed-off", self.mode != Mode::Diagram && !diagram_split);
		}
		if let Some(table) = self.views.csv {
			let on = self.mode == Mode::Table && self.touch.on;
			table.with(ui, |ui, table| table.reveal(ui, on));
		}
		if let Some(data) = self.views.data {
			let hidden = !data::data_mode(self.mode);
			if hidden
				&& let Some(outline) = data
					.view(ui)
					.and_then(crate::data::DataView::outline_handle)
			{
				outline.with(ui, |ui, o| o.dismiss_expanded(ui));
			}
			ui.toggle_class(data.root(), "ed-off", hidden);
		}
		self.views.media.reveal(ui, self.media_shown());
		self.sync_facts_info_btn(ui);
		ui.toggle_class(self.root, "split", svg_split || diagram_split);
	}

	/// The media viewer's view the mode shows.
	pub(super) fn media_shown(&self) -> Shown {
		match self.mode {
			Mode::Image => Shown::Picture,
			Mode::Source if self.kind == Kind::Vector && !self.touch.on => Shown::Picture,
			Mode::Model => Shown::Model,
			Mode::External => Shown::External,
			Mode::Text
			| Mode::Source
			| Mode::Rendered
			| Mode::Hex
			| Mode::Card
			| Mode::Table
			| Mode::Document
			| Mode::Pdf
			| Mode::Slides
			| Mode::Archive
			| Mode::Diagram
			| Mode::Font
			| Mode::Audio
			| Mode::Video
			| Mode::Outline
			| Mode::Form
			| Mode::Packages
			| Mode::Rules => Shown::None,
		}
	}

	/// Moves the caret to `line`, `col` (1-based) and shows it (flashing the
	/// line), or selects the lines of a range; binaries in hex go to that byte
	/// offset of `line` rows; a rendered Markdown document puts its caret, or
	/// the selection's ends, on the nearest stops; a structured view reveals
	/// the entry there.
	pub fn goto(&mut self, ui: &mut UiDocument, doc: &Document, lines: LineRange, col: Option<u32>) {
		if self.mode == Mode::Rendered && self.kind != Kind::Markup && self.views.markdown.is_none() {
			// Not shown yet (the goto came with the open): mount it first.
			self.show(ui, Some(doc));
		}
		let line = lines.first.saturating_sub(1);
		let col = col.unwrap_or(1).saturating_sub(1);
		if self.mode == Mode::Rendered
			&& self.kind != Kind::Markup
			&& let Some(md) = self.views.markdown
		{
			let end = doc.text.len_lines().saturating_sub(1);
			let line = (line as usize).min(end);
			if !lines.is_single() {
				let last = (lines.last as usize - 1).min(end);
				let range = doc.text.line_to_byte(line)..doc.text.line_range(last).end;
				md.with_view(ui, |ui, md| md.goto_range(ui, doc, range));
				return;
			}
			let text = doc.text.line(line);
			let text = text.trim_end_matches(['\n', '\r']);
			let at = text
				.char_indices()
				.nth(col as usize)
				.map_or(text.len(), |(i, _)| i);
			md.with_view(ui, |ui, md| md.goto(ui, doc, doc.text.line_to_byte(line) + at));
			return;
		}
		if data::data_mode(self.mode)
			&& let Some(data) = self.views.data
		{
			data.with(ui, |ui, data| data.reveal(ui, offset_at(&doc.text, line, col)));
			return;
		}
		if let Some(code) = self.views.code.filter(|_| self.mode.is_text()) {
			// Saturating: a saved caret target (`tern open FILE:LINE:COL`,
			// a structure) may name any number.
			code.with_view(ui, |ui, code| {
				if lines.is_single() {
					code.goto(ui, doc, (line as usize).saturating_add(1), Some(col.saturating_add(1)));
				} else {
					code.goto_lines(ui, doc, lines);
				}
			});
		}
	}

	/// Where the text view stands ([`Position`]); `None` without a text
	/// view in the current mode (images, hex) or before it showed.
	pub fn position(&mut self, ui: &mut UiDocument, doc: &Document) -> Option<Position> {
		match self.mode {
			Mode::Rendered => self.views.markdown.and_then(|md| {
				md.with_view(ui, |ui, md| {
					let anchor = md.anchor(ui);
					Position { selection: md.selection(), top: anchor.offset, y: anchor.y }
				})
			}),
			Mode::Text | Mode::Source => self.views.code.and_then(|code| {
				code.with_view(ui, |_, code| {
					let (top, y) = code.source_anchor(doc);
					Position { selection: code.selections().primary(), top, y }
				})
			}),
			_ => None,
		}
	}

	/// Puts the text view where `position` says: now when `doc` is given
	/// (and the view can show it), else at the next [`FileView::show`]; a
	/// code view that has not laid out yet places it at its first tick
	/// after layout. Offsets past the text are clamped.
	pub fn restore(&mut self, ui: &mut UiDocument, doc: Option<&Document>, position: Position) {
		if !matches!(self.mode, Mode::Rendered | Mode::Text | Mode::Source) {
			return;
		}
		self.fed.pending_anchor = Some((position.top, position.y, Some(position.selection)));
		if let Some(doc) = doc {
			self.show(ui, Some(doc));
		}
	}

	/// Scrolls to the heading `#slug` names (Markdown).
	pub fn goto_anchor(&mut self, ui: &mut UiDocument, doc: &Document, slug: &str) {
		let slug = slug.trim_start_matches('#');
		if self.mode == Mode::Rendered
			&& self.kind == Kind::Markup
			&& let Some(markup) = self.views.markup.as_ref()
		{
			crate::markup::scroll_to_anchor(ui, markup.root(), markup.root(), slug);
			return;
		}
		if self.mode == Mode::Rendered
			&& let Some(md) = self.views.markdown
		{
			md.with_view(ui, |ui, md| md.goto_anchor(ui, doc, slug));
			return;
		}
		// The headings anchored as the renderer anchors them.
		let want = stencil_markdown::anchor::fragment(slug);
		let line = stencil_markdown::anchor::headings(&doc.text.to_string())
			.into_iter()
			.find(|(anchor, _)| *anchor == want)
			.map(|(_, at)| doc.text.byte_to_line(at));
		if let (Some(line), Some(code)) = (line, self.views.code) {
			code.with_view(ui, |ui, code| code.goto(ui, doc, line + 1, None));
		}
	}

	/// The block now shows another file: drops the views and what they
	/// showed (the status follows from the host).
	pub fn reset(&mut self, ui: &mut UiDocument) {
		self.close_contents(ui);
		if let Some(code) = self.views.code.take() {
			ui.remove(code.root());
		}
		if let Some(md) = self.views.markdown.take() {
			md.release(ui);
			ui.remove(md.root());
		}
		self.fed.pending_anchor = None;
		if let Some(hex) = self.views.hex.take() {
			ui.remove(hex.root());
		}
		if let Some(mut docx) = self.views.docx.take() {
			docx.release(ui);
			ui.remove(docx.root());
		}
		if let Some(mut markup) = self.views.markup.take() {
			markup.release(ui);
			ui.remove(markup.root());
		}
		if let Some(pdf) = self.views.pdf.take() {
			let tools = pdf.get(ui).map(PdfView::tools);
			pdf.with(ui, |ui, pdf| pdf.release(ui));
			if let Some(tools) = tools {
				ui.remove(tools);
			}
			ui.remove(pdf.root());
		}
		if let Some(slides) = self.views.slides.take() {
			let tools = slides.get(ui).map(SlidesView::tools);
			slides.with(ui, |ui, slides| slides.release(ui));
			if let Some(tools) = tools {
				ui.remove(tools);
			}
			ui.remove(slides.root());
		}
		if let Some(archive) = self.views.archive.take() {
			ui.remove(archive.root());
		}
		if let Some(mut font) = self.views.font.take() {
			font.release(ui);
			ui.remove(font.root());
		}
		if let Some(audio) = self.views.audio.take() {
			audio.unmount(ui);
		}
		if let Some(video) = self.views.video.take() {
			video.unmount(ui);
		}
		if let Some(mut diagram) = self.views.diagram.take() {
			diagram.release(ui);
			ui.remove(diagram.root());
		}
		if let Some(table) = self.views.csv.take() {
			if let Some(t) = ui.take_state::<crate::table::TableView>(table.root()) {
				t.unmount(ui);
			} else {
				ui.remove(table.root());
			}
		}
		self.reset_data(ui);
		let media = MediaView::new(self.frame.body, self.head.tools).without_external_card();
		std::mem::replace(&mut self.views.media, media).unmount(ui);
		// Views mounted next show as the mode says.
		self.views.media.reveal(ui, self.media_shown());
		self.close_compare(ui);
		self.clear_facts(ui);
		self.disk.shown = None;
		self.disk.opening = None;
		self.head.updated = None;
		self.fed.model_seen = None;
		self.fed.doc_seen = None;
		self.fed.binary = false;
		self.fed.hex_bytes = None;
		self.fed.hex_source = None;
		self.fed.hex_seen = None;
		self.fed.svg_seen = None;
		self.fed.svg_since = None;
		self.fed.diagram_since = None;
		self.git.bases = None;
		self.git.blame.clear();
		self.git.shown = None;
		ui.remove_class(self.head.git_chip, "on");
		ui.remove_class(self.head.bar, "has-changes");
	}

	/// Starts over as a view just mounted ([`Self::mount`]) for a `kind`
	/// file in `mode` stands, on the nodes it has: what [`Self::reset`]
	/// drops, and the host's text settings and the table and conflict state
	/// with it (the status follows from the host, as after `reset`). A host
	/// showing one file after another in the same view (a hover card
	/// following the pointer) calls it between them instead of mounting a
	/// view per file.
	pub fn restart(&mut self, ui: &mut UiDocument, kind: Kind, mode: Mode, rendered: bool) {
		self.reset(ui);
		self.drop_merge(ui);
		self.disk.merge_seen = None;
		self.disk.merge_head = None;
		self.disk.raw_conflicts = false;
		self.prefs = None;
		self.table = false;
		self.kind = kind;
		// Pause active audio/video when switching away (e.g. to Hex).
		if self.mode == Mode::Audio
			&& mode != Mode::Audio
			&& let Some(audio) = self.views.audio.and_then(|h| h.get(ui))
		{
			audio.pause();
		}
		if self.mode == Mode::Video
			&& mode != Mode::Video
			&& let Some(video) = self.views.video.and_then(|h| h.get(ui))
		{
			video.pause();
		}
		self.mode = mode;
		self.rendered = rendered;
		self.apply_chrome(ui);
		// Views mounted on first need show as the mode says.
		self.views.media.reveal(ui, self.media_shown());
		ui.remove_class(self.root, "split");
	}

	/// The load the status shows starts at `at` (document ms): the
	/// skeleton's delay counts from then. For a host that holds a read back
	/// (a hover card reads its file once the pointer rests on the row); a
	/// no-op unless a skeleton waits to show.
	pub const fn loading_from(&mut self, at: f64) {
		if self.disk.opening.is_some() {
			self.disk.opening = Some(at);
		}
	}

	/// Whether keyboard focus is anywhere in this block: its toolbar,
	/// views, bars and fields.
	pub fn contains_focus(&self, ui: &UiDocument) -> bool {
		ui.focused()
			.is_some_and(|f| f == self.root || ui.ancestors(f).any(|a| a == self.root))
	}

	/// Whether the keyboard is in the text. A rendered Markdown view can
	/// have focus for selection and copy without accepting edits.
	pub fn editing(&self, ui: &UiDocument) -> bool {
		let Some(f) = ui.focused() else {
			return false;
		};
		let text = match self.mode {
			Mode::Rendered if self.kind != Kind::Markup => self
				.views
				.markdown
				.filter(|md| md.view(ui).is_some_and(|ed| ed.editable()))
				.map(crate::markdown::MarkdownHandle::root),
			Mode::Text | Mode::Source => self.views.code.map(stencil_code::CodeHandle::root),
			_ => None,
		};
		text.is_some_and(|root| f == root || ui.ancestors(f).any(|a| a == root))
	}

	/// Whether keyboard focus is where typing goes in this block: the shown
	/// view (or Compare), its Contents list, or a field of the block
	/// (location, find), or a toolbar button the keyboard moved to. One that
	/// took focus with a click does not count: the keys go back to the text.
	pub fn holds_focus(&self, ui: &UiDocument) -> bool {
		let Some(f) = ui.focused() else {
			return false;
		};
		let within = |root: NodeId| f == root || ui.ancestors(f).any(|a| a == root);
		// The toolbar's fields hold focus; its buttons only while Tab walks
		// them, or a render between two presses would end the walk.
		if within(self.head.bar) {
			return ui.closest(f, "input,textarea").is_some() || ui.matches(f, ":focus-visible");
		}
		if !within(self.root) {
			return false;
		}
		if ui.closest(f, "input,textarea").is_some() || self.contents_focused(ui) {
			return true;
		}
		let shown = match self.mode {
			Mode::Rendered if self.kind == Kind::Markup => {
				self.views.markup.as_ref().map(MarkupView::root)
			},
			Mode::Rendered => self
				.views
				.markdown
				.map(crate::markdown::MarkdownHandle::root),
			Mode::Text | Mode::Source => self.views.code.map(stencil_code::CodeHandle::root),
			Mode::Image => self
				.views
				.media
				.image()
				.map(crate::media::ImageHandle::root),
			Mode::Model => self
				.views
				.media
				.model()
				.map(crate::media::ModelHandle::root),
			Mode::Hex => self.views.hex.map(crate::hex::HexHandle::root),
			Mode::Document => self.views.docx.as_ref().map(DocxView::root),
			Mode::Pdf => self.views.pdf.map(|pdf| pdf.root()),
			Mode::Slides => self.views.slides.map(|slides| slides.root()),
			Mode::Archive => self
				.views
				.archive
				.map(crate::archive_view::ArchiveHandle::root),
			Mode::Diagram => self.views.diagram.as_ref().map(DiagramFileView::root),
			Mode::Font => self.views.font.as_ref().map(FontView::root),
			Mode::Audio => self.views.audio.map(crate::av::AudioHandle::root),
			Mode::Video => self.views.video.map(crate::av::VideoHandle::root),
			Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules => {
				self.views.data.map(crate::data::DataHandle::root)
			},
			Mode::External | Mode::Card | Mode::Table => Some(self.root),
		};
		shown.is_some_and(within) || self.views.compare.is_some_and(|c| within(c.root()))
	}

	/// Gives the shown view keyboard focus.
	pub fn focus(&mut self, ui: &mut UiDocument) {
		match self.mode {
			Mode::Rendered if self.kind == Kind::Markup => {
				if let Some(markup) = self.views.markup.as_ref() {
					ui.focus(markup.root());
				}
			},
			Mode::Rendered => {
				if let Some(md) = self.views.markdown {
					md.focus(ui);
				}
			},
			Mode::Text | Mode::Source => {
				if let Some(code) = self.views.code {
					code.focus(ui);
				}
			},
			Mode::Image => {
				if let Some(image) = self.views.media.image() {
					image.with(ui, |ui, img| img.focus(ui));
				}
			},
			Mode::Model => {
				if let Some(model) = self.views.media.model() {
					model.with(ui, |ui, mdl| mdl.focus(ui));
				}
			},
			Mode::Hex => {
				if let Some(hex) = self.views.hex {
					hex.with(ui, |ui, hex| hex.focus(ui));
				}
			},
			Mode::Document => {
				if let Some(docx) = self.views.docx.as_ref() {
					ui.focus(docx.root());
				}
			},
			Mode::Pdf => {
				if let Some(pdf) = self.views.pdf {
					pdf.with(ui, |ui, pdf| pdf.focus(ui));
				}
			},
			Mode::Slides => {
				if let Some(slides) = self.views.slides {
					slides.with(ui, |ui, slides| slides.focus(ui));
				}
			},
			Mode::Archive => {
				if let Some(archive) = self.views.archive {
					archive.with(ui, |ui, archive| archive.focus(ui));
				}
			},
			Mode::Diagram => {
				if let Some(diagram) = self.views.diagram.as_ref() {
					ui.focus(diagram.root());
				}
			},
			Mode::Font => {
				if let Some(font) = self.views.font.as_ref() {
					ui.focus(font.root());
				}
			},
			Mode::Audio => {
				if let Some(audio) = self.views.audio {
					audio.with(ui, |ui, audio| audio.focus(ui));
				}
			},
			Mode::Video => {
				if let Some(video) = self.views.video {
					video.with(ui, |ui, video| video.focus(ui));
				}
			},
			Mode::Outline | Mode::Form | Mode::Packages | Mode::Rules => {
				if let Some(data) = self.views.data {
					data.with(ui, |ui, data| data.focus(ui));
				}
			},
			Mode::External | Mode::Card | Mode::Table => ui.focus(self.root),
		}
	}

	/// An asset the document referenced arrived (`Err`: why it could not
	/// be read): rendered Markdown shows it in place; a model applies its
	/// material library or texture.
	pub fn asset(&mut self, ui: &mut UiDocument, path: &str, bytes: Result<Arc<[u8]>, String>) {
		if self.views.media.model().is_some() {
			self.views.media.asset(ui, path, bytes);
		} else if let Some(md) = self.views.markdown {
			md.with_view(ui, |ui, md| md.asset(ui, path, bytes));
		}
	}

	/// The text view's scroll anchor (kept across mode switches).
	pub fn anchor(&self, ui: &UiDocument) -> Option<Anchor> {
		self
			.views
			.code
			.and_then(|h| h.view(ui))
			.map(CodeView::anchor)
	}

	/// Opens Compare: `disk` (decoded like the buffer) beside `doc`.
	pub fn compare(&mut self, ui: &mut UiDocument, doc: &Document, disk: &Rope) {
		self.close_compare(ui);
		let view =
			crate::compare::CompareView::mount(ui, self.frame.body, self.root, disk.snapshot());
		let caret = self.caret_line(ui, doc);
		let touch = self.touch.on;
		let waker = &self.waker;
		view.with(ui, |ui, compare| {
			compare.set_caret(caret);
			compare.set_touch(ui, touch);
			compare.show(doc, waker);
		});
		ui.add_class(self.root, "comparing");
		self.views.compare = Some(view);
	}

	/// Closes Compare.
	pub fn close_compare(&mut self, ui: &mut UiDocument) {
		if let Some(view) = self.views.compare.take() {
			ui.remove(view.root());
		}
		ui.remove_class(self.root, "comparing");
	}

	/// How it is shown.
	pub const fn mode(&self) -> Mode {
		self.mode
	}

	/// The file's kind turned out different (its first bytes): shows it in
	/// `mode`.
	pub fn set_kind(&mut self, ui: &mut UiDocument, kind: Kind, mode: Mode) {
		if self.kind == kind && self.mode == mode {
			return;
		}
		tracing::debug!(?kind, ?mode, "file kind changed");
		self.kind = kind;
		// Pause active audio/video when switching away (e.g. to Hex).
		if self.mode == Mode::Audio
			&& mode != Mode::Audio
			&& let Some(audio) = self.views.audio.and_then(|h| h.get(ui))
		{
			audio.pause();
		}
		if self.mode == Mode::Video
			&& mode != Mode::Video
			&& let Some(video) = self.views.video.and_then(|h| h.get(ui))
		{
			video.pause();
		}
		self.mode = mode;
		self.apply_chrome(ui);
	}

	/// Shows the file in `mode` (the host calls it after
	/// [`EditorAction::Mode`] persisted the choice). Rendered ↔ Source keeps
	/// the caret and selection (both are source offsets) and holds the
	/// anchor line at the same viewport y; the next [`FileView::show`]
	/// applies it once the other view laid out.
	pub fn set_mode(&mut self, ui: &mut UiDocument, doc: Option<&Document>, mode: Mode) {
		if self.mode == mode {
			return;
		}
		tracing::debug!(from = ?self.mode, to = ?mode, "view mode changed");
		self.fed.pending_anchor = match (self.mode, doc) {
			(Mode::Rendered, Some(_)) => self.views.markdown.and_then(|md| {
				md.with_view(ui, |ui, md| {
					let a = md.anchor(ui);
					(a.offset, a.y, Some(md.selection()))
				})
			}),
			(Mode::Source | Mode::Text, Some(doc)) => self.views.code.and_then(|code| {
				code.with_view(ui, |_, code| {
					let (at, y) = code.source_anchor(doc);
					(at, y, Some(code.selections().primary()))
				})
			}),
			// The data view's selection: the caret lands on its entry.
			(from, _) if data::data_mode(from) => self.data_anchor(ui),
			_ => None,
		};
		self.data.jump = None;
		let carded = |m: Mode| matches!(m, Mode::External | Mode::Card);
		let card = carded(self.mode) || carded(mode);
		// A finger's keyboard is the user's to raise: the new view takes it
		// only if the old one had it.
		let takes_keys = !self.touch.on || self.editing(ui);
		// Pause active audio/video when switching away (e.g. to Hex).
		if self.mode == Mode::Audio
			&& mode != Mode::Audio
			&& let Some(audio) = self.views.audio.and_then(|h| h.get(ui))
		{
			audio.pause();
		}
		if self.mode == Mode::Video
			&& mode != Mode::Video
			&& let Some(video) = self.views.video.and_then(|h| h.get(ui))
		{
			video.pause();
		}
		self.mode = mode;
		self.apply_chrome(ui);
		self.sync_views(ui);
		// The metadata card belongs to the External and Card modes only.
		if card && let Some(status) = self.disk.shown.clone().filter(|s| s.load == Load::Ready) {
			let now = ui.now;
			self.sync_load(ui, &status, now);
		}
		if let Some(doc) = doc {
			self.show(ui, Some(doc));
			if takes_keys {
				self.focus(ui);
			}
		}
	}
}
