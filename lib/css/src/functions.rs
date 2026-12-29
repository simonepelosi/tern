//! Functions registered at run time: filter functions
//! ([`register_filter_fn`]), image functions ([`register_image_fn`]) and the
//! paint sources `paint()` names ([`register_paint_name`]), parsed next to
//! the built-ins without patching this crate.
//!
//! A registered function parses to [`FilterFn::Registered`](crate::FilterFn)
//! or [`Image::Registered`](crate::Image) holding its id and the values its
//! grammar read; `paint(<name>[, <arg>]*)` parses to
//! [`Image::Paint`](crate::Image). Each kind's table is append-only: a row
//! never changes or moves once registered and the count of rows is published
//! after it, so parses read names and ids without locks while registration
//! stays open. A parse resolves names when it runs: a sheet parsed before a
//! function registered keeps a declaration using it as invalid, so register
//! a function before parsing the sheets that use it.

use std::sync::{
	OnceLock,
	atomic::{AtomicUsize, Ordering},
};

use parking_lot::Mutex;

use crate::{PResult, Value, parser::Parser};

/// Parses a registered function's arguments into the values it keeps.
///
/// The caller checks exhaustion. Values serialize back space-separated
/// (`name(a b c)`), which the grammar must read.
pub type ParseArgs = fn(&mut Parser<'_>) -> PResult<Vec<Value>>;

/// A registered filter function's identity.
///
/// The arguments at which it leaves its input unchanged, given the
/// arguments of the same function on the other side of an interpolation
/// (whose parameters that do not scale the effect, such as a mask or a
/// seed, it keeps). Filter lists of unequal
/// length interpolate the missing entries from this identity (Filter
/// Effects 1 §"Interpolation of Filters"); `None` from the hook, or no hook,
/// animates the pair discretely.
pub type FilterIdentity = fn(&[Value]) -> Option<Vec<Value>>;

/// How many functions of each kind can register: each kind's table (here
/// and in hosts, such as `stencil_ui`'s paint halves) is a static array of
/// this many rows, indexed by `u16` ids.
pub const MAX_REGISTERED_FUNCTIONS: usize = 256;

const _: () = assert!(MAX_REGISTERED_FUNCTIONS <= u16::MAX as usize, "function ids are `u16`");

/// The built-in filter functions (and `url()`), which no registration may
/// shadow.
const BUILTIN_FILTERS: &[&str] = &[
	"blur",
	"brightness",
	"contrast",
	"grayscale",
	"invert",
	"opacity",
	"saturate",
	"sepia",
	"hue-rotate",
	"drop-shadow",
	"url",
];

/// The built-in image functions (and `url()`, `paint()`), which no
/// registration may shadow.
const BUILTIN_IMAGES: &[&str] = &[
	"linear-gradient",
	"repeating-linear-gradient",
	"radial-gradient",
	"repeating-radial-gradient",
	"conic-gradient",
	"repeating-conic-gradient",
	"paint",
	"url",
];

/// A registered filter function ([`register_filter_fn`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FilterFnId(u16);

/// A registered image function ([`register_image_fn`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageFnId(u16);

/// A paint source `paint()` names ([`register_paint_name`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaintSourceId(u16);

impl FilterFnId {
	/// Registration index, from 0.
	#[must_use]
	pub const fn index(self) -> usize {
		self.0 as usize
	}

	/// The CSS name.
	#[must_use]
	pub fn name(self) -> &'static str {
		FILTERS.get(self.index()).name
	}

	/// The identity arguments for `other` (arguments of this function), as
	/// its [`FilterIdentity`] makes them; `None` without one.
	#[must_use]
	pub fn identity(self, other: &[Value]) -> Option<Vec<Value>> {
		FILTERS.get(self.index()).identity?(other)
	}
}

impl ImageFnId {
	/// Registration index, from 0.
	#[must_use]
	pub const fn index(self) -> usize {
		self.0 as usize
	}

	/// The CSS name.
	#[must_use]
	pub fn name(self) -> &'static str {
		IMAGES.get(self.index()).name
	}
}

impl PaintSourceId {
	/// Registration index, from 0.
	#[must_use]
	pub const fn index(self) -> usize {
		self.0 as usize
	}

	/// The name `paint()` takes.
	#[must_use]
	pub fn name(self) -> &'static str {
		PAINTS.get(self.index())
	}
}

/// A registered function's table row.
#[derive(Clone, Copy)]
struct Entry {
	name:     &'static str,
	parse:    ParseArgs,
	/// Filter functions only: [`FilterIdentity`].
	identity: Option<FilterIdentity>,
}

/// One kind's registered functions in registration order, append-only (see
/// the [module](self) docs).
struct Table<T> {
	/// Rows by id, each set once.
	rows:  [OnceLock<T>; MAX_REGISTERED_FUNCTIONS],
	/// How many rows are set: stored (release) after the row, so a reader
	/// that loads it (acquire) finds every row below it.
	count: AtomicUsize,
}

impl<T: Copy> Table<T> {
	/// No rows.
	const fn new() -> Self {
		Self {
			rows:  [const { OnceLock::new() }; MAX_REGISTERED_FUNCTIONS],
			count: AtomicUsize::new(0),
		}
	}

	/// The rows registered so far, by id.
	fn rows(&self) -> impl Iterator<Item = T> + '_ {
		self.rows[..self.count.load(Ordering::Acquire)]
			.iter()
			.filter_map(|row| row.get().copied())
	}

	/// Row `index`, which an id handed out names.
	fn get(&self, index: usize) -> T {
		match self.rows[index].get() {
			Some(&row) => row,
			None => unreachable!("ids come from registration"),
		}
	}

	/// Appends `row` (under [`REGISTER`]), returning its id.
	fn push(&self, row: T) -> u16 {
		let index = self.count.load(Ordering::Relaxed);
		if self.rows[index].set(row).is_err() {
			unreachable!("rows are appended once, under the lock");
		}
		self.count.store(index + 1, Ordering::Release);
		crate::registry::count_registration();
		index as u16
	}
}

/// Registered filter functions.
static FILTERS: Table<Entry> = Table::new();
/// Registered image functions.
static IMAGES: Table<Entry> = Table::new();
/// Registered paint source names.
static PAINTS: Table<&'static str> = Table::new();

/// Serializes registrations.
static REGISTER: Mutex<()> = Mutex::new(());

/// Panics unless `name` can register as a `kind` function: lowercase, not
/// built in, not taken, the table not full.
fn check(kind: &str, name: &str, builtin: &[&str], taken: usize, exists: bool) {
	assert!(
		!name.is_empty() && name == name.to_ascii_lowercase(),
		"registered {kind} `{name}` must be a lowercase name"
	);
	assert!(!builtin.contains(&name) && !exists, "{kind} `{name}` is already defined");
	assert!(
		taken < MAX_REGISTERED_FUNCTIONS,
		"cannot register {kind} `{name}`: all {MAX_REGISTERED_FUNCTIONS} ids are taken"
	);
}

/// Registers a filter function for `filter` and `backdrop-filter`.
///
/// `name(…)`, its arguments read by `parse`, becomes
/// [`FilterFn::Registered`](crate::FilterFn). `identity` fills it in when
/// a filter list it is missing from interpolates with one holding it
/// ([`FilterIdentity`]). Apps and plugins call this before parsing the
/// sheets that use it.
///
/// # Panics
/// On a name that is built in, taken or not lowercase, and when all
/// [`MAX_REGISTERED_FUNCTIONS`] ids are taken.
pub fn register_filter_fn(
	name: &'static str,
	parse: ParseArgs,
	identity: Option<FilterIdentity>,
) -> FilterFnId {
	let _register = REGISTER.lock();
	let exists = FILTERS.rows().any(|e| e.name == name);
	let taken = FILTERS.count.load(Ordering::Relaxed);
	check("filter function", name, BUILTIN_FILTERS, taken, exists);
	FilterFnId(FILTERS.push(Entry { name, parse, identity }))
}

/// Registers an image function.
///
/// `<image>` values (`background-image`,
/// `mask-image`, …) accept `name(…)`, its arguments read by `parse`, as
/// [`Image::Registered`](crate::Image). Apps and plugins call this at any
/// time, before parsing the sheets that use it.
///
/// # Panics
/// As [`register_filter_fn`].
pub fn register_image_fn(name: &'static str, parse: ParseArgs) -> ImageFnId {
	let _register = REGISTER.lock();
	let exists = IMAGES.rows().any(|e| e.name == name);
	let taken = IMAGES.count.load(Ordering::Relaxed);
	check("image function", name, BUILTIN_IMAGES, taken, exists);
	ImageFnId(IMAGES.push(Entry { name, parse, identity: None }))
}

/// Registers a paint source's name.
///
/// `paint(name[, <arg>]*)` parses to
/// [`Image::Paint`](crate::Image), its arguments numbers, lengths, colors,
/// strings or URLs. Hosts that draw the image register it (`stencil_ui`'s
/// `register_paint_source`).
///
/// # Panics
/// As [`register_filter_fn`] (no name is built in).
pub fn register_paint_name(name: &'static str) -> PaintSourceId {
	let _register = REGISTER.lock();
	let exists = PAINTS.rows().any(|n| n == name);
	let taken = PAINTS.count.load(Ordering::Relaxed);
	check("paint source", name, &[], taken, exists);
	PaintSourceId(PAINTS.push(name))
}

/// The registered filter function `name` (lowercase) and its grammar.
pub fn filter_fn(name: &str) -> Option<(FilterFnId, ParseArgs)> {
	let (index, entry) = FILTERS.rows().enumerate().find(|(_, e)| e.name == name)?;
	Some((FilterFnId(index as u16), entry.parse))
}

/// The registered image function `name` (lowercase) and its grammar.
pub fn image_fn(name: &str) -> Option<(ImageFnId, ParseArgs)> {
	let (index, entry) = IMAGES.rows().enumerate().find(|(_, e)| e.name == name)?;
	Some((ImageFnId(index as u16), entry.parse))
}

/// The paint source `name` (lowercase).
pub fn paint_source(name: &str) -> Option<PaintSourceId> {
	let index = PAINTS.rows().position(|n| n == name)?;
	Some(PaintSourceId(index as u16))
}
