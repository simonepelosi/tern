//! Run with `cargo run -p stencil-board --example meta_scaling`.

use std::{
	hint::black_box,
	time::{Duration, Instant},
};

use stencil_board::{Board, Meta};

fn median<T>(mut run: impl FnMut() -> T) -> Duration {
	let mut samples = [Duration::ZERO; 9];
	for sample in &mut samples {
		let start = Instant::now();
		for _ in 0..5 {
			black_box(run());
		}
		*sample = start.elapsed() / 5;
	}
	samples.sort_unstable();
	samples[samples.len() / 2]
}

fn measure(kind: &str, text: &str) {
	let board = Board::parse(&format!("- [ ] {text} #old\n"));
	let card = &board.lanes[0].cards[0];
	let tags = [String::from("new")];
	let parse = median(|| black_box(card).meta());
	let replace = median(|| Meta::replace(black_box(&card.text), Some(&tags), None));
	println!("{kind} ({} bytes): meta {parse:?}, replace {replace:?}", card.text.len());
}

fn main() {
	for n in [1024, 2048, 4096] {
		measure("brackets", &"[".repeat(n));
	}
	for n in [48, 96, 192] {
		let mut text = String::new();
		for width in 1..=n {
			text.extend(std::iter::repeat_n('`', width));
			text.push('x');
		}
		measure("distinct backtick runs", &text);
	}
}
