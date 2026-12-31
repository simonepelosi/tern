//! The terminal cursor (its glide, effects, lock and blink), the composer's
//! caret and the IME field that follows them.

use super::*;

impl Grid {
	/// Sets what the field takes. At a surface field's caret: prose
	/// (`spellcheck` on) while [`Options::autocorrect`] is. At the cells:
	/// commands, or prose while the program's prompt reads it
	/// ([`Grid::set_prose`]), which needs the input method whatever
	/// [`Options::ime`] says: corrections replace a composition. Held keys
	/// repeat at the cells.
	pub(super) fn sync_text_traits(&self, ui: &mut Document) {
		let cells = self.cells_take_prose();
		let prose = cells || (self.at_surface_field() && self.options.autocorrect);
		ui.set_attr(self.typing.input, "spellcheck", if prose { "true" } else { "false" });
		ui.set_ime(self.typing.input, self.options.ime || cells);
		ui.set_key_repeat(self.typing.input, !self.at_surface_field());
	}

	/// Whether the field sits at cells taking prose ([`Grid::set_prose`]):
	/// never while the program reads a password.
	pub(super) const fn cells_take_prose(&self) -> bool {
		self.typing.prose && !self.cursor.password && !self.at_surface_field()
	}

	/// Whether the program's prompt in the cells reads whole sentences (a
	/// coding agent's), so a phone keyboard may suggest, correct and swipe
	/// words there, holding each back until it is finished; off (the
	/// default), the cells take commands. A password prompt never does.
	///
	/// A change starts the input method afresh, dropping what it composes: off,
	/// that is no text for the program now in front; turning on waits for the
	/// word to end, so hosts set it again as the screen changes.
	pub fn set_prose(&mut self, ui: &mut Document, on: bool) {
		let composing = ui.node(self.typing.input).input().preedit().is_some();
		if self.typing.prose != on && !(on && composing) {
			self.typing.prose = on;
			self.sync_text_traits(ui);
		}
	}

	/// The IME composition under way in the field (`None`: none). At a
	/// surface caret ([`Grid::set_caret`]) the cells leave it to the host,
	/// which draws it in the editor (`tern_surface::View::compose`).
	pub fn composition<'a>(&self, ui: &'a Document) -> Option<&'a Preedit> {
		ui.node(self.typing.input).input().preedit()
	}

	/// Puts the IME field at a focused surface editor's caret element as of
	/// the last layout, or back at the terminal cursor with `None`. Call
	/// again after pending layout changes commit. A caret inside the dock
	/// marks that editor as the composer: sending from it (a plain Return)
	/// follows the live end again, and the field takes prose there (its
	/// `spellcheck` on unless [`Options::autocorrect`] is off: the host's
	/// text system corrects words, as in a chat app's message field) where
	/// the cells take commands.
	pub fn set_caret(&mut self, ui: &mut Document, caret: Option<NodeId>) {
		if (caret.is_none() && self.editor.placement == CaretPlacement::default())
			|| !ui.contains(self.typing.input)
		{
			return;
		}
		let style = self.options.composer;
		let effects = style.glide_ms > 0 || style.effects();
		let read = caret.filter(|_| !ui.needs_flush()).map(|node| {
			// Static transforms can change the generation without a layout
			// pass; compositor samples can move either space without either.
			let moving = ui.placement_animating(node)
				|| ui.placement_animating(self.drawn.rows_el)
				|| (effects && ui.placement_animating(self.editor.fx_top));
			CaretRead {
				node,
				generation: ui.generation(),
				placement: ui.placement_epoch(),
				scale: ui.scale,
				frame: moving.then(|| ui.frame_count()),
				style,
			}
		});
		if read.is_some() && self.editor.caret_read == read {
			return;
		}
		self.editor.caret_read = read;

		// Sample before writing anything. The IME and the glide use the
		// same published box, even when more layout work is pending.
		let next = caret.map_or_else(CaretPlacement::default, |node| {
			let rect = ui.rect_now(node).raw();
			// A transform carrying the whole pane leaves the field alone
			// as long as it doesn't change the caret in the cells' own px.
			let at = ui
				.to_local(self.drawn.rows_el, rect.x, rect.y)
				.map(|v| v.round());
			let docked = ui.ancestors(node).any(|a| a == self.dock.el);
			let composer = docked.then_some(node);
			let program_shape = style.programs && style.shape.is_some();
			let editor = composer_editor(ui, composer.filter(|_| effects || program_shape));
			let fx = if docked && effects && !editor.is_some_and(|e| ui.has_class(e, "hosted")) {
				ui.to_local(self.editor.fx_top, rect.x, rect.y)
					.and_then(|p0| {
						let p1 = ui.to_local(self.editor.fx_top, rect.right(), rect.bottom())?;
						Some(gfx::Rect::from_origin_size(p0, (p1 - p0).into()))
					})
			} else {
				None
			};
			CaretPlacement {
				at,
				composer,
				field: (!docked).then_some(node),
				fx,
				vim: program_shape && composer_vim_mode(ui, editor),
			}
		});
		if self.editor.placement == next {
			return;
		}
		self.place_caret(ui, next);
	}

	fn place_caret(&mut self, ui: &mut Document, next: CaretPlacement) {
		let old = std::mem::replace(&mut self.editor.placement, next);
		if old.composer != next.composer || old.fx != next.fx {
			self.follow_composer(ui, old.composer, next.composer, next.fx);
		}
		// set_options handles the style itself; only Vim mode can override it.
		let style = self.options.composer;
		if style.programs
			&& style.shape.is_some()
			&& (old.composer != next.composer || old.vim != next.vim)
		{
			self.set_composer_classes(ui, next.vim);
		}
		if (old.composer.is_some() || old.field.is_some()) != self.at_surface_field() {
			self.sync_text_traits(ui);
		}
		if old.at != next.at {
			// Only crossing between the cells and a surface moves the
			// composition itself. Moving within the editor needn't redraw.
			if old.at.is_some() != next.at.is_some() {
				self.typing.preedit = None;
			}
			self.place_input(ui);
		}
	}

	/// Moves the glide and effects to `at` in `.tv-fx.top` px. A missing
	/// target (no composer, no effects, or the host draws it) ends the glide.
	fn follow_composer(
		&mut self,
		ui: &mut Document,
		old: Option<NodeId>,
		node: Option<NodeId>,
		at: Option<gfx::Rect>,
	) {
		if old != node
			&& let Some(old) = old.filter(|&c| ui.contains(c))
		{
			ui.remove_class(old, "tv-gliding");
		}
		if let (Some(c), Some(to)) = (node, at) {
			let now = ui.now;
			let moved = self.editor.composer_fx.follow(to, now);
			if moved {
				ui.wake_at(now);
			}
			// A replacement element can inherit a glide to the same target.
			if (moved || old != node)
				&& self.editor.composer_fx.gliding()
				&& self.options.composer.glide_ms > 0
			{
				ui.add_class(c, "tv-gliding");
			}
		} else {
			if self.editor.composer_fx.gliding()
				&& let Some(c) = node
			{
				ui.remove_class(c, "tv-gliding");
			}
			self.editor.composer_fx.hide();
		}
	}

	/// Whether the host's text interaction draws the composer's caret (its
	/// editor `.hosted`, `tern_surface::View::host_text`): the caret
	/// Tern draws there hides, and so do its glide's stand-in and effects.
	fn composer_hosted(&self, ui: &Document) -> bool {
		composer_editor(ui, self.editor.placement.composer).is_some_and(|e| ui.has_class(e, "hosted"))
	}

	/// Puts the composer caret's shape and blink classes on the dock
	/// (`termview.css`): the picked shape, unless programs may switch it and
	/// Vim's normal or visual mode has (the editor's `data-mode`), whose own
	/// caret then shows.
	pub(super) fn style_composer(&mut self, ui: &mut Document) {
		let style = self.options.composer;
		let vim = style.programs
			&& style.shape.is_some()
			&& composer_vim_mode(ui, composer_editor(ui, self.editor.placement.composer));
		self.editor.placement.vim = vim;
		self.set_composer_classes(ui, vim);
	}

	fn set_composer_classes(&mut self, ui: &mut Document, vim: bool) {
		let style = self.options.composer;
		let shape = style.shape.filter(|_| !vim);
		let classes = [
			shape.is_some_and(CaretShape::covers),
			shape == Some(CaretShape::Soft),
			shape == Some(CaretShape::Bar),
			shape == Some(CaretShape::Underline),
			!style.blink,
			style.blink && style.smooth_blink,
		];
		if self.editor.caret_classes == Some(classes) {
			return;
		}
		self.editor.caret_classes = Some(classes);
		let names = [
			"caret-block",
			"caret-soft",
			"caret-bar",
			"caret-underline",
			"caret-steady",
			"caret-fade",
		];
		for (class, on) in names.into_iter().zip(classes) {
			ui.toggle_class(self.dock.el, class, on);
		}
	}

	/// Moves the IME field to the surface caret (after the composition the
	/// editor draws there), else the terminal cursor's cell or the caret of
	/// the composition drawn inline: the system anchors its candidate window
	/// at the field. The field moves by a transform from the cells' origin:
	/// the cursor takes it along at every write of the program, which only
	/// composites again, where `left` / `top` would lay the grid out each
	/// time. The place it has writes nothing.
	pub(super) fn place_input(&self, ui: &mut Document) {
		let at = if let Some(at) = self.editor.placement.at {
			at
		} else {
			let (Some(m), Some((r, c))) =
				(self.sizing.metrics, self.cursor.caret.as_ref().and_then(|c| c.field))
			else {
				return;
			};
			Vec2::new(f32::from(c) * m.w, self.slot_top(ui, r))
		};
		ui.style(self.typing.input)
			.set(P::Left, Length::ZERO)
			.set(P::Top, Length::ZERO)
			.set(P::Transform, Transform::translate(at.x, at.y));
	}

	/// Shows the cursor element at its box as of now: on its way while it
	/// glides.
	pub(super) fn place_cursor(&mut self, ui: &mut Document) {
		let Some(to) = self.cursor.travel.target() else {
			return;
		};
		let at = self
			.cursor
			.travel
			.place(to, ui.now, self.options.cursor.glide_ms);
		let mut style = InlineStyle::new()
			.with(P::Left, at.x)
			.with(P::Top, at.y)
			.with(P::Width, at.w)
			.with(P::Height, at.h);
		if let Some(size) = self.cursor.font {
			style = style.with(P::FontSize, size);
		}
		for (name, tone) in look::CURSOR_VARS.into_iter().zip(self.cursor.tones) {
			if let Some(tone) = tone {
				style = style.with_var(name, &tone.css());
			}
		}
		ui.set_style(self.cursor.el, style);
	}

	/// A frame of the cursor's and the composer caret's glides and of their
	/// trails and pulses, which run only while the grid has focus in a
	/// focused window; true while any goes on.
	pub(super) fn step_cursor(&mut self, ui: &mut Document) -> bool {
		if self.cursor.travel.gliding() {
			self.place_cursor(ui);
		}
		let live = self.cursor.window && self.focused(ui);
		let still = |style: CursorStyle| if live { style } else { style.still() };
		let row = self.sizing.metrics.map_or_default(|m| m.h);
		let now = ui.now;
		let (drew, draws) =
			ui.painted_mut::<Effects>(self.cursor.fx)
				.map_or((false, false), |mut fx| {
					let drew = !fx.0.is_empty();
					self
						.cursor
						.travel
						.effects(now, still(self.options.cursor), row, &mut fx.0);
					(drew, !fx.0.is_empty())
				});
		// Effects say nothing the accessibility tree shows.
		if drew || draws {
			ui.mark_repaint(self.cursor.fx);
		}
		// The composer's caret: while it glides, a stand-in on its way over
		// the dock and the caret itself hidden. A caret the host draws
		// stands still.
		let hosted = self.composer_hosted(ui);
		if hosted {
			self.editor.composer_fx.hide();
		}
		let style = if hosted {
			self.options.composer.still()
		} else {
			still(self.options.composer)
		};
		let gliding = self.editor.composer_fx.gliding();
		let glide = self
			.editor
			.composer_fx
			.target()
			.filter(|_| gliding)
			.map(|to| {
				let at = self.editor.composer_fx.place(to, now, style.glide_ms);
				(to, at)
			});
		let row = self.editor.composer_fx.target().map_or(row, |t| t.h);
		let mid = glide.filter(|(to, at)| at != to);
		let (drew_top, draws_top) =
			ui.painted_mut::<Effects>(self.editor.fx_top)
				.map_or((false, false), |mut top| {
					let drew = !top.0.is_empty();
					self.editor.composer_fx.effects(now, style, row, &mut top.0);
					if let Some((_, at)) = mid {
						let radius = style.shape.map_or(1.0, |s| {
							let r = s.radii(at).tl;
							r.x.min(r.y)
						});
						top.0
							.push(caret::Shape::Fill { rect: at, radius, alpha: 1.0 });
					}
					(drew, !top.0.is_empty())
				});
		if let Some(c) = self.editor.placement.composer.filter(|&c| ui.contains(c)) {
			ui.toggle_class(c, "tv-gliding", mid.is_some());
		}
		if drew_top || draws_top {
			ui.mark_repaint(self.editor.fx_top);
		}
		self.cursor.travel.gliding() || draws || self.editor.composer_fx.gliding() || draws_top
	}

	/// Whether the program reads a password (a line without echo,
	/// [`Terminal::password_input`]): its cursor draws as a lock in the
	/// cursor's color, blinking, hollow and hidden as the cursor would.
	pub fn set_password_input(&mut self, ui: &mut Document, on: bool) {
		if self.cursor.password != on {
			self.cursor.password = on;
			self.cursor.restyled = true;
			self.sync_text_traits(ui);
			let now = ui.now;
			ui.wake_at(now);
		}
	}

	/// Shows the lock icon in the cursor element, as tall as the cell
	/// (`m`) and centered on it.
	pub(super) fn show_lock(&mut self, ui: &mut Document, m: Metrics) {
		let cursor = self.cursor.el;
		let svg = *self.cursor.lock.get_or_insert_with(|| {
			ui.set_text(cursor, "");
			let svg = IconHandle::mount(Icon::Lock, ui, cursor).root;
			ui.set_attr(svg, "aria-hidden", "true");
			svg
		});
		ui.set_style(
			svg,
			InlineStyle::new()
				.with(P::Left, Length::Px((m.w - m.h) / 2.0))
				.with(P::Width, Length::Px(m.h))
				.with(P::Height, Length::Px(m.h)),
		);
	}

	/// Shows the cursor solid while the input has focus in a focused window
	/// and hollow otherwise; `animate` (frame ticks) applies the blink phase
	/// and asks for a frame at the next one, other callers show it on. Idle
	/// [`CARET_BLINK_TIMEOUT_MS`] past [`Cursor::epoch`] no off phase starts:
	/// the cursor holds on and `.caret-idle` on the root stills the carets
	/// of the grid's content (`termview.css`); blinking text blinks on.
	pub(super) fn blink(&self, ui: &mut Document, animate: bool) {
		let focused = self.cursor.window && self.focused(ui);
		let live = animate && focused;
		let phases = ((ui.now - self.cursor.epoch).max(0.0) / BLINK_MS).floor();
		#[expect(
			clippy::cast_possible_truncation,
			clippy::cast_sign_loss,
			reason = "non-negative phase count"
		)]
		let phase = phases as u64;
		let odd = !phase.is_multiple_of(2);
		let start = phases.mul_add(BLINK_MS, self.cursor.epoch);
		let next = start + BLINK_MS;
		let stop = self.cursor.epoch + CARET_BLINK_TIMEOUT_MS;
		let cursor_off = odd && start < stop;
		let idle = live && ui.now >= stop;
		let classes = [!focused, live && self.cursor.blinks && cursor_off, idle];
		if self.cursor.blink_classes.replace(Some(classes)) != Some(classes) {
			ui.toggle_class(self.cursor.el, "hollow", classes[0]);
			ui.toggle_class(self.cursor.el, "off", classes[1]);
			ui.toggle_class(self.root, "caret-idle", classes[2]);
		}
		let blink_off = live && odd && self.drawn.blinking;
		let blinked = ui
			.painted_mut::<Cells>(self.drawn.rows_el)
			.is_some_and(|mut cells| {
				std::mem::replace(&mut cells.frame.blink_off, blink_off) != blink_off
			});
		// Blinking text changes nothing the accessibility tree shows.
		if blinked {
			ui.mark_repaint(self.drawn.rows_el);
		}
		if live {
			if self.drawn.blinking || (self.cursor.blinks && (cursor_off || next < stop)) {
				ui.wake_at(next);
			}
			if !idle {
				ui.wake_at(stop);
			}
		}
	}
}

fn composer_editor(ui: &Document, caret: Option<NodeId>) -> Option<NodeId> {
	caret
		.filter(|&c| ui.contains(c))
		.and_then(|c| ui.closest(c, ".sf-editor"))
}

fn composer_vim_mode(ui: &Document, editor: Option<NodeId>) -> bool {
	editor
		.and_then(|e| ui.attr(e, "data-mode")?.text())
		.is_some_and(|m| m == "normal" || m == "visual")
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn ime_follows_the_committed_caret_without_forcing_pending_layout() {
		<stencil_effects::Effects as stencil_ui::Plugin>::register();
		<stencil_kit::Kit as stencil_ui::Plugin>::register();
		let mut doc = Document::new();
		doc.add_compiled(&SHEET);
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		let mut grid = Grid::mount(&mut doc, body);
		doc.set_style(grid.root(), "width:800px;height:600px");
		let caret = doc.create(Tag::Span);
		doc.append(grid.dock(), caret);
		doc.set_style(caret, "display:inline-block;width:2px;height:17px");
		doc.update(0.0);
		grid.set_caret(&mut doc, Some(caret));
		let before = doc.rect(grid.input()).raw();
		doc.set_style(caret, "display:inline-block;width:2px;height:17px;margin-left:40px");
		let flushes = doc.flush_times().flushes;
		grid.set_caret(&mut doc, Some(caret));
		assert_eq!(doc.flush_times().flushes, flushes);
		doc.update(1.0);
		grid.set_caret(&mut doc, Some(caret));
		let after = doc.rect(grid.input()).raw();
		assert_eq!(after.x - before.x, 40.0);

		doc.style(caret)
			.set(P::Transform, Transform::translate(24.0, 0.0));
		doc.update(2.0);
		grid.set_caret(&mut doc, Some(caret));
		assert_eq!(doc.rect(grid.input()).raw().x - after.x, 24.0);
	}
}
