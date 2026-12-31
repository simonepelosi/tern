//! Live smoke test for an accessory app (macOS, Windows, Linux): a process
//! whose only UI is a tray icon. Its window is never shown and it has no
//! Dock icon, app switcher entry or taskbar button. The tray has a template
//! icon, a title (macOS), a tooltip (Windows and Linux) and a menu with a
//! header, two actions, a check item that toggles, a submenu, a separator
//! and Quit; without the menu (`--no-menu`) clicking the icon reports a
//! click instead.
//!
//! Every menu choice and tray click is logged; `STENCIL_LOG=info` shows
//! them on standard error:
//!
//! ```sh
//! STENCIL_LOG=info cargo run -p stencil-platform --example tray --features tray
//! ```

use std::sync::Arc;

use stencil_color::Rgba8;
use stencil_platform::{
	Action, App, Event, FrameTime, Host, Image, Menu, Size, Tray, WindowOptions,
};

/// The tray's state.
struct Accessory {
	/// The tray has a menu (else clicks arrive as [`Event::TrayClick`]).
	menu:   bool,
	/// The check item is on.
	notify: bool,
}

impl Accessory {
	/// The tray for the current state.
	fn tray(&self) -> Tray {
		let menu = Menu::new()
			.header("2 Sessions")
			.item(Action::new("show", "Show Sessions"))
			.item(Action::new("new", "New Session"))
			.item(Action::new("notify", "Notify When Idle").checked(self.notify))
			.submenu(
				"Sessions",
				Menu::new()
					.item(Action::new("session-build", "build"))
					.item(Action::new("session-deploy", "deploy")),
			)
			.separator()
			.item(Action::new("quit", "Quit"));
		Tray {
			icon:    Some(terminal()),
			title:   Some(String::from("Tray")),
			tooltip: Some(String::from("Stencil tray example")),
			menu:    self.menu.then_some(menu),
		}
	}
}

/// An 18 pt (@2x) template icon: a terminal window with a prompt.
fn terminal() -> Image {
	const SIZE: u32 = 36;
	/// Half the stroke width in pixels.
	const HALF_STROKE: f64 = 1.5;
	/// The prompt's chevron and cursor as line segments.
	const STROKES: [[stencil_math::DVec2; 2]; 3] = [
		[stencil_math::DVec2::new(10.0, 12.5), stencil_math::DVec2::new(15.5, 18.0)],
		[stencil_math::DVec2::new(15.5, 18.0), stencil_math::DVec2::new(10.0, 23.5)],
		[stencil_math::DVec2::new(19.0, 23.5), stencil_math::DVec2::new(26.0, 23.5)],
	];
	// Distance to the outline of the window: a rounded rect around the
	// center.
	let frame = |x: f64, y: f64| {
		let (half_width, half_height, radius) = (15.5, 13.0, 5.0);
		let d = stencil_math::DVec2::new(
			(x - 18.0).abs() - (half_width - radius),
			(y - 18.0).abs() - (half_height - radius),
		);
		let o = d.max(stencil_math::DVec2::ZERO);
		(o.length() + d.max_element().min(0.0) - radius).abs()
	};
	// Distance to a line segment.
	let segment = |x: f64, y: f64, [a, b]: [stencil_math::DVec2; 2]| {
		let p = stencil_math::DVec2::new(x, y);
		let d = b - a;
		let along = ((p - a).dot(d) / d.dot(d)).clamp(0.0, 1.0);
		(p - (a + d * along)).length()
	};
	let mut pixels = vec![Rgba8::TRANSPARENT; (SIZE * SIZE) as usize];
	for y in 0..SIZE {
		for x in 0..SIZE {
			let (px, py) = (f64::from(x) + 0.5, f64::from(y) + 0.5);
			let distance = STROKES
				.iter()
				.map(|&stroke| segment(px, py, stroke))
				.fold(frame(px, py), f64::min);
			// One pixel of falloff around the stroke's edge.
			let coverage = (HALF_STROKE + 0.5 - distance).clamp(0.0, 1.0);
			pixels[(y * SIZE + x) as usize] = Rgba8::new(0, 0, 0, (coverage * 255.0).round() as u8);
		}
	}
	Image {
		width:    SIZE,
		height:   SIZE,
		scale:    2.0,
		pixels:   Arc::from(pixels),
		template: true,
	}
}

impl App for Accessory {
	fn attached(&mut self, host: &mut Host) {
		host.set_tray(Some(&self.tray()));
	}

	fn resized(&mut self, _host: &mut Host, _size: Size, _scale: f64) {}

	fn frame(&mut self, _host: &mut Host, _time: FrameTime) {}

	fn event(&mut self, host: &mut Host, event: Event) -> bool {
		match event {
			Event::Menu(id) => {
				tracing::info!(id = %id, "menu item chosen");
				match id.as_str() {
					"notify" => {
						self.notify = !self.notify;
						host.set_tray(Some(&self.tray()));
					},
					"quit" => host.quit(),
					_ => {},
				}
				true
			},
			Event::TrayClick => {
				tracing::info!("tray clicked");
				true
			},
			_ => false,
		}
	}
}

fn main() {
	stencil_trace::init(stencil_trace::Config::new("Tray", "tray").without_file());
	stencil_platform::set_app_identity(stencil_platform::AppIdentity {
		id:     String::from("com.example.platform-tray"),
		name:   String::from("Tray"),
		icon:   None,
		bundle: stencil_platform::BundleConfig::DEFAULT,
	});
	let options = WindowOptions {
		title: String::from("Tray"),
		accessory: true,
		visible: false,
		..WindowOptions::default()
	};
	stencil_platform::run(options, Accessory {
		menu:   !std::env::args().any(|arg| arg == "--no-menu"),
		notify: true,
	});
}
