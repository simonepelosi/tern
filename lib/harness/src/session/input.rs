//! Input to the target document (events, pointer moves, key presses, pastes)
//! and shots.

use super::*;
use crate::dump::Layout;

impl<A: Harness> Session<A> {
	/// Feeds one platform event to the target through the window driver's
	/// translation.
	pub(super) fn platform(&mut self, event: platform::Event) -> bool {
		stencil_window::translate(event).is_some_and(|input| self.input(input))
	}

	/// Feeds one input event to the target; returns whether it was handled.
	pub(super) fn input(&mut self, event: InputEvent) -> bool {
		self.poll_wakes();
		self.clock.input_at = self.clock.now;
		self.clock.trigger = self.clock.doc_now;
		self.docs[self.target].slot.frame_state.invalidate();
		self.apply_pace();
		let (start, cpu) = (Instant::now(), perf::thread_cpu_ms());
		let _input = tracing::trace_span!("input").entered();
		if self.target == 0 && self.intercept_extensions(&event) {
			self.pacing.wants = true;
			return true;
		}
		let mut requests = std::mem::take(&mut self.host.requests);
		let target = self.target();
		let handled = target.input(event);
		target.doc().drain_host_requests(&mut requests);
		let mut paste_primary = false;
		#[allow(clippy::iter_with_drain, reason = "reuse the request buffer allocation")]
		for request in requests.drain(..) {
			match request {
				HostRequest::Clipboard { text, html, markdown } => {
					self.host.clipboard = stencil_window::clipboard_data(text, html, markdown);
				},
				HostRequest::PrimarySelection(text) => self.host.primary = Some(text),
				HostRequest::PastePrimary => paste_primary = true,
				// No system pointer to hide, software keyboard, edit menu,
				// loupe, input method or drag out of the window: `drag-end`
				// ends a drag.
				HostRequest::HidePointer
				| HostRequest::EndComposition
				| HostRequest::Tapped(_)
				| HostRequest::EditMenu(_)
				| HostRequest::Loupe(_)
				| HostRequest::StartDrag(_) => {},
			}
		}
		self.host.requests = requests;
		self.pacing.wants = true;
		self.pacing.input_ms += ms_since(start);
		self.pacing.input_cpu += perf::thread_cpu_ms() - cpu;
		// A middle click pastes the headless primary selection as Linux hosts
		// do: as Edit ▸ Paste pastes the clipboard, unless the document turned
		// middle-click paste off (the headless desktop leaves it on).
		if paste_primary
			&& self.target().doc().host_config().prefs.middle_paste != Some(false)
			&& let Some(text) = self.host.primary.clone()
		{
			self.paste(ClipboardData { text: Some(text), ..ClipboardData::default() }, true);
		}
		handled
	}

	/// Pastes `clipboard` (the headless clipboard for Edit ▸ Paste, the
	/// primary selection for a middle click): the target's
	/// [`Doc::paste`](stencil_window::Doc::paste) first, else its text into the
	/// focused field (`caret`). Returns whether anything took it.
	pub(super) fn paste(&mut self, clipboard: ClipboardData, caret: bool) -> bool {
		self.poll_wakes();
		if self.target().paste(&clipboard) {
			self.pacing.wants = true;
			return true;
		}
		match clipboard.text {
			Some(text) if caret => self.input(InputEvent::Paste(text)),
			_ => false,
		}
	}

	/// Performs an assistive-technology action on the target, timed as
	/// input; returns whether it was performed.
	pub(super) fn a11y(&mut self, request: &ActionRequest) -> bool {
		self.poll_wakes();
		let (start, cpu) = (Instant::now(), perf::thread_cpu_ms());
		let performed = self.target().accessibility_action(request);
		self.pacing.wants = true;
		self.pacing.input_ms += ms_since(start);
		self.pacing.input_cpu += perf::thread_cpu_ms() - cpu;
		performed
	}

	/// The modifier keys the scenario holds down on the target
	/// ([`Slot::held`]).
	pub(super) fn held(&self) -> Modifiers {
		self.docs[self.target].slot.held
	}

	/// Moves the pointer to `to` in `steps` interpolated moves (Playwright
	/// `mouse.move`).
	pub(super) fn move_to(&mut self, to: platform::Vec2, steps: u32, mods: Modifiers) {
		let from = self.docs[self.target].slot.pointer;
		for i in 1..=steps.max(1) {
			let t = i as f32 / steps.max(1) as f32;
			let x = from.x + (to.x - from.x) * t;
			let y = from.y + (to.y - from.y) * t;
			self.input(InputEvent::PointerMove { x, y, pointer: Pointer::MOUSE, mods });
		}
		self.docs[self.target].slot.pointer = to;
		self.frame();
	}

	/// Moves the pointer to `to` in one move (the cursor sits where a
	/// trackpad gesture happens); returns it as a platform point.
	pub(super) fn move_to_point(&mut self, to: platform::Vec2) -> platform::Vec2 {
		self.move_to(to, 1, Modifiers::default());
		to
	}

	/// Feeds a gesture's events to the target on the virtual clock: each
	/// after its frames have passed, then a final update.
	pub(super) fn play(&mut self, script: Script) {
		for (frames, event) in script {
			if frames > 0 {
				self.advance(f64::from(frames) * FRAME_MS);
			}
			self.platform(event);
		}
		self.frame();
	}

	/// One key press: key down, then (when the app did not consume it and a
	/// text field is focused) the IME's `commit`, if it commits on the key,
	/// and the text or editing command macOS's key bindings would deliver,
	/// then key up, with `mods` and the modifier keys held ([`Slot::held`]).
	/// `typed` is the character for `type`, which takes the harness's
	/// per-key delay.
	pub(super) fn press(
		&mut self,
		key: platform::Key,
		mods: platform::Modifiers,
		typed: Option<char>,
		commit: Option<&str>,
	) {
		let mods = synth::with_held(mods, self.held());
		let (ui_key, ui_mods) = (key.lowercase(), mods);
		let (code, unshifted) = key.us_physical();
		let physical = stencil_ui::Physical { code, unshifted };
		let down = InputEvent::KeyDown { key: ui_key, mods: ui_mods, repeat: false, physical };
		let handled = self.input(down);
		let caret = self.target().doc().input().caret().is_some();
		if !handled {
			if caret && let Some(text) = commit {
				self.input(InputEvent::Text(text.to_owned()));
			}
			match synth::edit_command(key, mods) {
				Some(platform::EditCommand::Paste) => {
					self.paste(self.host.clipboard.clone(), caret);
				},
				Some(command) if caret => {
					self.input(InputEvent::Command(command));
				},
				None if caret => {
					if let Some(text) = typed
						.map(String::from)
						.or_else(|| synth::key_text(key, mods))
					{
						self.input(InputEvent::Text(text));
					}
				},
				Some(_) | None => {},
			}
		}
		if typed.is_some() {
			self.advance(TYPE_DELAY_MS);
		}
		self.input(InputEvent::KeyUp { key: ui_key, mods: ui_mods, physical });
	}

	/// Renders the target and writes `<name><suffix>.png` plus its layout
	/// dump.
	pub(super) fn shot(&mut self, name: &str) -> Result<Value, String> {
		let image = self.render_target();
		let name = format!("{name}{}", self.scene.suffix);
		let (scenario, out_dir) = (self.scene.name.clone(), self.scene.out_dir.clone());
		let layout = Layout::new(self.target().doc(), A::NAME, &scenario, name.as_str());
		let shot = write_shot(&layout, &image, &out_dir)?;
		outln!(
			"{}",
			stencil_i18n::tr!("session.shot_saved", name = name, count = shot["elements"].to_string()),
		);
		Ok(shot)
	}

	/// `compare`: renders the target as [`Self::shot`] does, diffs it against
	/// `reference` and prints the report.
	pub(super) fn compare(&mut self, name: &str, reference: &Path) -> Result<Value, String> {
		let image = self.render_target();
		let name = format!("{name}{}", self.scene.suffix);
		let (scenario, out_dir) = (self.scene.name.clone(), self.scene.out_dir.clone());
		let doc = self.target().doc();
		let layout = Layout::new(doc, A::NAME, &scenario, name.as_str());
		let outline = dump::outline(doc);
		let (shot, report) = crate::compare::shoot(&layout, &outline, &image, reference, &out_dir)?;
		outln!("{report}");
		Ok(shot)
	}

	/// `boxes`: brings the target up to date and prints its element boxes.
	pub(super) fn layout(&mut self, selector: Option<&str>) -> Result<Value, String> {
		self.frame();
		let text = dump::layout_text(self.target().doc(), selector)?;
		outln!("{text}");
		Ok(json!({ "layout": text }))
	}

	/// Lets motion under way settle as `shot` does and renders the target.
	fn render_target(&mut self) -> gfx::Image {
		self.settle_motion();
		self.frame();
		let start = Instant::now();
		let now = self.clock.now;
		let (pane, slot, gpu) = self.parts(self.target);
		let image = capture(pane, gpu, &mut slot.renderer, slot.transparent, now, Caret::Hidden);
		self.profile.timings.render = ms_since(start);
		image
	}
}
