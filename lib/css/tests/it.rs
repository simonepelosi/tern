//! Every integration test of stencil-css, linked into one binary: one link
//! of the crate and its dependencies instead of one per test file. nextest
//! still runs each test in a process of its own.

use std::{
	alloc::{GlobalAlloc, Layout, System},
	cell::Cell,
};

mod attr;
mod color;
mod deferred;
mod float;
mod functions;
mod layers;
mod light_dark;
mod material;
mod native;
mod nesting;
mod page;
mod registry;
mod relative;
mod sense;
mod typed;
mod vibrancy;

/// Counts allocations made on this thread while counting is on.
struct Counting;

thread_local! {
	/// Counts are per test thread, including under the parallel libtest runner.
	static COUNT: Cell<Option<u64>> = const { Cell::new(None) };
}

fn tally() {
	let _ = COUNT.try_with(|count| count.update(|n| n.map(|n| n + 1)));
}

// SAFETY: forwards every call to the system allocator unchanged.
unsafe impl GlobalAlloc for Counting {
	unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
		tally();
		// SAFETY: the caller's contract is forwarded unchanged.
		unsafe { System.alloc(layout) }
	}

	unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
		tally();
		// SAFETY: the caller's contract is forwarded unchanged.
		unsafe { System.alloc_zeroed(layout) }
	}

	unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
		tally();
		// SAFETY: the caller's contract is forwarded unchanged.
		unsafe { System.realloc(ptr, layout, new) }
	}

	unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
		// SAFETY: the caller's contract is forwarded unchanged.
		unsafe { System.dealloc(ptr, layout) }
	}
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Allocations `f` makes on this thread.
pub(crate) fn counted(f: impl FnOnce()) -> u64 {
	COUNT.set(Some(0));
	f();
	COUNT.take().unwrap()
}
