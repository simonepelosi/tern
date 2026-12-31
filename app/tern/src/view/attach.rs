//! Attaching to a chat's prompt: the + of a touch client's composer
//! ([`tern_surface::Output::Attach`]).
//!
//! Its menu ([`menu`]) offers the photo library, the camera and the file
//! picker ([`PickSource`]; elsewhere than iOS and Android each is the file
//! picker). A picture goes to the pane's program as a pasted image
//! ([`Tern::paste_into`] with the picture alone as a flavor): a program
//! that reads pastes itself (mode 5522, as omp does) attaches it to the
//! prompt, wherever it runs, as it would a screenshot pasted on its own
//! machine. Any other file goes as a dropped one does: copied to the
//! pane's host first when that is another machine ([`super::upload`]), then
//! pasted by its path, which omp attaches. Once a picker is gone the prompt
//! has the keys again, to type on or to send. The composer offers the +
//! only to a program that reads pastes ([`super::surface::attaches`]).
//!
//! While no key row rides the keyboard (Settings › Keyboard › Show key row)
//! the menu also has the two keys a chat needs and a phone's keyboard
//! lacks ([`ChatKey`]): a new line, as Return sends, and Escape.
//!
//! A browser's own chooser already offers the three: on the web client
//! the + opens it at once, for pictures.

#[cfg(native)]
use std::{fs::File, io::Read as _, path::Path};
use std::{io, path::PathBuf};

#[cfg(native)]
use stencil_filetype::clipboard::PICTURE_HEAD;
use stencil_filetype::clipboard::{CHAT_PICTURES, sniff_picture};
use stencil_i18n::tr;
use stencil_kit::ToastLevel;
#[cfg(native)]
use stencil_kit::{Menu, MenuItem};
#[cfg(native)]
use stencil_ui::Key;
use stencil_ui::{Blob, NodeId};
use stencil_window::system::{DialogResult, FileFilter, OpenDialog, PickSource};
#[cfg(native)]
use tern_icons::Icon;

use super::{Tern, menus, touch::Haptic};
#[cfg(native)]
use crate::session::hosts;

/// Opens the + menu of pane `pane`'s composer over its button `anchor`
/// (which toggles it): Photo Library, Take Photo and Choose Files, each
/// asking its picker for what to attach ([`pick`]), then the keys the
/// keyboard lacks ([`ChatKey`]) unless the key row has them.
#[cfg(native)]
pub fn menu(app: &mut Tern, pane: u64, anchor: NodeId) {
	let item = |label: &str, icon: Icon, source: PickSource| {
		MenuItem::new(label)
			.lead(icon)
			.on_click(move |doc| super::defer(doc, move |app| pick(app, pane, source)))
	};
	// Its rows are a thumb's (`.tn-attach-menu`, phone.css).
	let mut menu = Menu::default().class("tn-attach-menu").items([
		item(&tr!("stage.attach.photo_library"), Icon::Image, PickSource::Photos),
		item(&tr!("stage.attach.take_photo"), Icon::Camera, PickSource::Camera),
		item(&tr!("stage.attach.choose_files"), Icon::Folder, PickSource::Files),
	]);
	let keys = app.session.focus_id() == Some(pane) && !super::extrakeys::shown(app);
	if keys {
		let key = |label: &str, icon: Icon, key: ChatKey| {
			MenuItem::new(label)
				.lead(icon)
				.on_click(move |doc| super::defer(doc, move |app| press(app, pane, key)))
		};
		menu = menu.items([
			MenuItem::separator(),
			key(&tr!("stage.attach.new_line"), Icon::CornerDownLeft, ChatKey::NewLine),
			key(&tr!("phone.extrakeys.key_escape"), Icon::X, ChatKey::Escape),
		]);
	}
	// In a short window it opens at the keys: a new line is the commonest pick.
	if menus::toggle_above(app, anchor, menu, keys).is_some() {
		super::touch::haptic(app, Haptic::Light);
	}
}

/// A key of the + menu.
#[cfg(native)]
#[derive(Clone, Copy)]
enum ChatKey {
	/// Breaks the line, as `^J` on the key row does.
	NewLine,
	/// Stops or cancels, as `esc` on the key row does.
	Escape,
}

/// Presses `key` in pane `pane`'s prompt, which gets back the keys that the tap
/// on the menu took: the keyboard stays up. Once the focus is in another pane
/// (a notification brought it forward under the open menu) the key goes
/// nowhere: it was not meant for the program there.
#[cfg(native)]
fn press(app: &mut Tern, pane: u64, key: ChatKey) {
	menus::close(app);
	if app.session.focus_id() != Some(pane) {
		return;
	}
	menus::retype(app);
	match key {
		ChatKey::NewLine => super::extrakeys::press_new_line(app),
		ChatKey::Escape => super::extrakeys::press_key(app, Key::Escape),
	}
}

/// Asks the browser's chooser for a picture to attach to pane `pane`'s
/// prompt: it offers the photo library, the camera and files itself.
#[cfg(wasm)]
pub fn menu(app: &mut Tern, pane: u64, _anchor: NodeId) {
	pick(app, pane, PickSource::Photos);
}

/// Asks for photos, a camera shot or files for pane `pane`'s prompt.
fn pick(app: &mut Tern, pane: u64, source: PickSource) {
	let pictures = || FileFilter {
		name:       tr!("stage.attach.images").into_owned(),
		extensions: CHAT_PICTURES
			.iter()
			.flat_map(|picture| picture.kind.extensions().iter().map(|&e| String::from(e)))
			.collect(),
	};
	let dialog = match source {
		PickSource::Files => OpenDialog {
			title: Some(tr!("stage.attach.attach_files").into_owned()),
			button: Some(tr!("stage.attach.attach").into_owned()),
			multiple: true,
			source,
			..OpenDialog::default()
		},
		PickSource::Photos | PickSource::Camera => OpenDialog {
			title: Some(tr!("stage.attach.attach_image").into_owned()),
			button: Some(tr!("stage.attach.attach").into_owned()),
			filters: vec![pictures()],
			multiple: source == PickSource::Photos,
			source,
			..OpenDialog::default()
		},
	};
	app.system
		.open_dialog_then(dialog, move |app: &mut Tern, result| {
			picked(app, pane, source, &result);
			// The + is the prompt's: whatever the picker answered, the prompt
			// has the keys once it is gone (the tap that opened it let go of
			// them, and the picker took the keyboard), to type on or to send.
			menus::retype(app);
		});
}

/// Reading one picked item: its type and bytes when it is a picture.
type PictureRead<'a> = io::Result<Option<(&'a str, Vec<u8>)>>;

/// The picker's answer, attached to pane `pane`'s prompt ([`attach`]).
fn picked(app: &mut Tern, pane: u64, source: PickSource, result: &DialogResult) {
	if let DialogResult::Open { files: paths, blobs } = result {
		attach(app, pane, source, paths, blobs);
	}
}

/// Attaches files another app shared with Tern ([`super::received`]) to
/// pane `pane`'s prompt, as the file picker's would be, and pastes the text
/// shared with them, their `caption`, behind them ([`super::ask::caption`]).
#[cfg(native)]
pub fn shared(app: &mut Tern, pane: u64, paths: &[PathBuf], caption: Option<&str>) {
	attach(app, pane, PickSource::Files, paths, &[]);
	if let Some(caption) = caption.filter(|text| !text.is_empty()) {
		super::ask::caption(app, pane, caption);
	}
}

/// A photo selection is an ordered series of pastes, not alternative
/// clipboard flavors of one image. A file selection stays a single drop.
fn attach(app: &mut Tern, pane: u64, source: PickSource, paths: &[PathBuf], blobs: &[Blob]) {
	if paths.is_empty() && blobs.is_empty() {
		return;
	}
	if source == PickSource::Files && paths.len() + blobs.len() > 1 {
		return files(app, pane, paths, blobs);
	}
	let mut attached = false;
	let mut paste = |name: &str, picture: PictureRead<'_>| match picture {
		Ok(Some((mime, bytes))) => {
			tracing::debug!(pane, mime, bytes = bytes.len(), "picture attached");
			app.paste_into(pane, "", vec![(String::from(mime), bytes)]);
			attached = true;
		},
		Err(why) => failed(app, name, &why.to_string()),
		Ok(None) if source != PickSource::Files => {
			failed(app, name, &tr!("stage.attach.unsupported_picture"));
		},
		Ok(None) => files(app, pane, paths, blobs),
	};
	for blob in blobs {
		let picture = sniff_picture(&blob.bytes).map(|kind| (kind.mime(), blob.bytes.to_vec()));
		paste(&blob.name, Ok(picture));
	}
	#[cfg(native)]
	for path in paths {
		paste(&super::upload::name_of(path), picture_at(path));
	}
	if attached {
		super::touch::haptic(app, Haptic::Success);
	}
}

/// Hands the chosen files to pane `pane` as a drop does: those with a path
/// here through the pane's paste ([`super::window::paste_files`], which
/// copies them to another machine's pane first), those a picker handed
/// over whole (Android's documents) copied to the pane's host and pasted
/// by their paths there.
#[cfg(native)]
fn files(app: &mut Tern, pane: u64, paths: &[PathBuf], blobs: &[Blob]) {
	if !paths.is_empty() {
		super::window::paste_files(app, pane, paths.to_vec());
	}
	let Some(first) = blobs.first() else {
		return;
	};
	let host = hosts::host_of(pane);
	if hosts::on_this_machine(host) {
		failed(app, &first.name, &tr!("stage.attach.it_has_no_path_on_this_machine"));
		return;
	}
	let target = super::upload::Target::Pane { pane, paste: true };
	super::upload::start_blobs(app, host, blobs.to_vec(), target);
}

/// The web client attaches pictures alone: a browser's files have no path,
/// and its host takes none of them.
#[cfg(wasm)]
fn files(app: &mut Tern, _pane: u64, _: &[PathBuf], blobs: &[Blob]) {
	if let Some(first) = blobs.first() {
		failed(app, &first.name, &tr!("stage.attach.unsupported_picture"));
	}
}

/// Says `name` couldn't be attached, and `why`.
pub(super) fn failed(app: &mut Tern, name: &str, why: &str) {
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Error,
		&tr!("stage.attach.couldn_t_attach", name = AsRef::<str>::as_ref(&name)),
		why,
	);
	super::touch::haptic(app, Haptic::Error);
}

/// The picture in the file at `path`, as [`mime_of`] its first bytes tell
/// (its type and bytes); `None` for any other file, which is not read
/// further.
///
/// # Errors
/// The file can't be opened or read.
#[cfg(native)]
fn picture_at(path: &Path) -> io::Result<Option<(&'static str, Vec<u8>)>> {
	let mut file = File::open(path)?;
	let mut bytes = Vec::new();
	// Enough for every type's signature.
	file
		.by_ref()
		.take(PICTURE_HEAD as u64)
		.read_to_end(&mut bytes)?;
	let Some(kind) = sniff_picture(&bytes) else {
		return Ok(None);
	};
	file.read_to_end(&mut bytes)?;
	Ok(Some((kind.mime(), bytes)))
}

#[cfg(test)]
mod tests {
	use super::picture_at;
	#[cfg(desktop)]
	use super::{Tern, shared};
	#[cfg(desktop)]
	use crate::{session::Session, settings::Settings};

	/// What a program's link was handed.
	#[cfg(desktop)]
	#[derive(Debug, PartialEq, Eq)]
	enum Sent {
		Typed(Vec<u8>),
		/// A paste's text, and its other flavors' types.
		Pasted(String, Vec<String>),
	}

	#[cfg(desktop)]
	impl Sent {
		fn typed(text: &str) -> Self {
			Self::Typed(text.as_bytes().to_vec())
		}

		fn text(text: &str) -> Self {
			Self::Pasted(text.to_owned(), Vec::new())
		}

		fn png() -> Self {
			Self::Pasted(String::new(), vec![String::from("image/png")])
		}
	}

	/// A window whose focused pane's program turned `modes` on.
	#[cfg(desktop)]
	fn program(modes: &[u8]) -> (Tern, u64, flume::Receiver<Sent>) {
		struct Heard(flume::Sender<Sent>);
		impl stencil_term::Link for Heard {
			fn write(&mut self, bytes: &[u8]) {
				self.0.send(Sent::Typed(bytes.to_vec())).unwrap();
			}

			fn resize(&mut self, _: u16, _: u16, _: u16, _: u16) {}

			fn paste(&mut self, text: &str, flavors: Vec<(String, Vec<u8>)>) {
				let kinds = flavors.into_iter().map(|(mime, _)| mime).collect();
				self.0.send(Sent::Pasted(text.to_owned(), kinds)).unwrap();
			}

			fn exit_status(&mut self) -> Option<i32> {
				None
			}

			fn clear(&mut self) {}
		}

		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, std::env::temp_dir(), true));
		let pane = app.session.focus_id().expect("a pane");
		let mut screen = stencil_term::Screen::new(80, 24);
		screen.feed(modes);
		let (tx, rx) = flume::unbounded();
		let term = stencil_term::Terminal::remote(screen, Heard(tx), &stencil_term::Inbox::new());
		app.session.pane_mut(pane).expect("the pane").term = Some(term);
		(app, pane, rx)
	}

	/// A picture's file, in the folder returned with it.
	#[cfg(desktop)]
	fn picture() -> (tempfile::TempDir, std::path::PathBuf) {
		let dir = tempfile::tempdir().expect("a temporary directory");
		let mut png = Vec::new();
		stencil_image::encode_png(2, 2, &[stencil_color::Rgba8::new(9, 8, 7, 255); 4], &mut png)
			.expect("a PNG");
		let path = dir.path().join("shot.png");
		std::fs::write(&path, png).unwrap();
		(dir, path)
	}

	/// omp reads one paste event at a time, so only the picture is one. That
	/// is the caption's alone: a later paste is an event again, though the
	/// program never read the picture's.
	#[cfg(desktop)]
	#[test]
	fn only_a_pictures_caption_is_typed_bracketed() {
		let (_dir, shot) = picture();
		let (mut app, pane, rx) = program(b"\x1b[?2004h\x1b[?5522h");
		shared(&mut app, pane, std::slice::from_ref(&shot), Some("look\r\nhere"));
		app.paste_into(pane, "later", Vec::new());
		super::super::ask::paste(&mut app, pane, "shared text", Vec::new());
		assert_eq!(rx.drain().collect::<Vec<_>>(), [
			Sent::png(),
			Sent::typed("\x1b[200~look\nhere\x1b[201~"),
			Sent::text("later"),
			Sent::text("shared text"),
		]);
		shared(&mut app, pane, &[shot], Some(""));
		assert_eq!(rx.drain().collect::<Vec<_>>(), [Sent::png()], "no caption, no empty bracket");
	}

	/// Without mode 2004 the brackets would be typed out.
	#[cfg(desktop)]
	#[test]
	fn a_caption_is_an_ordinary_paste_to_a_program_without_bracketed_paste() {
		let (_dir, shot) = picture();
		let (mut app, pane, rx) = program(b"\x1b[?5522h");
		shared(&mut app, pane, &[shot], Some("look"));
		assert_eq!(rx.drain().collect::<Vec<_>>(), [Sent::png(), Sent::text("look")]);
	}

	/// A file no program reads as a picture goes by its path, a paste event
	/// as well: its caption must not be a second one.
	#[cfg(desktop)]
	#[test]
	fn a_caption_follows_a_file_pasted_by_its_path() {
		let dir = tempfile::tempdir().expect("a temporary directory");
		let odd = dir.path().join("odd.png");
		std::fs::write(&odd, b"not a picture's first bytes").unwrap();
		let (mut app, pane, rx) = program(b"\x1b[?2004h\x1b[?5522h");
		shared(&mut app, pane, &[odd], Some("look"));
		let sent: Vec<_> = rx.drain().collect();
		let pasted = sent
			.iter()
			.position(|s| matches!(s, Sent::Pasted(text, _) if text.contains("odd.png")));
		let typed = sent
			.iter()
			.position(|s| *s == Sent::typed("\x1b[200~look\x1b[201~"));
		assert!(pasted.is_some() && pasted < typed, "{sent:?}");
		assert_eq!(
			sent
				.iter()
				.filter(|s| matches!(s, Sent::Pasted(..)))
				.count(),
			1,
			"{sent:?}"
		);
	}

	/// A caption's control codes wait for a yes, and go in as their symbols
	/// even then: nothing in it ends the bracket. With confirming off they do
	/// at once.
	#[cfg(desktop)]
	#[test]
	fn a_captions_control_codes_never_reach_the_program() {
		use stencil_window::system::{DialogResult, answer_dialog};
		let caption = "a\x1b[20\x1b_tsp;e;{\"ev\":\"ack\",\"sf\":\"s:1\"}\x1b\\1~\x03b";
		let harmless =
			Sent::typed("\x1b[200~a␛[20␛_tsp;e;{\"ev\":\"ack\",\"sf\":\"s:1\"}␛\\1~␃b\x1b[201~");
		let (_dir, shot) = picture();
		let (mut app, pane, rx) = program(b"\x1b[?2004h\x1b[?5522h");
		for (button, pastes) in [(1, false), (0, true)] {
			shared(&mut app, pane, std::slice::from_ref(&shot), Some(caption));
			assert_eq!(rx.drain().collect::<Vec<_>>(), [Sent::png()], "the caption waits");
			let [id] = app.system.dialogs().collect::<Vec<_>>()[..] else {
				panic!("one paste question is open");
			};
			answer_dialog(&mut app, id, DialogResult::Message { button, checked: false });
			let sent: Vec<_> = rx.drain().collect();
			assert_eq!(sent.len(), usize::from(pastes), "button {button}: {sent:?}");
			assert!(sent.iter().all(|s| *s == harmless), "{sent:?}");
		}
		app.session.settings.paste.confirm = false;
		app.session.settings.paste.replace_dangerous_control_codes = false;
		shared(&mut app, pane, &[shot], Some(caption));
		assert_eq!(rx.drain().collect::<Vec<_>>(), [Sent::png(), harmless]);
	}

	/// A chosen file is a picture by its first bytes, whatever it is named,
	/// and read whole only then.
	#[test]
	fn a_chosen_file_is_a_picture_by_its_first_bytes() {
		let dir = tempfile::tempdir().expect("a temporary directory");
		let mut png = Vec::new();
		stencil_image::encode_png(2, 2, &[stencil_color::Rgba8::new(9, 8, 7, 255); 4], &mut png)
			.expect("a PNG");
		let (shot, notes) = (dir.path().join("shot.bin"), dir.path().join("notes.png"));
		std::fs::write(&shot, &png).unwrap();
		std::fs::write(&notes, b"plain notes, long enough to pass any signature").unwrap();
		assert_eq!(picture_at(&shot).unwrap(), Some(("image/png", png)));
		assert_eq!(picture_at(&notes).unwrap(), None, "a text named .png is a file");
		assert!(picture_at(&dir.path().join("gone")).is_err());
	}
}
