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
}
