//! Which refresh rate a window asks for, among the modes its display has.

/// A display mode at the resolution shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mode {
	/// `Display.Mode.getModeId`: names the mode on this display alone.
	pub id: i32,
	/// Its refresh rate.
	pub hz: f32,
}

/// The highest rate of `modes`, lowered to `limit` (Hz), and the id of the
/// mode at that rate: 0, Android's "no preference", when none runs at it (a
/// 30 Hz cap on a 60 Hz panel). `None` without a usable mode.
pub fn pick(modes: &[Mode], limit: Option<f64>) -> Option<(f32, i32)> {
	let highest = modes
		.iter()
		.map(|mode| mode.hz)
		.filter(|hz| hz.is_finite() && *hz > 0.0)
		.fold(0.0, f32::max);
	if highest == 0.0 {
		return None;
	}
	let hz = limit
		.filter(|cap| *cap > 0.0)
		.map_or(highest, |cap| highest.min(cap as f32));
	// Panels report rates like 120.00001 and 59.94.
	let mode = modes.iter().find(|mode| (mode.hz - hz).abs() < 0.5);
	Some((hz, mode.map_or(0, |mode| mode.id)))
}

/// The `ANativeWindow_setFrameRate` vote to apply for an optional ambient
/// `frame_rate` cap and user `limit`, restoring `base_hz` (from
/// `Frames::configure`, or `0.0` before any mode was configured) when no
/// ambient cap is active.
#[cfg_attr(
	not(any(target_os = "android", test)),
	expect(dead_code, reason = "compiled on host for unit tests via android_refresh")
)]
pub fn surface_vote(base_hz: f32, frame_rate: Option<f64>, limit: Option<f64>) -> f32 {
	match frame_rate {
		Some(hz) => {
			let rate = limit.map_or(hz, |cap| cap.min(hz)) as f32;
			if base_hz > 0.0 {
				rate.min(base_hz)
			} else {
				rate
			}
		},
		None => {
			if base_hz > 0.0 {
				base_hz
			} else {
				limit.map_or(0.0, |cap| cap as f32)
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The Galaxy S21 Ultra's modes at 1080x2400.
	const PANEL: [Mode; 4] = [
		Mode { id: 5, hz: 120.000_01 },
		Mode { id: 6, hz: 96.000_01 },
		Mode { id: 7, hz: 60.000_004 },
		Mode { id: 8, hz: 48.000_004 },
	];

	#[test]
	fn a_cap_changes_the_mode_and_drops_it_where_no_mode_runs_at_the_cap() {
		let ids =
			[None, Some(60.0), Some(30.0), None].map(|limit| pick(&PANEL, limit).map(|(_, id)| id));
		assert_eq!(ids, [Some(5), Some(7), Some(0), Some(5)]);
		assert_eq!(pick(&PANEL, Some(30.0)), Some((30.0, 0)), "the cap still stands");
	}

	#[test]
	fn a_cap_above_the_panel_asks_for_its_highest_mode() {
		assert_eq!(pick(&PANEL[2..], Some(120.0)), Some((60.000_004, 7)));
		assert_eq!(pick(&[], None), None);
	}

	#[test]
	fn surface_vote_restores_configured_baseline_and_respects_caps() {
		// 120 Hz panel with no user limit: ambient 30 Hz steps down, clearing
		// restores the configured 120 Hz baseline rather than a 30/60 Hz period.
		assert_eq!(surface_vote(120.0, Some(30.0), None), 30.0);
		assert_eq!(surface_vote(120.0, None, None), 120.0);

		// User cap below panel max: base_hz is already capped at 60 Hz.
		assert_eq!(surface_vote(60.0, Some(30.0), Some(60.0)), 30.0);
		assert_eq!(surface_vote(60.0, Some(90.0), Some(60.0)), 60.0);
		assert_eq!(surface_vote(60.0, None, Some(60.0)), 60.0);

		// User cap above a 60 Hz panel: clearing restores 60 Hz, not 120 Hz.
		assert_eq!(surface_vote(60.0, Some(30.0), Some(120.0)), 30.0);
		assert_eq!(surface_vote(60.0, None, Some(120.0)), 60.0);

		// Unconfigured panel (`base_hz == 0.0`): clearing resets vote to 0.0
		// (system default) or the user limit if set.
		assert_eq!(surface_vote(0.0, Some(30.0), None), 30.0);
		assert_eq!(surface_vote(0.0, None, None), 0.0);
		assert_eq!(surface_vote(0.0, None, Some(60.0)), 60.0);
	}
}
