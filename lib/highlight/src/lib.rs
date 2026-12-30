//! Syntax highlighting for code views.
//!
//! `stencil-syntax` provides bat's grammars and native overrides. Native
//! also adds user grammars ([`user_syntaxes`]:
//! plugins' and the user's syntax folder) and runs Oniguruma on worker
//! threads. The browser uses bat's fancy-regex pack and highlights in
//! bounded animation-frame slices.
//!
//! The native grammar set is live: [`user_syntaxes`] swaps in a set rebuilt
//! when the user grammars change and bumps [`generation`]. Highlighting
//! started before a swap goes on with the set it started on (each parser
//! state holds its set, which is freed once nothing holds it), so states of
//! two sets never mix; [`refresh`] then moves this thread's live
//! [`Tracker`]s and [`Fill`]s to the new set without dropping their spans.
//!
//! Scopes fold into nineteen [`Token`] categories, styled by `.tk-*` classes
//! and the `--tk-*` palette in [`SHEET`].
//!
//! - [`fill`] highlights lines already shown in DOM elements: a background
//!   [`Job`] parses them and each element's text is swapped for `span.tk-*`
//!   runs as its line lands. Views with plain code blocks use this.
//! - [`Fill`] retains those spans across code-block edits and remounts, so
//!   streaming Markdown keeps its colors between background batches. An
//!   [`Excerpt`] of one breaks off between hunks and may draw a line in several
//!   elements (a diff's changed words, its two layouts).
//! - A [`Job`] highlights streams of lines asynchronously for views that manage
//!   their own rows (the git block's diff surface); a [`Job::resumable`] one
//!   saves [`Checkpoints`] so a text that keeps changing is lexed again from
//!   its first changed line only.
//! - [`language`] resolves a path (and [`lookup`] a language name) to a
//!   [`Lang`]; a [`HighlightStream`] carries parser state across
//!   [`HighlightStream::push`]es, so highlighting a text in chunks of whole
//!   lines gives exactly the spans of highlighting it at once.
//! - syntect compiles each grammar regex lazily on first use, which costs
//!   hundreds of milliseconds for the big grammars; native `warm` pays that on
//!   a background thread at startup, and again for each swapped-in set.
//! - [`settle`] blocks until every job of this thread is done and
//!   [`settle_trackers`] until every [`Tracker`]'s viewport is exact, so
//!   offscreen captures show highlighted code; the [`Highlight`] plugin
//!   registers both with [`stencil_ui::headless`].

use std::sync::Arc;
#[cfg(native)]
use std::sync::Once;

#[cfg(native)]
use stencil_ui::headless::{self as capture, Phase};
use stencil_ui::{Plugin, Sheet, sheet};

mod comments;
mod fill;
mod isa;
mod job;
mod syntax;
mod tags;
mod token;
#[cfg(native)]
mod tracker;
#[cfg(wasm)]
mod web;
#[cfg(wasm)]
mod web_tracker;

use self::syntax::Grammars;
#[cfg(wasm)]
pub use self::web_tracker::Tracker;
pub use self::{
	comments::{Comments, comments},
	fill::{Excerpt, Fill, Part, fill, settle, settle_trackers},
	job::{Checkpoint, Checkpoints, Job},
	syntax::{HighlightStream, Lang, language, lookup, user_languages},
	tags::{Tags, tags},
	token::{Exact, Lines, Run, Spans, Token, overlay},
};
#[cfg(native)]
pub use self::{
	fill::refresh,
	syntax::{generation, user_syntaxes, warm},
	tracker::Tracker,
};

/// The `.tk-*` classes and their `--tk-*` palette on `:root`, light and
/// dark: added after kit's widget sheets, before the app's.
pub const SHEET: Sheet = sheet!("../styles/highlight.css");

/// Highlighting as a [`Plugin`] (`#[app(plugins = [..])]`): registers
/// the native [`settle_trackers`] and [`settle`] with offscreen capture,
/// so captures show highlighted code.
pub struct Highlight;

impl Plugin for Highlight {
	fn register() {
		#[cfg(native)]
		{
			static ONCE: Once = Once::new();
			ONCE.call_once(|| {
				capture::register(Phase::Tick, settle_trackers);
				capture::register(Phase::Update, settle);
			});
		}
	}
}

/// Which grammar highlights a text; resolved when highlighting starts.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Grammar {
	/// The grammar of a file path (special names, else the extension; see
	/// [`language`]).
	Path(String),
	/// The grammar of a language name, token or extension (`rust`, `tsx`,
	/// `Makefile`; see [`lookup`]).
	Name(String),
}

impl Grammar {
	/// The resolved grammar in `set` (`None`: the text stays plain).
	fn resolve_in(&self, set: &Arc<Grammars>) -> Option<Lang> {
		match self {
			Self::Path(path) => syntax::language_in(set, path),
			Self::Name(name) => syntax::lookup_in(set, name),
		}
	}
}
