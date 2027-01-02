//! Throughput hooks for `examples/bench.rs` (feature `bench`), the Tern side
//! of `tools/tern/vt-bench.ts`'s comparison with Ghostty's `ghostty-bench`.
//!
//! [`Stream`] does what a pane does with pty output, minus the pty and the
//! drawing: [`Screen::feed`] plus the drains
//! [`Terminal::pump`](crate::Terminal::pump) and the window perform.
//! [`ParseOnly`] runs the VT parser alone, which splits a [`Stream`] time
//! between parsing and screen updates.

use std::hint::black_box;

use crate::{
	Config, Screen,
	parser::{Chunk, Csi, Handler, Osc, Parser},
};

/// A screen fed and drained the way a live pane is.
pub struct Stream {
	screen: Screen,
}

impl Stream {
	/// A `cols`×`rows` screen with `config`.
	#[must_use]
	pub fn new(cols: u16, rows: u16, config: Config) -> Self {
		Self { screen: Screen::with_config(cols, rows, config) }
	}

	/// Parses `bytes` into the screen, then takes the replies, surface input
	/// and events a pane would send to the program or hand to the window.
	pub fn feed(&mut self, bytes: &[u8]) {
		self.screen.feed_tee(bytes, None, None);
		black_box(self.screen.take_replies());
		black_box(self.screen.take_surface_input());
		black_box(self.screen.take_events());
	}

	/// Waits on the scrollback packers, including evicted pages; the benchmark
	/// runs in isolation so its timing covers all work it issued.
	pub fn settle(&mut self) {
		self.screen.settle_history();
	}

	/// The screen fed so far.
	#[must_use]
	pub const fn screen(&self) -> &Screen {
		&self.screen
	}

	/// Detailed memory breakdown of the screen for profiling.
	#[must_use]
	pub fn mem_stats(&self) -> MemStats {
		self.screen.mem_stats()
	}
}

/// Detailed memory breakdown for benchmark profiling.
#[allow(missing_docs, reason = "benchmark-only diagnostic counters")]
#[derive(Clone, Debug)]
pub struct MemStats {
	pub screen_size:   usize,
	pub line_size:     usize,
	pub cell_size:     usize,
	pub grid_bytes:    usize,
	pub history_bytes: usize,
	pub lines_pushed:  u64,
	pub scrollback:    ScrollbackStats,
	pub links:         LinkStats,
}

/// Scrollback breakdown for benchmark profiling.
#[allow(missing_docs, reason = "benchmark-only diagnostic counters")]
#[derive(Clone, Debug)]
pub struct ScrollbackStats {
	pub total_lines:        usize,
	pub pages_len:          usize,
	pub packed_pages:       usize,
	pub pending_pages:      usize,
	pub open_pages:         usize,
	pub packed_bytes:       usize,
	pub raw_bytes:          usize,
	pub min_packed:         usize,
	pub max_packed:         usize,
	pub page_buckets:       [usize; 5],
	pub open_bytes:         usize,
	pub hot_lines:          usize,
	pub hot_bytes:          usize,
	pub spares_len:         usize,
	pub spares_bytes:       usize,
	pub page_vec_bytes:     usize,
	pub page_struct_size:   usize,
	pub packed_struct_size: usize,
	pub landmark_bytes:     usize,
	pub pending_queue_len:  usize,
}

/// Hyperlink pool breakdown for benchmark profiling.
#[allow(missing_docs, reason = "benchmark-only diagnostic counters")]
#[derive(Clone, Debug)]
pub struct LinkStats {
	pub count:         usize,
	pub entries_bytes: usize,
	pub map_bytes:     usize,
}

/// The VT parser with a handler that drops every event: a diagnostic for the
/// parsing share of [`Stream::feed`], not a cross-terminal parser comparison.
#[derive(Default)]
pub struct ParseOnly {
	parser: Parser,
}

impl ParseOnly {
	/// Parses `bytes`, keeping partial sequences for the next call.
	pub fn feed(&mut self, bytes: &[u8]) {
		self.parser.advance(&mut Sink, bytes);
	}
}

/// Discards events, through `black_box` so none is optimized away.
struct Sink;

impl Handler for Sink {
	fn print(&mut self, text: &str) {
		black_box(text);
	}

	fn print_ascii(&mut self, text: &str) {
		black_box(text);
	}

	fn execute(&mut self, byte: u8) {
		black_box(byte);
	}

	fn csi(&mut self, csi: &Csi<'_>) {
		black_box(csi);
	}

	fn esc(&mut self, intermediates: &[u8], final_byte: u8) {
		black_box((intermediates, final_byte));
	}

	fn osc(&mut self, osc: &Osc<'_>) {
		black_box(osc);
	}

	fn dcs(&mut self, data: &[u8]) {
		black_box(data);
	}

	fn apc(&mut self, data: &[u8]) -> Chunk {
		black_box(data);
		Chunk::None
	}

	fn pm(&mut self, data: &[u8]) {
		black_box(data);
	}

	fn sos(&mut self, data: &[u8]) {
		black_box(data);
	}
}
