//! GPUs that stopped responding while the window drew
//! ([`stencil_window::GpuPolicy::hung`]).
//!
//! On the Automatic renderer a hang records the adapter in the state
//! directory ([`HungGpus`], [`crate::gpu`]), so the next start draws
//! without it, and asks once per
//! process whether to restart now in a native message box: AppKit draws it,
//! so it shows while the GPU is stuck. Settings › Advanced › Rendering lists
//! the GPUs recorded and forgets them ([`forget`]). Headless sessions keep
//! the record in memory, never in the user's state directory.
//!
//! A device the system removed or reset ([`stencil_window::Doc::gpu_lost`])
//! draws nothing more: [`lost`] asks once per process whether to restart.

use std::{
	path::PathBuf,
	sync::atomic::{AtomicBool, Ordering},
};

use stencil_i18n::tr;
use stencil_ui::gfx::GpuInfo;
use stencil_window::{
	HungGpus,
	system::{DialogResult, MessageBox, MessageKind},
};

use super::{Tern, commands::Command};
use crate::settings::Renderer;

/// The restart question was asked in this process (by any window).
static ASKED: AtomicBool = AtomicBool::new(false);
/// The lost device was reported in this process (by any window).
static LOST: AtomicBool = AtomicBool::new(false);

/// What a window knows of the GPUs that hung.
#[derive(Debug, Default)]
pub struct Hangs {
	/// The GPUs recorded as hung (in memory only for headless sessions or
	/// without a state directory).
	gpus:    HungGpus,
	/// The Renderer setting the window's device opened for: another one
	/// takes a restart.
	started: Renderer,
}

/// The window renders ([`stencil_window::Doc::gpu`]): reads the GPUs
/// recorded as hung, unless the session leaves no files behind.
pub fn attach(app: &mut Tern) {
	let dir = if app.session.ephemeral() {
		None
	} else {
		crate::gpu::dir()
	};
	attach_in(app, dir);
}

/// [`attach`] with the record in `dir`.
fn attach_in(app: &mut Tern, dir: Option<PathBuf>) {
	app.hangs.gpus = HungGpus::open(dir);
	app.hangs.started = app.session.settings.renderer;
}

/// Whether the Renderer setting changed since the window's device opened,
/// so a restart would draw with another one.
pub fn restart_pending(app: &Tern) -> bool {
	app.session.settings.renderer != app.hangs.started
}

/// The GPUs recorded as hung, oldest first.
pub fn hung(app: &Tern) -> &[String] {
	app.hangs.gpus.names()
}

/// Forgets the GPUs recorded as hung: Automatic tries them again from the
/// next start.
pub fn forget(app: &mut Tern) {
	app.hangs.gpus.forget();
	super::prefs::refresh(app);
	app.render();
}

/// The device `info` names hung on command buffers (`hangs` in this
/// process so far).
///
/// On the Automatic renderer, unless it is the CPU renderer, records it
/// and asks once per process whether to restart without it.
pub fn stopped(app: &mut Tern, info: &GpuInfo, hangs: u64) {
	let renderer = app.session.settings.renderer;
	tracing::warn!(gpu = %info, hangs, ?renderer, "the gpu stopped responding");
	if renderer != Renderer::Auto || info.cpu {
		return;
	}
	if app.hangs.gpus.record(info) {
		super::prefs::refresh(app);
	}
	if ASKED.swap(true, Ordering::Relaxed) {
		return;
	}
	// Where the next start draws instead (macOS has no CPU renderer).
	let instead = if cfg!(target_os = "macos") {
		tr!("stage.hangs.integrated_mac")
	} else {
		tr!("stage.hangs.integrated_or_cpu")
	};
	let detail = tr!("stage.hangs.stopped_detail", gpu = &info.name, instead = &instead);
	ask_restart(app, MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.hangs.stopped_title").into_owned()),
		message:  tr!("stage.hangs.stopped_message").into_owned(),
		detail:   Some(detail),
		buttons:  vec![
			tr!("stage.hangs.restart_now").into_owned(),
			tr!("stage.hangs.later").into_owned(),
		],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	});
}

/// Reports a lost GPU device and offers a restart.
///
/// The device `info` names was lost (`reason`, the system's, when it gives
/// one): the windows can't draw any more, so this asks once per process,
/// in a native message box the system draws, whether to restart now. Unlike
/// a hang, nothing is recorded: a driver update or reset loses a device
/// that works again after a restart.
pub fn lost(app: &mut Tern, info: &GpuInfo, reason: Option<&str>) {
	report_loss(app, info, reason, &LOST);
}

fn report_loss(app: &mut Tern, info: &GpuInfo, reason: Option<&str>, reported: &AtomicBool) {
	if reported.swap(true, Ordering::Relaxed) {
		return;
	}
	let why = reason.map_or_default(|reason| format!(" ({reason})"));
	let detail = tr!("stage.hangs.lost_detail", gpu = &info.name, why = &why);
	ask_restart(app, MessageBox {
		kind:     MessageKind::Warning,
		title:    Some(tr!("stage.hangs.cannot_draw").into_owned()),
		message:  tr!("stage.hangs.device_lost").into_owned(),
		detail:   Some(detail),
		buttons:  vec![
			tr!("stage.hangs.restart_now").into_owned(),
			tr!("stage.hangs.later").into_owned(),
		],
		default:  0,
		cancel:   Some(1),
		checkbox: None,
	});
}

/// Asks `question` ([`stopped`], [`lost`]): Restart Now restarts Tern
/// ([`Command::RestartTern`]).
fn ask_restart(app: &mut Tern, question: MessageBox) {
	crate::view::ask::system_box_then(app, question, |app: &mut Tern, result| {
		if matches!(result, DialogResult::Message { button: 0, .. }) {
			Command::RestartTern.run(app);
		}
	});
	app.render();
}

#[cfg(test)]
mod tests {
	use stencil_window::GpuPolicy;

	use super::*;
	use crate::{session::Session, settings::Settings};

	fn gpu(name: &str, cpu: bool) -> GpuInfo {
		GpuInfo {
			name: name.to_owned(),
			backend: if cpu { "Vulkan" } else { "Metal" },
			driver: String::new(),
			software: cpu,
			cpu,
			cpu_missing: false,
		}
	}

	#[cfg(desktop)]
	#[test]
	fn a_lost_device_offers_one_native_restart_across_windows() {
		let info = gpu("NVIDIA", false);
		let window = || Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		for (button, restart) in [(1, false), (0, true)] {
			let reported = AtomicBool::new(false);
			let mut first = window();
			let mut other = window();
			report_loss(&mut first, &info, Some("0x887A0005"), &reported);
			report_loss(&mut other, &info, Some("0x887A0005"), &reported);
			let [id] = first.system.dialogs().collect::<Vec<_>>()[..] else {
				panic!("expected one system dialog without drawing another frame");
			};
			assert!(other.system.dialogs().next().is_none());
			assert!(!first.quit && !other.quit);
			let result = DialogResult::Message { button, checked: false };
			stencil_window::system::answer_dialog(&mut first, id, result);
			assert_eq!(first.quit, restart);
			assert_eq!(crate::view::update::relaunches(&first), restart);
			report_loss(&mut first, &info, None, &reported);
			assert!(first.system.dialogs().next().is_none());
		}
	}

	#[test]
	fn a_fault_on_automatic_records_the_gpu_for_the_next_start() {
		let tmp = tempfile::tempdir().unwrap();
		let mut app = Tern::new(Session::new(Settings::default(), PathBuf::from("/tmp"), true));
		attach_in(&mut app, Some(tmp.path().to_owned()));
		let amd = gpu("AMD Radeon Pro 5500M", false);
		app.hung(&amd, 1);
		app.hung(&amd, 3);
		let saved = || HungGpus::open(Some(tmp.path().to_owned())).names().to_vec();
		assert_eq!(saved(), ["AMD Radeon Pro 5500M"]);
		assert_eq!(hung(&app), ["AMD Radeon Pro 5500M"]);
		assert_eq!(
			crate::gpu::choice_in(Renderer::Auto, Some(tmp.path())),
			stencil_window::GpuChoice::Auto { avoid: vec![amd.name.clone()] }
		);
		// The CPU renderer is never avoided.
		app.hung(&gpu("llvmpipe (LLVM 19.1.7, 256 bits)", true), 4);
		assert_eq!(saved(), ["AMD Radeon Pro 5500M"]);
		forget(&mut app);
		assert!(saved().is_empty());
		assert!(hung(&app).is_empty());
	}

	#[test]
	fn a_chosen_renderer_records_nothing() {
		let tmp = tempfile::tempdir().unwrap();
		let settings = Settings { renderer: Renderer::Gpu, ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, PathBuf::from("/tmp"), true));
		attach_in(&mut app, Some(tmp.path().to_owned()));
		app.hung(&gpu("AMD Radeon Pro 5500M", false), 1);
		assert!(
			HungGpus::open(Some(tmp.path().to_owned()))
				.names()
				.is_empty()
		);
		assert!(hung(&app).is_empty());
	}
}
