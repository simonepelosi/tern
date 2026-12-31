use stencil_harness::{Session, Viewport};
use tern::{
	settings::{NewBlocks, TabDir},
	view::Tern,
};

#[track_caller]
fn run(window: &mut Session<Tern>, command: &str) {
	window
		.control(command)
		.0
		.unwrap_or_else(|err| panic!("{command}: {err}"));
}

#[test]
fn folder_edit_follows_a_renamed_session_but_not_its_replacement() {
	let tmp = tempfile::tempdir().unwrap();
	let home = tmp.path();
	let project = home.join("project files");
	std::fs::create_dir(&project).unwrap();
	stencil_platform::set_app_identity(<Tern as stencil_window::App>::identity());
	let args = vec![String::from("--dir"), home.to_string_lossy().into_owned()];
	let mut window = Session::<Tern>::new(args).expect("a GPU and a boot");
	let viewport = Viewport { width: 1200.0, height: 800.0, scale: 1.0 };
	window
		.open("session-start-folder", home.to_owned(), viewport, false, "")
		.unwrap();
	let settings = &mut window.app().session.settings;
	settings.new_tabs = TabDir::Home;
	settings.new_blocks = NewBlocks::Shell;
	settings.start_folder = home.to_string_lossy().replace('\\', "/");
	run(&mut window, "ready");
	run(&mut window, "session rename Primary");
	let path = project.to_string_lossy().replace('\\', "/");
	let primary = window.app().session.space;
	let focus = window.app().session.focus_id();
	for replace in [false, true] {
		run(&mut window, "session new Website");
		let target = window.app().session.space;
		for command in ["session switch Primary", "sessions", "type Website", "key F3"] {
			run(&mut window, command);
		}
		run(&mut window, r#"expect-node ".tn-session-start-folder:not(.closing) input:focus""#);
		run(&mut window, &format!("type {path:?}"));
		let app = window.app();
		if replace {
			app.session.close_space(target);
			app.session.new_space(Some("Website".into()));
			app.session.switch_space(primary);
		} else {
			app.session.rename_space(target, "Storefront".into());
		}
		app.render();
		run(&mut window, "key Enter");
		assert_eq!(window.app().session.space, primary);
		assert_eq!(window.app().session.focus_id(), focus);
		assert!(!tern::view::menus::editing(window.app()));
		run(&mut window, "key Escape");
		let name = if replace { "Website" } else { "Storefront" };
		run(&mut window, &format!("session switch {name}"));
		run(&mut window, "tab new");
		run(&mut window, "ready");
		let actual = &window.app().session.focused().unwrap().dir.path;
		let expected = if replace { home } else { &project };
		assert_eq!(actual.canonicalize().unwrap(), expected.canonicalize().unwrap());
	}
}
