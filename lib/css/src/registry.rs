//! Longhands registered at run time ([`register_property`]): typed
//! properties apps, effect crates and plugins add next to the built-ins
//! without patching this crate.
//!
//! Registered longhands take the ids after the built-in ones, so per-longhand
//! tables and bitsets index them like built-ins. The table is append-only: a
//! row never changes or moves once registered, and the count of rows is
//! published after the row, so readers index it without locks while
//! registration stays open for the life of the process. Parsing resolves
//! names when it runs: a sheet parsed before a longhand registered keeps its
//! declarations of that name as unknown, so register a longhand before
//! parsing the sheets that use it.

use std::sync::{
	OnceLock,
	atomic::{AtomicUsize, Ordering},
};

use parking_lot::Mutex;
use stencil_math::Vec2;

use crate::{
	CssText, PResult,
	diagnostic::{Cause, ResultAt, Text, reject},
	keywords::Keyword,
	parser::Parser,
	properties::{BUILTIN_LONGHAND_COUNT, IGNORED_PROPERTIES, Invalidation, Meta, Property},
	values::{self, Length, Value},
};

/// A registered longhand's value grammar and the [`Value`] it parses to.
#[derive(Clone, Copy, Debug)]
pub enum Syntax {
	/// `<number>`: [`Value::Number`].
	Number,
	/// `<length>` (a bare percentage is invalid): [`Value::Length`].
	Length,
	/// `<length-percentage>`: [`Value::Length`].
	LengthPercentage,
	/// `<time>`: [`Value::Time`] in seconds.
	Time,
	/// `<angle>`: [`Value::Number`] in degrees.
	Angle,
	/// `<color>`: [`Value::Color`], `currentcolor` as
	/// [`Keyword::CurrentColor`].
	Color,
	/// One of these (lowercase) identifiers: [`Value::Ident`].
	Ident(&'static [&'static str]),
	/// Two space-separated numbers ([`Value::NumberPair`]) or lengths
	/// ([`Value::LengthPair`]): `Pair(&Syntax::Number)`,
	/// `Pair(&Syntax::Length)` or `Pair(&Syntax::LengthPercentage)`.
	Pair(&'static Self),
	/// A comma-separated list of times ([`Value::Times`]) or identifiers
	/// ([`Value::Idents`]): `List(&Syntax::Time)` or `List(&Syntax::Ident(..))`.
	List(&'static Self),
	/// The registrant's own grammar, for values the other syntaxes cannot
	/// express.
	Native {
		/// Parses the whole value (CSS-wide keywords are handled before).
		parse:       fn(&mut Parser<'_>) -> PResult<Value>,
		/// Interpolates two parsed values at progress `t`; `None` interpolates
		/// by value kind ([`crate::interpolate`]).
		interpolate: Option<fn(&Value, &Value, f32) -> Value>,
	},
}

impl Syntax {
	/// Parses a value of this syntax (the caller checks exhaustion).
	pub(crate) fn parse<'i>(&self, input: &mut Parser<'i>) -> ResultAt<'i, Value> {
		Ok(match self {
			Self::Number => Value::Number(values::number(input)?),
			Self::Length => Value::Length(length(input)?),
			Self::LengthPercentage => Value::Length(values::length(input, false)?),
			Self::Time => Value::Time(values::time(input)?),
			Self::Angle => Value::Number(values::angle(input)?),
			Self::Color => values::color_or_current(input)?
				.map_or(Value::Keyword(Keyword::CurrentColor), Value::Color),
			Self::Ident(names) => Value::Ident(ident(input, names)?),
			Self::Pair(Self::Number) => {
				Value::NumberPair(Vec2::new(values::number(input)?, values::number(input)?))
			},
			Self::Pair(Self::Length) => Value::LengthPair([length(input)?, length(input)?]),
			Self::Pair(Self::LengthPercentage) => {
				Value::LengthPair([values::length(input, false)?, values::length(input, false)?])
			},
			Self::List(Self::Time) => Value::Times(input.parse_comma_separated(values::time)?.into()),
			Self::List(Self::Ident(names)) => {
				let names: &'static [&'static str] = names;
				let list = input.parse_comma_separated(|i| ident(i, names).map(CssText::Static))?;
				Value::Idents(list.into())
			},
			Self::Pair(_) | Self::List(_) => {
				return reject!("error.unsupported_registered_syntax");
			},
			Self::Native { parse, .. } => parse(input).map_err(|error| error.into::<Cause<'i>>())?,
		})
	}

	/// Panics unless this syntax is one [`Self::parse`] reads.
	fn check(&self, name: &str) {
		let supported = match self {
			Self::Ident(names) => {
				!names.is_empty()
					&& names
						.iter()
						.all(|n| !n.is_empty() && *n == n.to_ascii_lowercase())
			},
			Self::Pair(inner) => matches!(inner, Self::Number | Self::Length | Self::LengthPercentage),
			Self::List(inner) => match inner {
				Self::Time => true,
				Self::Ident(_) => {
					inner.check(name);
					true
				},
				_ => false,
			},
			_ => true,
		};
		assert!(supported, "registered property `{name}`: unsupported syntax {self:?}");
	}
}

/// Parses a `<length>`: a `<length-percentage>` but a bare percentage.
fn length<'i>(input: &mut Parser<'i>) -> ResultAt<'i, Length> {
	match values::length(input, false)? {
		Length::Percent(_) => reject!("error.expected_a_length_not_a_percentage"),
		l => Ok(l),
	}
}

/// Parses one of `names`, returning its static spelling.
fn ident<'i>(input: &mut Parser<'i>, names: &'static [&'static str]) -> ResultAt<'i, &'static str> {
	let name = input.expect_ident_cloned()?;
	match names.iter().find(|&&n| name.eq_ignore_ascii_case(n)) {
		Some(&n) => Ok(n),
		None => reject!("error.unexpected_identifier", name = Text::Lowercase(name)),
	}
}

/// What [`register_property`] adds.
#[derive(Clone, Copy, Debug)]
pub struct PropertyDesc {
	/// The CSS name: lowercase, unique, not a custom property (`--*`); a
	/// vendor prefix (`-myapp-`, `-stencil-`) keeps it apart from standard
	/// names.
	pub name:         &'static str,
	/// The value grammar.
	pub syntax:       Syntax,
	/// CSS text of the initial value, in [`Self::syntax`].
	pub initial:      &'static str,
	/// Whether the property inherits by default.
	pub inherited:    bool,
	/// Whether transitions and animations interpolate it (otherwise it flips
	/// discretely).
	pub animatable:   bool,
	/// What a change to it invalidates.
	pub invalidation: Invalidation,
}

/// A registered longhand's table row.
pub struct Registered {
	/// Its metadata.
	pub meta:   Meta,
	/// Its value grammar.
	pub syntax: Syntax,
}

/// How many longhands can register: the id space left after the built-ins.
const MAX_REGISTERED: usize = Property::LONGHAND_CAPACITY - BUILTIN_LONGHAND_COUNT;

/// Registered longhands by id minus [`BUILTIN_LONGHAND_COUNT`], each set
/// once by [`register_property`].
static REGISTERED: [OnceLock<Registered>; MAX_REGISTERED] =
	[const { OnceLock::new() }; MAX_REGISTERED];

/// How many rows of [`REGISTERED`] are set: stored (release) after the row,
/// so a reader that loads a count (acquire) finds every row below it.
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// Serializes [`register_property`]: the count it hands the next id from.
static STATE: Mutex<usize> = Mutex::new(0);

/// Longhands and functions registered so far ([`registrations`]).
static REGISTRATIONS: AtomicUsize = AtomicUsize::new(0);

/// Counts a registration once its row is published ([`registrations`]).
pub fn count_registration() {
	REGISTRATIONS.fetch_add(1, Ordering::Release);
}

/// How many longhands and functions have registered so far (one atomic
/// load): what a parse makes of a text holds while this does, so parse
/// caches keyed by text (`stencil_ui`'s `var()` results) compare it.
pub fn registrations() -> usize {
	REGISTRATIONS.load(Ordering::Acquire)
}

/// Every longhand id, in order: [`all_longhands`] is a prefix of it.
static IDS: [Property; Property::LONGHAND_CAPACITY] = {
	let mut ids = [Property::from_index(0); Property::LONGHAND_CAPACITY];
	let mut i = 0;
	while i < ids.len() {
		ids[i] = Property::from_index(i);
		i += 1;
	}
	ids
};

/// Registers a typed longhand, returning its id.
///
/// Cascade, inheritance, `var()`, transitions, animations and computed values
/// treat it like a built-in of the same syntax. Sheets parsed and styles
/// computed after registration see it.
///
/// # Panics
/// On a name that is taken or malformed, on an unsupported [`Syntax`], on
/// an initial value that does not parse, and when the id space is full.
pub fn register_property(desc: PropertyDesc) -> Property {
	let PropertyDesc { name, syntax, initial, inherited, animatable, invalidation } = desc;
	assert!(
		!name.is_empty() && !name.starts_with("--") && name == name.to_ascii_lowercase(),
		"registered property name `{name}` must be lowercase and not a custom property"
	);
	syntax.check(name);
	let mut parsed = Parser::new(initial);
	if let Err(error) = parsed.parse_entirely(|i| syntax.parse(i)) {
		panic!("initial value `{initial}` of registered property `{name}` does not parse: {error:?}");
	}
	let mut count = STATE.lock();
	let taken = Property::lookup_builtin(name).is_some()
		|| IGNORED_PROPERTIES.contains(&name)
		|| REGISTERED[..*count]
			.iter()
			.filter_map(OnceLock::get)
			.any(|r| r.meta.name == name);
	assert!(!taken, "property `{name}` is already defined");
	assert!(
		*count < MAX_REGISTERED,
		"cannot register `{name}`: all {MAX_REGISTERED} registered property ids are taken"
	);
	let index = *count;
	let meta = Meta {
		name,
		ident: name,
		initial: Some(initial),
		inherited,
		animatable,
		invalidation,
		longhands: &[],
	};
	if REGISTERED[index].set(Registered { meta, syntax }).is_err() {
		unreachable!("registered ids are handed out once, under the lock");
	}
	*count += 1;
	COUNT.store(*count, Ordering::Release);
	count_registration();
	Property::from_index(BUILTIN_LONGHAND_COUNT + index)
}

/// Every longhand, built-in then registered so far.
pub fn all_longhands() -> &'static [Property] {
	&IDS[..BUILTIN_LONGHAND_COUNT + COUNT.load(Ordering::Acquire)]
}

/// The table row of registered longhand `p`.
pub fn entry(p: Property) -> &'static Registered {
	match REGISTERED[p.index() - BUILTIN_LONGHAND_COUNT].get() {
		Some(registered) => registered,
		None => unreachable!("registered ids come from `register_property`"),
	}
}
