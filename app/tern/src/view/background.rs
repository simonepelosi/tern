//! One slideshow per window. Grids paint the same uploaded images behind
//! their children, leaving cursor, selection and program colors alone.

mod deck;
mod playback;

use std::path::PathBuf;

use stencil_i18n::tr;
use stencil_thread::{Qos, blocking};
use stencil_ui::{Document, ImageKey, NodeId, PaintCx, Painted, TimerId, gfx};

pub(super) use self::{deck::image_thumbnail, playback::video_ready};
use self::{
	deck::{Deck, Media},
	playback::Playback,
};
use super::{Tern, defer_tracked, services::Capability};
use crate::settings::{BackgroundSettings, BackgroundSource};

#[derive(Default)]
pub(super) struct Background {
	source:     Option<BackgroundSource>,
	generation: u64,
	frame:      Option<Frame>,
	playback:   Option<Playback>,
	next:       Option<Next>,
	interval:   u32,
	timer:      Option<TimerId>,
}

enum Next {
	Open(PathBuf, bool),
	Draw(Deck),
	// A read started while a terminal showed finished after none did.
	Show(Box<(Deck, Media)>),
}

#[derive(Clone, Copy, PartialEq)]
struct Slide {
	key:  ImageKey,
	size: gfx::Size,
}

#[derive(Clone, Copy, PartialEq)]
struct Frame {
	current:  Slide,
	previous: Option<Slide>,
	start:    f64,
	fade_ms:  f64,
	opacity:  u8,
}

impl Slide {
	fn draw(self, cx: &mut PaintCx<'_>, opacity: f32) {
		if let Some(id) = cx.image(self.key) {
			let rect = cx.object_rect(self.size).raw();
			cx.scene
				.image(rect, gfx::Radii::ZERO, id, opacity, cx.image_sampling());
		}
	}
}

impl Painted for Frame {
	fn paint(&mut self, cx: &mut PaintCx<'_>) {
		let opacity = f32::from(self.opacity) / 100.0;
		let mut incoming = opacity;
		cx.scene.push_clip(cx.content.raw(), gfx::Radii::ZERO);
		if let Some(previous) = self.previous
			&& !cx.doc.reduced_motion
			&& cx.now < self.start + self.fade_ms
		{
			let t = ((cx.now - self.start) / self.fade_ms).max(0.0) as f32;
			incoming *= t * t * (3.0 - 2.0 * t);
			// Source-over attenuates the back image by (1 - incoming).
			// Compensate so the text contrast stays steady through the fade.
			if incoming < opacity {
				previous.draw(cx, (opacity - incoming) / (1.0 - incoming));
			}
			cx.request_frame();
		}
		self.current.draw(cx, incoming);
		cx.scene.pop_clip();
	}
}

fn source(settings: &BackgroundSettings) -> Option<&BackgroundSource> {
	settings.source.as_ref().filter(|_| settings.opacity != 0)
}

/// Whether a terminal shows: nothing decodes or plays behind other tabs'
/// panes, or while the window is out of sight.
fn watched(app: &Tern) -> bool {
	!app.ui.occluded()
		&& app
			.stage
			.grid_handles()
			.any(|(_, pane, _)| !app.ui.has_class(pane, "off"))
}

/// Runs after the stage has mounted the active tab's grids.
pub(super) fn sync(app: &mut Tern) {
	let settings = &app.session.settings.background;
	let background = &app.desktop.background;
	if background.source.as_ref() != source(settings) {
		reload(app);
		return;
	}
	if background.timer.is_some() && background.interval != settings.interval {
		schedule(app);
	}
	if let Some(frame) = &mut app.desktop.background.frame {
		if (!app.session.settings.background.crossfade || app.ui.reduced_motion)
			&& let Some(old) = frame.previous.take()
		{
			app.ui.remove_image(old.key);
		}
		publish(app);
	}
	// A tab switch may have brought back what waited for a terminal.
	let background = &app.desktop.background;
	let waiting = background.timer.is_none() && background.next.is_some();
	if (waiting || background.playback.is_some()) && watched(app) {
		app.ui.wake_at(app.ui.now);
	}
}

/// Reload settings also re-reads an unchanged file or directory.
pub(super) fn reload(app: &mut Tern) {
	let owner = app.stage.root();
	let background = &mut app.desktop.background;
	background.generation = background.generation.wrapping_add(1);
	background.next = None;
	playback::stop(background.playback.take());
	if let Some(timer) = background.timer.take() {
		app.ui.cancel_timer_for(owner, timer);
	}
	if let Some(frame) = background.frame.take() {
		app.ui.remove_image(frame.current.key);
		if let Some(old) = frame.previous {
			app.ui.remove_image(old.key);
		}
		publish(app);
	}
	let wanted = source(&app.session.settings.background);
	app.desktop.background.source = wanted.cloned();
	if let Some(source) = wanted {
		let folder = matches!(source, BackgroundSource::Folder(_));
		let path = super::git::pathpick::expand(source.path(), Some(&crate::session::home_dir()));
		app.desktop.background.next = Some(Next::Open(path, folder));
		tick(app);
	}
}

pub(super) fn tick(app: &mut Tern) {
	let watched = watched(app);
	let background = &mut app.desktop.background;
	if watched
		&& background.timer.is_none()
		&& let Some(next) = background.next.take()
	{
		match next {
			Next::Open(path, folder) => load(app, move || Deck::open(path, folder)),
			Next::Draw(deck) => load(app, move || Ok(deck)),
			Next::Show(ready) => {
				let (deck, media) = *ready;
				return show(app, deck, media);
			},
		}
	}
	playback::tick(app);
}

fn schedule(app: &mut Tern) {
	let owner = app.stage.root();
	let background = &mut app.desktop.background;
	if let Some(timer) = background.timer.take() {
		app.ui.cancel_timer_for(owner, timer);
	}
	background.interval = app.session.settings.background.interval;
	let ms = f64::from(background.interval) * 1000.0;
	let generation = background.generation;
	background.timer = Some(app.ui.after_for(owner, ms, move |doc| {
		defer_tracked(doc, move |app| {
			let background = &mut app.desktop.background;
			if background.generation == generation {
				background.timer = None;
				// The next slide waits for a frame: a minimized window gets
				// none, whether or not its system reports it covered.
				app.ui.wake_at(app.ui.now);
			}
		});
	}));
}

fn load(app: &mut Tern, open: impl FnOnce() -> Result<Deck, String> + Send + 'static) {
	let generation = app.desktop.background.generation;
	let shuffle = app.session.settings.background.shuffle;
	let video_wake = app.service_wake(Capability::Background);
	let (tx, rx) = flume::bounded::<Result<(Deck, Option<Media>), String>>(1);
	let wake = app.ui.receive(app.stage.root(), rx, move |doc, result| {
		defer_tracked(doc, move |app| {
			if app.desktop.background.generation != generation {
				return;
			}
			match result {
				Ok((deck, Some(media))) if !watched(app) => {
					app.desktop.background.next = Some(Next::Show(Box::new((deck, media))));
				},
				Ok((deck, Some(media))) => show(app, deck, media),
				Ok((_, None)) => {},
				Err(error) => failed(&mut app.ui, &error),
			}
		});
	});
	if let Err(error) = blocking::run(Qos::Utility, move || {
		let result = open().and_then(|mut deck| {
			let media = deck.next(shuffle, &video_wake)?;
			Ok((deck, media))
		});
		if tx.send(result).is_ok() {
			wake.wake();
		}
	}) {
		failed(&mut app.ui, &error.to_string());
	}
}

fn failed(ui: &mut Document, error: &str) {
	stencil_kit::toast_level(
		ui,
		stencil_kit::ToastLevel::Error,
		&tr!("prefs.background.failed"),
		error,
	);
}

fn show(app: &mut Tern, deck: Deck, media: Media) {
	let owner = app.stage.root();
	let background = &mut app.desktop.background;
	playback::stop(background.playback.take());
	let (current, playback) = playback::start(&mut app.ui, owner, media);
	background.playback = playback;
	// A shorter interval can overtake the previous fade's cleanup timer.
	if let Some(old) = background.frame.and_then(|frame| frame.previous) {
		app.ui.remove_image(old.key);
	}
	let settings = &app.session.settings.background;
	let fade_ms = f64::from(settings.fade_ms).min(f64::from(settings.interval) * 500.0);
	let mut previous = background.frame.map(|frame| frame.current);
	if (!settings.crossfade || app.ui.reduced_motion)
		&& let Some(old) = previous.take()
	{
		app.ui.remove_image(old.key);
	}
	background.frame =
		Some(Frame { current, previous, start: app.ui.now, fade_ms, opacity: settings.opacity });
	if let Some(old) = previous {
		app.ui.after_for(owner, fade_ms, move |doc| {
			defer_tracked(doc, move |app| retire(app, old));
		});
	}
	playback::tick(app);
	if deck.has_next() {
		app.desktop.background.next = Some(Next::Draw(deck));
		schedule(app);
	}
	publish(app);
}

fn retire(app: &mut Tern, old: Slide) {
	if let Some(frame) = &mut app.desktop.background.frame
		&& frame.previous == Some(old)
	{
		frame.previous = None;
		app.ui.remove_image(old.key);
	}
}

fn publish(app: &mut Tern) {
	let frame = &mut app.desktop.background.frame;
	if let Some(frame) = frame {
		frame.opacity = app.session.settings.background.opacity;
	}
	for (_, _, grid) in app.stage.grid_handles() {
		apply(&mut app.ui, grid.root(), *frame);
	}
}

fn apply(ui: &mut Document, root: NodeId, wanted: Option<Frame>) {
	let shown = ui.painted::<Frame>(root).as_deref().copied();
	if shown == wanted {
		return;
	}
	match wanted {
		Some(frame) if shown.is_some() => {
			ui.update_painted(root, |old: &mut Frame| *old = frame);
		},
		Some(frame) => ui.set_painted(root, frame),
		None => ui.clear_painted(root),
	}
}

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::*;
	use crate::{session::Session, settings::Settings};

	fn photo() -> PathBuf {
		stencil_checkout::crate_dir!().join("goldens/fixtures/files/photo.jpg")
	}

	fn window(source: BackgroundSource) -> (Tern, flume::Receiver<()>) {
		let mut app = Tern::new(Session::new(Settings::default(), std::env::temp_dir(), true));
		let (tx, rx) = flume::bounded(1);
		app.ui.set_work_wake(stencil_thread::Wake::Channel(tx));
		app.session.settings.background.source = Some(source);
		app.session.settings.background.shuffle = false;
		app.session.settings.background.interval = 1;
		app.render();
		(app, rx)
	}

	fn wait_for(app: &mut Tern, rx: &flume::Receiver<()>, ready: impl Fn(&Background) -> bool) {
		let deadline = std::time::Instant::now() + Duration::from_secs(5);
		while !ready(&app.desktop.background) {
			rx.recv_deadline(deadline).expect("picture loaded");
			app.poll();
		}
	}

	#[test]
	fn a_covered_window_holds_both_in_flight_and_due_slides_until_visible() {
		let folder = tempfile::tempdir().unwrap();
		std::fs::copy(photo(), folder.path().join("a.jpg")).unwrap();
		let second = folder.path().join("b.jpg");
		std::fs::write(&second, b"not yet a picture").unwrap();
		let source = BackgroundSource::Folder(folder.path().to_string_lossy().into_owned());
		let (mut app, rx) = window(source);
		app.ui.set_occluded(true);
		wait_for(&mut app, &rx, |bg| matches!(bg.next, Some(Next::Show(_))));
		let root = app.stage.grid_handles().next().expect("shell").2.root();
		assert!(app.ui.painted::<Frame>(root).is_none());
		app.ui.set_occluded(false);
		tick(&mut app);
		let first = app
			.ui
			.painted::<Frame>(root)
			.expect("first slide")
			.current
			.key;

		app.ui.set_occluded(true);
		app.ui.update(app.ui.now + 3_000.0);
		app.ui.run_callbacks();
		app.drain_deferred();
		tick(&mut app);
		assert!(app.desktop.background.timer.is_none());
		assert!(matches!(app.desktop.background.next, Some(Next::Draw(_))));
		// Reading this slide while hidden would have discarded it as invalid.
		std::fs::copy(photo(), second).unwrap();
		app.ui.set_occluded(false);
		tick(&mut app);
		wait_for(&mut app, &rx, |bg| bg.frame.is_some_and(|f| f.current.key != first));
		assert_ne!(
			app.ui
				.painted::<Frame>(root)
				.expect("second slide")
				.current
				.key,
			first
		);
	}

	#[test]
	fn slides_wait_while_no_terminal_shows() {
		let folder = tempfile::tempdir().unwrap();
		for name in ["a.jpg", "b.jpg"] {
			std::fs::copy(photo(), folder.path().join(name)).unwrap();
		}
		let source = BackgroundSource::Folder(folder.path().to_string_lossy().into_owned());
		let (mut app, rx) = window(source);
		wait_for(&mut app, &rx, |bg| bg.frame.is_some());
		app.ui.update(app.ui.now + 3_000.0);
		app.ui.run_callbacks();
		app.drain_deferred();
		let panes: Vec<_> = app.stage.grid_handles().map(|(_, pane, _)| pane).collect();
		for &pane in &panes {
			app.ui.add_class(pane, "off");
		}
		tick(&mut app);
		assert!(app.desktop.background.timer.is_none(), "the slide is due");
		assert!(matches!(app.desktop.background.next, Some(Next::Draw(_))));
		for &pane in &panes {
			app.ui.remove_class(pane, "off");
		}
		tick(&mut app);
		assert!(app.desktop.background.next.is_none(), "its read started");
	}

	/// The default opacity over the harshest picture for each default theme.
	#[test]
	fn text_reads_over_a_white_or_black_picture_by_default() {
		let themes = crate::themes::Themes::builtin();
		let opacity = f32::from(BackgroundSettings::default().opacity) / 100.0;
		for (dark, picture) in [(true, 255.0), (false, 0.0)] {
			let theme = themes
				.get(themes.chosen(dark, None))
				.expect("default theme");
			let v = theme.variant;
			let behind = stencil_color::Rgb8(
				v.background
					.0
					.map(|c| (f32::from(c) + (picture - f32::from(c)) * opacity).round() as u8),
			);
			let text = v.foreground.contrast(behind);
			assert!(text >= 4.5, "{}: text {text:.2}", theme.name);
			// Colored output, and bright black for comments and hints.
			for i in [1, 2, 3, 4, 5, 6, 8] {
				let color = v.ansi[i].contrast(behind);
				assert!(color >= 3.0, "{}: color {i} {color:.2}", theme.name);
			}
		}
	}

	#[test]
	fn a_picture_follows_the_grid_as_it_becomes_an_agent_and_clears_immediately() {
		let (mut app, rx) = window(BackgroundSource::File(photo().display().to_string()));
		let (pane, _, grid) = app.stage.grid_handles().next().expect("shell");
		let root = grid.root();
		wait_for(&mut app, &rx, |bg| bg.frame.is_some());
		let image = app.ui.painted::<Frame>(root).expect("picture").current.key;
		app.session.pane_mut(pane).expect("shell").agent.command = Some("omp".into());
		app.session.settings.background.opacity = 23;
		app.render();
		let frame = *app.ui.painted::<Frame>(root).expect("agent picture");
		assert_eq!(frame.current.key, image);
		assert_eq!(frame.opacity, 23);
		app.session.settings.background.source = None;
		app.render();
		assert!(app.ui.painted::<Frame>(root).is_none());
	}
}
