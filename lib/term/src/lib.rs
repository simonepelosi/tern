//! The terminal core Tern embeds: the user's shell on a
//! pseudoterminal, parsed into a kitty-compatible screen model (grid,
//! scrollback, selection, graphics, colors, shell integration) plus key and
//! mouse encoding. UI-independent: the app renders the grid (see
//! `stencil-termview`) and feeds input.
//!
//! [`prompt_bar`] is the native prompt: zsh's integration can take over
//! powerlevel10k (or draw a built-in [`PromptStyle`]) and send the prompt's
//! information line as a [`PromptBar`] the app lays out itself, in a block
//! above the prompt's input line.
//!
//! Profiling uses chunk-level `pty_read` → `pty_parse` → `vt` spans;
//! scrollback packing and reflow have separate batch spans. Parser states,
//! individual cells and terminal contents are never traced.

// Modules are private and `pub(crate)` marks their crate-internal API; the
// nursery lint would rather see a bare `pub` there.
#![allow(clippy::redundant_pub_crate, reason = "pub(crate) marks crate-internal API")]
// Settings structs give each field's default after `=` (`#[settings]`).
#![feature(default_field_values)]

#[cfg(feature = "bench")]
pub mod bench;
mod cell;
mod clipboard;
mod colors;
pub mod completion;
mod config;
mod dnd;
mod events;
mod graphics;
mod i18n;
mod keys;
mod kitten;
mod lens;
mod mods;
mod mouse;
mod notify;
mod parser;
mod pb;
mod pointer;
pub mod prompt_bar;
mod pty;
mod reflow;
pub mod resume;
mod screen;
#[cfg(native)]
mod shell;
#[cfg(unix)]
mod shm;
pub mod status;
pub mod surface;
mod terminfo;
mod transfer;
mod width;

#[cfg(windows)]
pub use self::pty::front_paths;
#[cfg(unix)]
pub use self::pty::ssh_command;
#[cfg(native)]
pub use self::pty::{PATH_PREPEND_ENV, ShellIntegration, SpawnOptions, TermError};
pub use self::{
	cell::{Attrs, Color, Multicell, Pen, Prompt, Underline},
	clipboard::{
		ClipboardPolicy, ClipboardStatus, ClipboardTarget, PermissionAnswer, PermissionRequest,
		Protocol, ReadRequest,
	},
	colors::{
		CursorColors, Palette, PaletteGenerate, ProgramColor, ResolvedColors, Role, Theme,
		TransparentColor,
	},
	config::{Config, SURFACE_BUDGET, StripTrailingSpaces, URL_PREFIXES},
	dnd::{
		DndAction, DragData, DragImage, DragNotify, DragRequest, DropOffer, DropOps, Errno, FsObject,
	},
	events::Event,
	graphics::{
		CellSize, Ctx, Graphics, ImageView, Outcome, PLACEHOLDER_CHAR, ParseError, PlaceholderSpan,
		PlacementView, RelayedImage, Scroll, Upload, UploadState, diacritic_number,
		placeholders_in_row,
	},
	keys::{
		Key, KeyAction, KeyEvent, Keypad, Media, ModifierKey, encode_key, encode_other_key,
		encode_paste,
	},
	lens::{Invocation, LENS_CAP, LENS_TICK, Lens, LensValue, Lenses, OutputLine, output_lines},
	mods::Mods,
	mouse::{MouseAction, MouseButton, MouseEvent},
	notify::{
		FilterError, Notification, NotificationFilter, NotifyActions, NotifySupport, Occasion,
		ProgressState, Urgency,
	},
	pointer::PointerShape,
	prompt_bar::{
		PromptBar, PromptShape, PromptStyle, RowBar,
		model::{Layout, PromptConfig, ShellState, Values},
	},
	pty::{
		DeferredInput, Inbox, Link, SYNC_TIMEOUT, ScreenSummary, Sight, SurfaceClock, Tee, Terminal,
	},
	screen::{
		Capture, CaptureFormat, CellUrl, CommandBlock, CommandOutput, Corrupt, CursorShape,
		ExtraCursor, ExtraCursorColor, HistoryParts, MAX_MARK_GROUP, Marker, MarkerClick, OutputFold,
		Run, Screen, SearchSnapshot, SelectionMode, Shown, TmuxControl, join_history, split_history,
		web_url,
	},
	surface::{
		Blob, ChunkMeta, ChunkSearchHit, ComposerDraft, DEFAULT_BLOCKS_PER_CHUNK, DecodedChunk,
		Document, FrozenSurfaceArchive, FrozenSurfaceHeader, Kind, LiveQuery, NamedMedia, Node,
		PagedMain, ProgramFeatures, ProgramSheet, RelayedBlob, Reveal, RevealAt, ScrollBy,
		ScrollRequest, StandIn, Surface, SurfaceBlind, SurfaceEnv, SurfaceFont, SurfaceId,
		SurfaceMode, SurfaceState, Surfaces, TermProgram, blob_cache::prune as prune_blob_cache,
		search::searchable_text, wire::tsp_chunks,
	},
	terminfo::QueryInfo,
	transfer::{TransferAction, TransferDirection, TransferPath, TransferRequest},
};
