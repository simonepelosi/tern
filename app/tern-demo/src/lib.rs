//! The demo computer: a machine that exists only inside Tern, for trying the
//! app where no computer is connected (a phone's first screen).
//!
//! Tern's own session daemon serves it, in process, so sessions, files, Git
//! views, databases and notes are the real ones over a real directory
//! ([`Machine::home`]). What a phone cannot do is run programs, so a pane's
//! program is a [`Program`] here: Rust code on a thread of its own, talking
//! to its [`Tty`] as a program talks to a pseudoterminal.
//!
//! ```ignore
//! let machine = Machine::open(&data_dir)?;
//! let process = machine.spawn(launch, move |bytes| inbox.push(bytes));
//! process.input(b"ls\r");
//! ```
//!
//! Nothing here reaches the network or a file outside the machine's home.

mod agent;
mod files;
mod machine;
pub mod python;
mod seed;
mod shell;
mod tty;

pub use machine::{Launch, Machine, Process};
pub use tty::{Event, Size, Tty};

/// A program of the demo computer: runs on the thread it was started on
/// until it returns its exit code. It ends soon after its terminal reports
/// [`Event::Hangup`].
pub trait Program: Send {
	/// Runs on `tty` as `launch` says.
	fn run(&mut self, tty: &Tty, launch: &Launch) -> i32;
}
