//! One local Vim configuration per window, independent of the open files'
//! hosts.

use std::{
	fmt::Write as _,
	io::{self, Read as _},
};

use stencil_code::Vimrc;
use stencil_i18n::tr;
use stencil_kit::{ToastLevel, toast_level};
use stencil_thread::{Qos, blocking};

use super::*;
use crate::settings::FileSettings;

const MAX_BYTES: u64 = 1 << 20;

fn source(files: &FileSettings, ephemeral: bool) -> Option<&str> {
	if !files.vim_mode || !files.use_vimrc {
		return None;
	}
	let path = files.vimrc_path.trim();
	// Only tests may opt a headless window into an explicit fixture. Never
	// let a headless window resolve a default or home-relative path.
	if ephemeral && !(cfg!(test) && Path::new(path).is_absolute()) {
		return None;
	}
	Some(match path {
		"" if cfg!(windows) => "~/_vimrc",
		"" => "~/.vimrc",
		path => path,
	})
}

/// Clear the old settings before the stage updates drafts and file panes.
pub(super) struct Import;

impl Reaction for Import {
	type Props = ();

	const INPUTS: &'static [reactive::Input] = &[reactive::Input::Session, reactive::Input::Local];
	const PHASE: Phase = Phase::Layout;

	fn react(app: &mut Tern, owner: NodeId, _: &(), _: Change) {
		let wanted = source(&app.session.settings.files, app.session.ephemeral());
		if app.files.vimrc_path.as_deref() == wanted {
			return;
		}
		app.files.vimrc = None;
		app.files.vimrc_path = wanted.map(Arc::from);
		let Some(path) = app.files.vimrc_path.clone() else {
			return;
		};
		let (tx, rx) = flume::bounded::<(Arc<str>, io::Result<Vimrc>)>(1);
		let wake = app.ui.receive(owner, rx, |doc, (request, result)| {
			crate::view::defer(doc, move |app| {
				// A → B → A must discard the first A's reply, too.
				if app
					.files
					.vimrc_path
					.as_ref()
					.is_some_and(|p| Arc::ptr_eq(p, &request))
					&& source(&app.session.settings.files, app.session.ephemeral())
						== Some(request.as_ref())
				{
					apply(app, result);
				}
			});
		});
		if let Err(error) = blocking::run(Qos::User, move || {
			let result = load(&path);
			if tx.send((path, result)).is_ok() {
				wake.wake();
			}
		}) {
			apply(app, Err(error));
		}
	}
}

fn load(path: &str) -> io::Result<Vimrc> {
	let path = paths::expand_home(Path::new(path));
	if !path.is_absolute() {
		return Err(io::Error::new(
			io::ErrorKind::InvalidInput,
			tr!("cli.plugins_cx_lsp.absolute_path").into_owned(),
		));
	}
	let file = crate::files::disk::open_read(&path)?;
	let meta = file.metadata()?;
	if !meta.is_file() {
		return Err(io::Error::other(tr!("cli.files_disk.not_a_regular_file").into_owned()));
	}
	let too_large = || {
		io::Error::new(
			io::ErrorKind::FileTooLarge,
			tr!("blocks.notebook.file_too_large").into_owned(),
		)
	};
	if meta.len() > MAX_BYTES {
		return Err(too_large());
	}
	// Bound the read as well: the file can grow after the stat. Never apply
	// a truncated prefix (it might split a directive or an unsupported block).
	let mut text = String::with_capacity(meta.len() as usize + 1);
	if file.take(MAX_BYTES + 1).read_to_string(&mut text)? as u64 > MAX_BYTES {
		return Err(too_large());
	}
	Ok(Vimrc::parse(&text))
}

fn apply(app: &mut Tern, result: io::Result<Vimrc>) {
	match result {
		Ok(config) => {
			if let [first, rest @ ..] = config.skipped.as_slice() {
				let mut lines = first.to_string();
				for line in rest.iter().take(7) {
					let _ = write!(lines, ", {line}");
				}
				if rest.len() > 7 {
					let _ = write!(lines, ", … (+{})", rest.len() - 7);
				}
				toast_level(&mut app.ui, ToastLevel::Warning, &tr!("prefs.vimrc_skipped"), &lines);
			}
			app.files.vimrc = Some(Arc::new(config));
		},
		Err(error) => toast_level(
			&mut app.ui,
			ToastLevel::Error,
			&tr!("prefs.vimrc_read_failed"),
			&error.to_string(),
		),
	}
}

#[cfg(test)]
mod tests {
	use std::fs;

	use super::*;

	#[test]
	fn requires_both_switches_and_never_reads_home_headless() {
		let mut files = FileSettings { vim_mode: true, ..FileSettings::default() };
		assert_eq!(source(&files, false), None);
		files.use_vimrc = true;
		assert_eq!(source(&files, true), None);
		let default = source(&files, false).unwrap();
		assert_eq!(
			default,
			if cfg!(windows) {
				"~/_vimrc"
			} else {
				"~/.vimrc"
			}
		);
		files.vimrc_path = "~/dotfiles/vimrc".into();
		assert_eq!(source(&files, false), Some("~/dotfiles/vimrc"));
		assert_eq!(source(&files, true), None);
		files.vim_mode = false;
		assert_eq!(source(&files, false), None);
	}

	#[test]
	fn reads_only_the_selected_file_and_keeps_line_numbers() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("custom vimrc");
		fs::write(&path, "set clipboard=unnamedplus\nsource other.vim\n").unwrap();
		let config = load(path.to_str().unwrap()).unwrap();
		assert!(config.clipboard);
		assert_eq!(config.skipped, [2]);
		assert_eq!(load(".vimrc").unwrap_err().kind(), io::ErrorKind::InvalidInput);
	}

	#[test]
	fn an_open_file_pastes_external_text_and_saves_with_the_leader() {
		use std::time::Instant;

		use stencil_harness::{Harness as _, Session, Viewport};
		use stencil_window::App as _;

		use crate::view::draft;

		stencil_platform::set_app_identity(Tern::identity());
		let dir = tempfile::tempdir().unwrap();
		let root = std::path::absolute(dir.path()).unwrap();
		let path = root.join("message.txt");
		let rc = root.join("test.vimrc");
		fs::write(&path, "aab").unwrap();
		fs::write(
			&rc,
			r#"
set clipboard=unnamedplus
let mapleader = " "
nnoremap <Leader>w :w<CR>
inoremap jk <Esc>
"#,
		)
		.unwrap();
		let mut session = Session::<Tern>::new(Vec::new()).unwrap();
		let size = Viewport { width: 1120.0, height: 760.0, scale: 1.0 };
		session.open("vimrc", root, size, false, "").unwrap();
		let run = |session: &mut Session<Tern>, line: &str| {
			session
				.control(line)
				.0
				.unwrap_or_else(|e| panic!("{line}: {e}"));
		};
		run(&mut session, "ready");
		run(&mut session, &format!("file open {:?} split", path.to_string_lossy()));
		run(&mut session, "file wait");
		let app = session.app();
		let pane = focused(app).unwrap();
		app.session.settings.files.vim_mode = true;
		app.session.settings.files.vimrc_path = rc.into_os_string().into_string().unwrap();
		app.render();

		// Space w must leave an actual edit unsaved until the user opts in.
		for line in ["file goto 1:1", "key x", "key Space", "key w", "file wait saved"] {
			run(&mut session, line);
		}
		assert_eq!(text(session.app(), pane).as_deref(), Some("ab"));
		assert_eq!(fs::read_to_string(&path).unwrap(), "aab");

		let app = session.app();
		app.session.settings.files.use_vimrc = true;
		app.session.save_settings();
		app.render();
		let start = Instant::now();
		while session.app().files.vimrc.is_none() {
			assert!(start.elapsed() < Tern::TIMEOUT, "timed out importing the selected vimrc");
			session.idle();
			std::thread::yield_now();
		}
		let app = session.app();
		assert_eq!(focused(app), Some(pane));
		let root = app.ui.root();
		app.ui.set_state(root, stencil_window::ClipboardData {
			text: Some("external".into()),
			..Default::default()
		});
		for line in [
			"file goto 1:1",
			"key i",
			"key j",
			"key k",
			"key p",
			"key Space",
			"key w",
			"file wait saved",
		] {
			run(&mut session, line);
		}
		assert_eq!(fs::read_to_string(path).unwrap(), "aexternalb");

		// Both the literal command and the imported mapping must apply the
		// edited draft back to its owner, not just dismiss the overlay.
		let app = session.app();
		app.session
			.pane_mut(pane)
			.unwrap()
			.keep_unsent("draft".into());
		for (write, expected) in
			[(&["key :", "key w", "key Enter"][..], "raft"), (&["key Space", "key w"][..], "aft")]
		{
			assert!(draft::open(session.app(), pane));
			run(&mut session, "key x");
			for line in write {
				run(&mut session, line);
			}
			let app = session.app();
			assert!(!draft::is_open(app));
			assert_eq!(app.session.pane(pane).unwrap().unsent.as_deref(), Some(expected));
		}
	}

	#[test]
	fn never_applies_a_prefix_of_an_oversized_file() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join(".vimrc");
		fs::write(&path, "set clipboard=unnamed\n").unwrap();
		fs::File::options()
			.write(true)
			.open(&path)
			.unwrap()
			.set_len(MAX_BYTES + 1)
			.unwrap();
		assert_eq!(load(path.to_str().unwrap()).unwrap_err().kind(), io::ErrorKind::FileTooLarge);
	}
}
