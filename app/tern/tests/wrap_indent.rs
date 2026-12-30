//! Changing Wrapping indent reflows an open source editor without editing its
//! text.

use std::fs;

use stencil_code::CodeHandle;
use stencil_harness::{Session, Viewport};
use tern::view::Tern;

fn run(session: &mut Session<Tern>, line: &str) {
	session
		.control(line)
		.0
		.unwrap_or_else(|e| panic!("{line}: {e}"));
}

fn change(session: &mut Session<Tern>, selector: &str) {
	run(session, "prefs files");
	run(session, r#"prefs search "wrap""#);
	run(session, &format!("click {selector:?}"));
	run(session, "prefs close");
	run(session, "wait 100");
}

#[test]
fn wrapping_indent_reflows_open_markdown_source_and_plain_text() {
	let dir = tempfile::tempdir().expect("a scratch directory");
	let paragraph = "Show both results on the same page for comparison. Keep the notes under each \
	                 result so the differences are easy to see without switching back and forth.";
	let text = format!("{paragraph}\n\t{paragraph}");
	for ext in ["md", "txt"] {
		let path = dir.path().join(format!("notes.{ext}"));
		fs::write(&path, &text).expect("write the file");
		let mut session = Session::<Tern>::new(Vec::new()).expect("a GPU and a boot");
		let viewport = Viewport { width: 900.0, height: 700.0, scale: 1.0 };
		session
			.open("wrapping-indent", dir.path().to_path_buf(), viewport, false, "")
			.expect("tern boots");
		run(&mut session, "ready");
		run(&mut session, &format!("file open {:?} split", path.to_string_lossy()));
		if ext == "md" {
			run(&mut session, "file mode source");
		}
		run(&mut session, "wait 300");
		let ui = &session.app().ui;
		let code = CodeHandle::from_root(ui.query_all(".tn-pane.file .ed-code").unwrap()[0]);

		for (choice, expected) in [
			(None, [2_u8, 6]),
			(Some(2), [0, 4]),
			(Some(1), [0, 0]),
			(Some(3), [2, 6]),
			(Some(1), [0, 0]),
		] {
			if let Some(choice) = choice {
				let selector =
					format!(r#".pf-seg[aria-label="Wrapping indent"] button:nth-of-type({choice})"#);
				change(&mut session, &selector);
			}
			code
				.with(&mut session.app().ui, |ui, view, doc| {
					assert_eq!(doc.text.to_string(), text, "reflow must not edit {ext}");
					for (line, indent) in expected.into_iter().enumerate() {
						let range = doc.text.line_range(line);
						let first = view.byte_rect(ui, doc, range.start).expect("first row");
						let (byte, rect) = range
							.skip(1)
							.find_map(|at| {
								view
									.byte_rect(ui, doc, at)
									.filter(|r| r.y > first.y)
									.map(|r| (at, r))
							})
							.expect("line still wraps");
						assert!(
							(rect.x - first.x - f32::from(indent) * first.w).abs() < 0.1,
							"{ext}, line {line}, choice {choice:?}: {rect:?}"
						);
						assert_eq!(
							view.offset_at(ui, doc, rect.x + rect.w * 0.25, rect.center().y),
							Some(byte)
						);
					}
				})
				.expect("the same editor stays open");
		}

		let end = text.len();
		run(&mut session, &format!("file select {end} {end}"));
		run(&mut session, "key Enter");
		code
			.with(&mut session.app().ui, |_, _, doc| {
				assert_eq!(doc.text.to_string(), format!("{text}\n\t"));
			})
			.expect("editor still open");

		change(&mut session, r#"[aria-label="Wrap text"]"#);
		change(&mut session, r#".pf-seg[aria-label="Wrapping indent"] button:nth-of-type(3)"#);
		assert!(
			!code
				.view(&session.app().ui)
				.expect("editor still open")
				.wraps()
		);
	}
}
