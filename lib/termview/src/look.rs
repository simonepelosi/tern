//! How a screen run is drawn: the theme's color slots ([`Tone`], [`Back`])
//! a run's pen resolves to, and [`Inks`], the theme's colors read from the
//! grid element's `termview.css` custom properties at paint time (re-parsed
//! only when a property's text or the color scheme changes).

use std::rc::Rc;

use stencil_term::{Attrs, Color, CursorColors, Palette, ProgramColor, Run, Underline};
use stencil_ui::{
	ComputedStyle, VarColor,
	color::{Rgb8, Rgba},
	css::Scheme,
	style::Vars,
};

/// A color slot of the theme or an explicit color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
	/// The theme's default foreground.
	Fg,
	/// The theme's default background.
	Bg,
	/// ANSI color 0–15 (theme palette).
	Ansi(u8),
	/// An exact color (palette 16–255, truecolor).
	Rgb(Rgb8),
}

impl Tone {
	/// The tone of `color` on the foreground (`fg`) or background side;
	/// `palette` resolves 256-color entries.
	pub const fn of(color: Color, fg: bool, palette: &Palette) -> Self {
		match color {
			Color::Default if fg => Self::Fg,
			Color::Default => Self::Bg,
			Color::Indexed(i) if i < 16 => Self::Ansi(i),
			Color::Indexed(i) => Self::Rgb(palette.palette(i)),
			Color::Rgb(rgb) => Self::Rgb(rgb),
		}
	}

	/// The tone as a CSS color, a slot as the theme's variable for it.
	pub fn css(self) -> String {
		match self {
			Self::Fg => format!("var({})", VARS[0]),
			Self::Bg => format!("var({})", VARS[1]),
			Self::Ansi(i) => format!("var({})", VARS[ANSI + usize::from(i & 15)]),
			Self::Rgb(rgb) => rgb.to_string(),
		}
	}
}

/// What fills a run's cells behind its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Back {
	/// A color slot.
	Tone(Tone),
	/// The selection.
	Selected,
	/// Search mark group 1–3 (rounded).
	Mark(u8),
}

/// How a run is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Look {
	/// Text color.
	pub fg:        Tone,
	/// Cell fill; `None` shows the grid's background.
	pub back:      Option<Back>,
	/// The pen's attributes (bold, dim, italic, strike, blink, hidden, …).
	pub attrs:     Attrs,
	/// Underline style.
	pub underline: Underline,
	/// Underline color; `None` follows the text.
	pub ul_color:  Option<Tone>,
}

/// The look of `run`: inverse swaps foreground and background (defaults
/// included), the selection and then search marks replace the background,
/// underlines keep their style and color.
/// `bold_bright`: bold text in ANSI colors 0–7 takes their bright twins
/// 8–15.
pub fn look(run: &Run, palette: &Palette, bold_bright: bool) -> Look {
	let pen = &run.pen;
	let (mut fg, mut bg) = (Tone::of(pen.fg, true, palette), Tone::of(pen.bg, false, palette));
	if bold_bright
		&& pen.attrs.contains(Attrs::BOLD)
		&& let Tone::Ansi(i @ 0..8) = fg
	{
		fg = Tone::Ansi(i + 8);
	}
	if pen.attrs.contains(Attrs::INVERSE) {
		std::mem::swap(&mut fg, &mut bg);
	}
	let back = if run.selected {
		Some(Back::Selected)
	} else if (1..=3).contains(&run.mark) {
		Some(Back::Mark(run.mark))
	} else if bg == Tone::Bg {
		None
	} else {
		Some(Back::Tone(bg))
	};
	let ul_color = match Tone::of(pen.underline_color, true, palette) {
		Tone::Fg | Tone::Bg => None,
		tone => Some(tone),
	};
	Look { fg, back, attrs: pen.attrs, underline: pen.underline, ul_color }
}

/// The text and background of the cell at column `col` of a row's `runs`,
/// under any selection or search mark.
pub fn cell_tones(runs: &[Run], col: u16, palette: &Palette, bold_bright: bool) -> [Tone; 2] {
	run_at(runs, col).map_or([Tone::Fg, Tone::Bg], |run| {
		let look = look(run, palette, bold_bright);
		let bg = match look.back {
			Some(Back::Tone(tone)) => tone,
			_ => Tone::Bg,
		};
		[look.fg, bg]
	})
}

/// The cursor's fill and the ink of the character under it where the program
/// chose them (`colors`), over a cell of text and background `cell`
/// ([`cell_tones`]); `None` leaves the theme's ([`CURSOR_VARS`]).
pub fn cursor_tones(colors: CursorColors, cell: impl FnOnce() -> [Tone; 2]) -> [Option<Tone>; 2] {
	let set = |color| match color {
		ProgramColor::Rgb(rgb) => Some(Tone::Rgb(rgb)),
		ProgramColor::NotSet | ProgramColor::Special => None,
	};
	match colors {
		CursorColors { fill: ProgramColor::Special, .. } => {
			let [fg, bg] = cell();
			// A cell of one color would hide the cursor.
			if fg == bg {
				[Some(Tone::Fg), Some(Tone::Bg)]
			} else {
				[Some(fg), Some(bg)]
			}
		},
		CursorColors { fill, text: ProgramColor::Special } => [set(fill), Some(cell()[1])],
		CursorColors { fill, text } => [set(fill), set(text)],
	}
}

/// The cursor's fill and the character under a covering one.
pub const CURSOR_VARS: [&str; 2] = ["--tv-cur", "--tv-cur-ink"];

/// The color properties [`Inks`] reads, in [`Inks::vars`] order: the
/// foreground, background, selection, search marks 1–3, ANSI 0–15, the
/// find's current match, the selection gradient's ends, the host's link
/// underline and the cursor's fill and ink.
const VARS: [&str; 28] = [
	"--tv-fg",
	"--tv-bg",
	"--tv-sel",
	"--tv-m1",
	"--tv-m2",
	"--tv-m3",
	"--ansi0",
	"--ansi1",
	"--ansi2",
	"--ansi3",
	"--ansi4",
	"--ansi5",
	"--ansi6",
	"--ansi7",
	"--ansi8",
	"--ansi9",
	"--ansi10",
	"--ansi11",
	"--ansi12",
	"--ansi13",
	"--ansi14",
	"--ansi15",
	"--tv-hit",
	"--tv-sel-a",
	"--tv-sel-b",
	"--tv-link",
	CURSOR_VARS[0],
	CURSOR_VARS[1],
];

/// Index in [`VARS`] of `--tv-m1`.
const MARKS: usize = 3;
/// Index in [`VARS`] of `--ansi0`.
const ANSI: usize = 6;
/// Index in [`VARS`] of `--tv-hit`.
const HIT: usize = 22;
/// Index in [`VARS`] of `--tv-sel-a`.
const SEL_A: usize = 23;
/// Index in [`VARS`] of `--tv-link`.
const LINK: usize = 25;
/// Index in [`VARS`] of `--tv-cur`.
const CURSOR: usize = 26;

/// The theme's colors, from the grid element's custom properties
/// (`--tv-fg`, `--tv-bg`, `--tv-sel`, `--tv-m1…3`, `--ansi0…15`), and the
/// host's optional selection gradient (`--tv-sel-a`, `--tv-sel-b`). Kept
/// across paints: [`Inks::sync`] skips a style whose custom properties and
/// scheme it read last and re-parses only properties whose text or scheme
/// changed.
#[derive(Default)]
pub struct Inks {
	/// The custom property map and color scheme last synced from; holding
	/// the map keeps its address from naming another one.
	read:           Option<(Rc<Vars>, Scheme)>,
	/// The properties of [`VARS`], as last parsed.
	vars:           [VarColor; VARS.len()],
	fg:             Rgba,
	bg:             Rgba,
	sel:            Rgba,
	marks:          [Rgba; 3],
	ansi:           [Rgba; 16],
	/// The find's current match (`--tv-hit`).
	pub hit:        Rgba,
	/// The host's link underlines (`--tv-link`, [`crate::Grid::set_links`]).
	pub link:       Rgba,
	/// The cursor's fill (`--tv-cur`), which extra cursors share.
	pub cursor:     Rgba,
	/// The character under a covering cursor (`--tv-cur-ink`).
	pub cursor_ink: Rgba,
	/// The selection's top and bottom colors, when both are set.
	pub sel_grad:   Option<(Rgb8, Rgb8)>,
}

impl Inks {
	/// Brings the colors up to date with the ones `style` inherits; unset
	/// or unparsable ones fall back to the foreground (text) or transparent
	/// (fills).
	pub fn sync(&mut self, style: &ComputedStyle) {
		let scheme = style.scheme();
		// An element whose custom properties are unchanged keeps their map.
		if self
			.read
			.as_ref()
			.is_some_and(|(vars, at)| Rc::ptr_eq(vars, &style.vars) && *at == scheme)
		{
			return;
		}
		self.read = Some((Rc::clone(&style.vars), scheme));
		let mut changed = false;
		for (var, name) in self.vars.iter_mut().zip(VARS) {
			changed |= var.sync(style, name);
		}
		if !changed {
			return;
		}
		let clear = Rgba::new(0.0, 0.0, 0.0, 0.0);
		let vars = &self.vars;
		self.fg = vars[0].get(Rgba::new(0.5, 0.5, 0.5, 1.0));
		self.bg = vars[1].get(clear);
		self.sel = vars[2].get(clear);
		self.marks = std::array::from_fn(|i| vars[MARKS + i].get(clear));
		self.ansi = std::array::from_fn(|i| vars[ANSI + i].get(self.fg));
		self.hit = vars[HIT].get(Rgba::new(0.96, 0.69, 0.24, 0.85));
		self.link = vars[LINK].get(self.fg);
		self.cursor = vars[CURSOR].get(self.fg);
		self.cursor_ink = vars[CURSOR + 1].get(self.bg);
		self.sel_grad = vars[SEL_A]
			.color()
			.zip(vars[SEL_A + 1].color())
			.map(|(a, b)| (a.to_rgba8().rgb(), b.to_rgba8().rgb()));
	}

	/// The color of `tone`.
	pub fn tone(&self, tone: Tone) -> Rgba {
		match tone {
			Tone::Fg => self.fg,
			Tone::Bg => self.bg,
			Tone::Ansi(i) => self.ansi[usize::from(i & 15)],
			Tone::Rgb(rgb) => rgb.into(),
		}
	}

	/// The fill of `back`.
	pub fn back(&self, back: Back) -> Rgba {
		match back {
			Back::Tone(tone) => self.tone(tone),
			Back::Selected => self.sel,
			Back::Mark(n) => self.marks[usize::from(n.clamp(1, 3) - 1)],
		}
	}
}

/// Columns each character cell of `run` covers: 1 or 2 when every cell is
/// that wide (as every screen run's are), `None` when the run mixes widths
/// or is an OSC 66 block its text does not split evenly.
pub fn char_cols(run: &Run) -> Option<u16> {
	let count = if run.clusters.is_empty() {
		run.text.chars().count()
	} else {
		run.clusters.len()
	};
	if count == usize::from(run.cols) {
		Some(1)
	} else if count * 2 == usize::from(run.cols) {
		Some(2)
	} else {
		None
	}
}

/// Fills `out` with where each character cell of `run` starts in its text
/// (byte offsets, one per cell).
pub fn cell_starts(run: &Run, out: &mut Vec<usize>) {
	out.clear();
	if run.clusters.is_empty() {
		out.extend(run.text.char_indices().map(|(i, _)| i));
	} else {
		out.extend(run.clusters.iter().map(|&i| i as usize));
	}
}

/// Whether `c` is a letter that joins its neighbors into a word: one of the
/// Brahmic scripts of South Asia, whose letters differ in width, connect and
/// reach over each other, so a word reads only with its letters at the size
/// and places its font gives them, not each on a cell of its own. Their
/// digits stand alone, on their cells as any digits.
pub fn joins(c: char) -> bool {
	use xutf::Script as S;
	let script = matches!(
		xutf::script(u32::from(c)),
		S::Bengali
			| S::Devanagari
			| S::Gujarati
			| S::Gurmukhi
			| S::Kannada
			| S::Malayalam
			| S::Oriya
			| S::Sinhala
			| S::Tamil
			| S::Telugu
	);
	// The dandas, which end sentences in several of them, are of no script.
	script && !c.is_numeric() || matches!(c, '\u{964}' | '\u{965}')
}

/// The run of a row's `runs` (in column order) that covers column `col`.
pub fn run_at(runs: &[Run], col: u16) -> Option<&Run> {
	let at = runs.partition_point(|run| run.col + run.cols <= col);
	runs.get(at).filter(|run| run.col <= col)
}

/// The text of the cell at column `col` of a row's `runs` (a character and
/// its combining marks) and the columns it covers; empty when the cell is
/// blank or its run mixes widths.
pub fn cell_text(runs: &[Run], col: u16) -> (&str, u16) {
	let Some((run, w)) = run_at(runs, col).and_then(|run| Some((run, char_cols(run)?))) else {
		return ("", 1);
	};
	let start = |cell: usize| {
		if run.clusters.is_empty() {
			run.text.char_indices().nth(cell).map(|(i, _)| i)
		} else {
			run.clusters.get(cell).map(|&i| i as usize)
		}
	};
	let cell = usize::from((col - run.col) / w);
	let Some(from) = start(cell) else {
		return (" ", w);
	};
	(&run.text[from..start(cell + 1).unwrap_or(run.text.len())], w)
}

/// Whether the ink of a word whose letters join ([`joins`]) may lie in the
/// cell at column `col` of a row's `runs`: one of its cells or the blank after
/// it.
pub fn in_word(runs: &[Run], col: u16) -> bool {
	let (cell, _) = cell_text(runs, col);
	cell.starts_with(joins)
		|| cell.trim().is_empty() && col > 0 && cell_text(runs, col - 1).0.starts_with(joins)
}

#[cfg(test)]
mod tests {
	use stencil_term::{Marker, Screen};

	use super::*;

	/// The first run of `ab` printed after escape sequence(s) `sgr`,
	/// selected when `selected`.
	fn run(sgr: &str, selected: bool) -> Run {
		let mut screen = Screen::new(20, 1);
		screen.feed(format!("{sgr}ab").as_bytes());
		if selected {
			screen.select((0, 0), (0, 1));
		}
		screen.runs(0).swap_remove(0)
	}

	/// The look of `ab` printed after `sgr`.
	fn look_of(sgr: &str) -> Look {
		look(&run(sgr, false), &Palette::default(), false)
	}

	#[test]
	fn default_run_uses_the_theme_defaults() {
		let l = look_of("");
		assert_eq!((l.fg, l.back, l.ul_color), (Tone::Fg, None, None));
	}

	#[test]
	fn base_colors_use_the_theme_palette_and_others_are_exact() {
		let l = look_of("\x1b[31;104m");
		assert_eq!((l.fg, l.back), (Tone::Ansi(1), Some(Back::Tone(Tone::Ansi(12)))));
		let l = look_of("\x1b[38;5;196;48;2;1;2;3m");
		assert_eq!(l.fg, Tone::Rgb(Palette::default().palette(196)));
		assert_eq!(l.back, Some(Back::Tone(Tone::Rgb(Rgb8::new(1, 2, 3)))));
	}

	#[test]
	fn inverse_swaps_colors_including_defaults() {
		let l = look_of("\x1b[7m");
		assert_eq!((l.fg, l.back), (Tone::Bg, Some(Back::Tone(Tone::Fg))));
		let l = look_of("\x1b[38;2;255;0;0;44;7m");
		assert_eq!(
			(l.fg, l.back),
			(Tone::Ansi(4), Some(Back::Tone(Tone::Rgb(Rgb8::new(255, 0, 0)))))
		);
	}

	#[test]
	fn selection_replaces_the_background_and_keeps_the_text_color() {
		let l = look(&run("\x1b[33;48;2;9;9;9m", true), &Palette::default(), false);
		assert_eq!((l.fg, l.back), (Tone::Ansi(3), Some(Back::Selected)));
	}

	#[test]
	fn search_marks_replace_the_background_below_the_selection() {
		let mut screen = Screen::new(20, 1);
		screen.feed(b"\x1b[41mfind me");
		screen.set_marker(Marker::itext("FIND", 1).ok());
		let back = |r: &Run| look(r, &Palette::default(), false).back;
		let runs = screen.runs(0);
		assert_eq!(back(&runs[0]), Some(Back::Mark(1)));
		assert_eq!(back(&runs[1]), Some(Back::Tone(Tone::Ansi(1))));
		screen.select((0, 0), (0, 6));
		assert_eq!(back(&screen.runs(0)[0]), Some(Back::Selected));
	}

	#[test]
	fn bold_base_colors_brighten_only_when_asked() {
		let fg = |sgr: &str, bright: bool| look(&run(sgr, false), &Palette::default(), bright).fg;
		assert_eq!(fg("\x1b[1;31m", true), Tone::Ansi(9));
		assert_eq!(fg("\x1b[1;31m", false), Tone::Ansi(1));
		// Already bright, not bold, or the default color: unchanged.
		assert_eq!(fg("\x1b[1;91m", true), Tone::Ansi(9));
		assert_eq!(fg("\x1b[31m", true), Tone::Ansi(1));
		assert_eq!(fg("\x1b[1m", true), Tone::Fg);
	}

	#[test]
	fn underline_color_is_kept_only_when_set() {
		let l = look_of("\x1b[4:2;58;5;9m");
		assert_eq!((l.underline, l.ul_color), (Underline::Double, Some(Tone::Ansi(9))));
		assert_eq!(look_of("\x1b[4m").ul_color, None);
	}

	#[test]
	fn letters_of_indic_words_join_and_their_digits_keep_their_cells() {
		assert!("नमಕনতமతలമ।".chars().all(joins));
		assert!(!"१೧১a日กአ─\u{f059} ".chars().any(joins));
	}

	#[test]
	fn cursor_cell_text_follows_character_widths() {
		let mut screen = Screen::new(20, 1);
		screen.feed("   xyz\x1b[31m日本\u{1100}\u{1161}e\u{301}x".as_bytes());
		let runs = screen.runs(0);
		assert_eq!(cell_text(&runs, 4), ("y", 1));
		assert_eq!(cell_text(&runs, 6), ("日", 2));
		assert_eq!(cell_text(&runs, 8), ("本", 2));
		assert_eq!(cell_text(&runs, 10), ("\u{1100}\u{1161}", 2));
		assert_eq!(cell_text(&runs, 12), ("e\u{301}", 1));
		assert_eq!(cell_text(&runs, 13), ("x", 1));
		assert_eq!(cell_text(&runs, 16), ("", 1));
	}
}
