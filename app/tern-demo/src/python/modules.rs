//! The modules programs import: some of their functions here, the rest in
//! Python beside this file.

use std::{
	cell::RefCell,
	rc::Rc,
	time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use num_bigint::BigInt;
use num_traits::{FromPrimitive, Signed, ToPrimitive};
use regex::Regex;
use stencil_hash::HashMap;

use super::{
	files,
	random::Twister,
	types::{self, int, natives, raise, text, type_error},
	value::{Dict, Globals, Names, Native, R, Sym, Value},
	vm::{Args, Vm},
};

/// The version of Python programs are told.
pub(super) const VERSION: (i64, i64, i64) = (3, 13, 0);

/// The modules written in Python.
const SOURCES: &[(&str, &str)] = &[
	("abc", include_str!("lib/abc.py")),
	("bisect", include_str!("lib/bisect.py")),
	("collections", include_str!("lib/collections.py")),
	("contextlib", include_str!("lib/contextlib.py")),
	("copy", include_str!("lib/copy.py")),
	("csv", include_str!("lib/csv.py")),
	("dataclasses", include_str!("lib/dataclasses.py")),
	("datetime", include_str!("lib/datetime.py")),
	("enum", include_str!("lib/enum.py")),
	("fractions", include_str!("lib/fractions.py")),
	("functools", include_str!("lib/functools.py")),
	("heapq", include_str!("lib/heapq.py")),
	("io", include_str!("lib/io.py")),
	("itertools", include_str!("lib/itertools.py")),
	("json", include_str!("lib/json.py")),
	("operator", include_str!("lib/operator.py")),
	("os", include_str!("lib/os.py")),
	("pathlib", include_str!("lib/pathlib.py")),
	("plot", include_str!("lib/plot.py")),
	("pprint", include_str!("lib/pprint.py")),
	("random", include_str!("lib/random.py")),
	("re", include_str!("lib/re.py")),
	("statistics", include_str!("lib/statistics.py")),
	("string", include_str!("lib/string.py")),
	("textwrap", include_str!("lib/textwrap.py")),
	("typing", include_str!("lib/typing.py")),
];

/// The functions of modules written here.
const NATIVE: &[(&str, &[Native])] = &[
	("io", IO),
	("json", JSON),
	("math", MATH),
	("os", OS),
	("random", RANDOM),
	("re", RE),
	("sys", SYS),
	("time", TIME),
	("datetime", DATETIME),
];

/// Modules people ask for that are not here.
const KNOWN: &[&str] = &[
	"argparse",
	"asyncio",
	"calendar",
	"decimal",
	"django",
	"flask",
	"glob",
	"hashlib",
	"http",
	"inspect",
	"logging",
	"matplotlib",
	"multiprocessing",
	"numpy",
	"pandas",
	"pickle",
	"platform",
	"pytest",
	"requests",
	"scipy",
	"secrets",
	"shutil",
	"sklearn",
	"socket",
	"sqlite3",
	"subprocess",
	"tempfile",
	"threading",
	"tkinter",
	"torch",
	"turtle",
	"unittest",
	"urllib",
	"uuid",
	"warnings",
];

/// The Python part of module `name`.
pub(super) fn source(name: &str) -> Option<&'static str> {
	SOURCES
		.iter()
		.find(|(module, _)| *module == name)
		.map(|(_, source)| *source)
}

/// Whether module `name` is on the demo computer.
pub(super) fn exists(name: &str) -> bool {
	source(name).is_some() || NATIVE.iter().any(|(module, _)| *module == name)
}

/// Whether `name` is a module real computers have or can get.
pub(super) fn is_known(name: &str) -> bool {
	KNOWN.contains(&name)
}

/// Every module there is, for completion.
pub(super) fn names() -> impl Iterator<Item = &'static str> {
	SOURCES.iter().map(|(name, _)| *name).chain(
		NATIVE
			.iter()
			.map(|(name, _)| *name)
			.filter(|name| source(name).is_none()),
	)
}

/// Puts what module `name` has here into `names`; whether there is one.
pub(super) fn fill(vm: &Vm<'_>, name: &str, names: &Globals) -> R<bool> {
	if !exists(name) {
		return Ok(false);
	}
	let mut names = names.borrow_mut();
	for (_, natives) in NATIVE.iter().filter(|(module, _)| *module == name) {
		names.extend(
			natives
				.iter()
				.map(|native| (Sym::new(native.name), Value::Native(native))),
		);
	}
	let mut set = |name: &str, value: Value| {
		names.insert(Sym::new(name), value);
	};
	match name {
		"math" => {
			set("pi", Value::Float(std::f64::consts::PI));
			set("e", Value::Float(std::f64::consts::E));
			set("tau", Value::Float(std::f64::consts::TAU));
			set("inf", Value::Float(f64::INFINITY));
			set("nan", Value::Float(f64::NAN));
		},
		"sys" => {
			let (major, minor, micro) = VERSION;
			set("version", Value::from(format!("{major}.{minor}.{micro} (Tern's demo Python)")));
			set(
				"version_info",
				Value::tuple(vec![Value::Int(major), Value::Int(minor), Value::Int(micro)]),
			);
			set("platform", Value::from("demo"));
			set("maxsize", Value::Int(i64::MAX));
			set("byteorder", Value::from("little"));
			set(
				"argv",
				Value::list(
					vm.state
						.argv
						.iter()
						.map(|arg| Value::from(arg.as_str()))
						.collect(),
				),
			);
			set("path", Value::list(vec![Value::from(files::shown(vm.state, &vm.state.path))]));
			set("executable", Value::from("/usr/bin/python3"));
			set("stdout", stream(false));
			set("stderr", stream(true));
		},
		_ => {},
	}
	Ok(true)
}

/// `sys.stdout` or `sys.stderr`.
fn stream(error: bool) -> Value {
	const OUT: &[Native] = natives! {
		"write" => |vm, a| {
			let [out] = a.exactly()?;
			let out = text(&out)?;
			vm.host.write(&out);
			Ok(Value::from(out.chars()))
		},
		"flush" => |_, _| Ok(Value::None),
		"isatty" => |_, _| Ok(Value::Bool(false)),
	};
	const ERROR: &[Native] = natives! {
		"write" => |vm, a| {
			let [out] = a.exactly()?;
			let out = text(&out)?;
			vm.host.write_error(&out);
			Ok(Value::from(out.chars()))
		},
		"flush" => |_, _| Ok(Value::None),
		"isatty" => |_, _| Ok(Value::Bool(false)),
	};
	let names: Names = (if error { ERROR } else { OUT })
		.iter()
		.map(|native| (Sym::new(native.name), Value::Native(native)))
		.collect();
	let name = if error { "<stderr>" } else { "<stdout>" };
	Value::Module(Rc::new(super::value::Module {
		name:  Rc::from(name),
		names: Rc::new(RefCell::new(names)),
	}))
}

fn number(vm: &mut Vm<'_>, value: &Value) -> R<f64> {
	if let Value::Float(n) = value {
		return Ok(*n);
	}
	if let Some(value) = vm.custom(value, super::value::sym::FLOAT, Vec::new())?
		&& let Some(n) = value.as_f64()
	{
		return Ok(n);
	}
	match value.as_f64() {
		Some(n) if n.is_infinite() => {
			Err(raise("OverflowError", "int too large to convert to float"))
		},
		Some(n) => Ok(n),
		None => Err(type_error(format!("must be real number, not {}", types::name_of(value)))),
	}
}

/// `f(x)`, an error where it is not a number.
fn apply(vm: &mut Vm<'_>, a: Args, f: fn(f64) -> f64) -> R<Value> {
	let [x] = a.exactly()?;
	let x = number(vm, &x)?;
	let y = f(x);
	if y.is_nan() && !x.is_nan() {
		return Err(raise("ValueError", "math domain error"));
	}
	if y.is_infinite() && x.is_finite() {
		return Err(raise("OverflowError", "math range error"));
	}
	Ok(Value::Float(y))
}

fn log(vm: &mut Vm<'_>, value: &Value, f: fn(f64) -> f64) -> R<f64> {
	// An integer past a float's range still has a logarithm.
	if let Value::Big(n) = value
		&& n.is_positive()
		&& n.bits() > 1000
	{
		let shift = n.bits() - 60;
		let top = (&**n >> shift).to_f64().unwrap_or(1.0);
		return Ok(f(top) + shift as f64 * f(2.0));
	}
	let x = number(vm, value)?;
	if x <= 0.0 {
		return Err(raise("ValueError", "math domain error"));
	}
	Ok(f(x))
}

/// The integer `f` rounds to.
fn rounded(vm: &mut Vm<'_>, a: Args, f: fn(f64) -> f64, method: &str) -> R<Value> {
	let [value] = a.exactly()?;
	if let Some(value) = vm.custom(&value, Sym::new(method), Vec::new())? {
		return Ok(value);
	}
	if let Some(n) = value.plain().as_big() {
		return Ok(Value::int(n));
	}
	let x = number(vm, &value)?;
	BigInt::from_f64(f(x)).map(Value::int).ok_or_else(|| {
		if x.is_nan() {
			raise("ValueError", "cannot convert float NaN to integer")
		} else {
			raise("OverflowError", "cannot convert float infinity to integer")
		}
	})
}

fn whole(vm: &mut Vm<'_>, value: &Value) -> R<BigInt> {
	vm.whole(value)?.ok_or_else(|| {
		type_error(format!("'{}' object cannot be interpreted as an integer", types::name_of(value)))
	})
}

fn gcd(a: BigInt, b: BigInt) -> BigInt {
	let (mut a, mut b) = (a.abs(), b.abs());
	while b != 0.into() {
		(a, b) = (b.clone(), a % b);
	}
	a
}

/// The product of `from..=to`, refused where it has too many digits.
fn product(vm: &mut Vm<'_>, from: i64, to: i64) -> R<BigInt> {
	let mut out = BigInt::from(1);
	for n in from..=to {
		vm.tick()?;
		out *= n;
		if out.bits() > 1 << 22 {
			return Err(raise(
				"OverflowError",
				"the result has too many digits for the demo computer",
			));
		}
	}
	Ok(out)
}

const MATH: &[Native] = natives! {
	"sqrt" => |vm, a| apply(vm, a, f64::sqrt),
	"cbrt" => |vm, a| apply(vm, a, f64::cbrt),
	"exp" => |vm, a| apply(vm, a, f64::exp),
	"expm1" => |vm, a| apply(vm, a, f64::exp_m1),
	"sin" => |vm, a| apply(vm, a, f64::sin),
	"cos" => |vm, a| apply(vm, a, f64::cos),
	"tan" => |vm, a| apply(vm, a, f64::tan),
	"asin" => |vm, a| apply(vm, a, f64::asin),
	"acos" => |vm, a| apply(vm, a, f64::acos),
	"atan" => |vm, a| apply(vm, a, f64::atan),
	"sinh" => |vm, a| apply(vm, a, f64::sinh),
	"cosh" => |vm, a| apply(vm, a, f64::cosh),
	"tanh" => |vm, a| apply(vm, a, f64::tanh),
	"asinh" => |vm, a| apply(vm, a, f64::asinh),
	"acosh" => |vm, a| apply(vm, a, f64::acosh),
	"atanh" => |vm, a| apply(vm, a, f64::atanh),
	"fabs" => |vm, a| apply(vm, a, f64::abs),
	"degrees" => |vm, a| apply(vm, a, f64::to_degrees),
	"radians" => |vm, a| apply(vm, a, f64::to_radians),
	"atan2" => |vm, a| {
		let [y, x] = a.exactly()?;
		Ok(Value::Float(number(vm, &y)?.atan2(number(vm, &x)?)))
	},
	"pow" => |vm, a| {
		let [x, y] = a.exactly()?;
		let (x, y) = (Value::Float(number(vm, &x)?), Value::Float(number(vm, &y)?));
		vm.binary(super::ast::Binary::Pow, &x, &y)
	},
	"fmod" => |vm, a| {
		let [x, y] = a.exactly()?;
		let (x, y) = (number(vm, &x)?, number(vm, &y)?);
		if y == 0.0 {
			return Err(raise("ValueError", "math domain error"));
		}
		Ok(Value::Float(x % y))
	},
	"copysign" => |vm, a| {
		let [x, y] = a.exactly()?;
		Ok(Value::Float(number(vm, &x)?.copysign(number(vm, &y)?)))
	},
	"log" => |vm, a| {
		let [x, base] = a.bind(["x", "base"], 1)?;
		let x = log(vm, &x.unwrap_or(Value::None), f64::ln)?;
		Ok(Value::Float(match base {
			Some(base) => {
				let base = log(vm, &base, f64::ln)?;
				if base == 0.0 {
					return Err(raise("ZeroDivisionError", "division by zero"));
				}
				x / base
			},
			None => x,
		}))
	},
	"log2" => |vm, a| {
		let [x] = a.exactly()?;
		log(vm, &x, f64::log2).map(Value::Float)
	},
	"log10" => |vm, a| {
		let [x] = a.exactly()?;
		log(vm, &x, f64::log10).map(Value::Float)
	},
	"log1p" => |vm, a| apply(vm, a, f64::ln_1p),
	"floor" => |vm, a| rounded(vm, a, f64::floor, "__floor__"),
	"ceil" => |vm, a| rounded(vm, a, f64::ceil, "__ceil__"),
	"trunc" => |vm, a| rounded(vm, a, f64::trunc, "__trunc__"),
	"modf" => |vm, a| {
		let [x] = a.exactly()?;
		let x = number(vm, &x)?;
		Ok(Value::tuple(vec![Value::Float(x.fract()), Value::Float(x.trunc())]))
	},
	"hypot" => |vm, a| {
		let mut total = 0.0f64;
		for x in &a.pos {
			total = total.hypot(number(vm, x)?);
		}
		Ok(Value::Float(total))
	},
	"dist" => |vm, a| {
		let [p, q] = a.exactly()?;
		let (p, q) = (vm.collect(&p)?, vm.collect(&q)?);
		if p.len() != q.len() {
			return Err(raise("ValueError", "both points must have the same number of dimensions"));
		}
		let mut total = 0.0f64;
		for (p, q) in p.iter().zip(&q) {
			total = total.hypot(number(vm, p)? - number(vm, q)?);
		}
		Ok(Value::Float(total))
	},
	"factorial" => |vm, a| {
		let [n] = a.exactly()?;
		if matches!(n, Value::Float(_)) {
			return Err(type_error("'float' object cannot be interpreted as an integer"));
		}
		let n = int(vm, &n)?;
		if n < 0 {
			return Err(raise("ValueError", "factorial() not defined for negative values"));
		}
		product(vm, 2, n).map(Value::int)
	},
	"comb" => |vm, a| {
		let [n, k] = a.exactly()?;
		let (n, k) = (int(vm, &n)?, int(vm, &k)?);
		if n < 0 || k < 0 {
			return Err(raise("ValueError", "n and k must be non-negative integers"));
		}
		if k > n {
			return Ok(Value::Int(0));
		}
		let k = k.min(n - k);
		Ok(Value::int(product(vm, n - k + 1, n)? / product(vm, 2, k)?))
	},
	"perm" => |vm, a| {
		let [n, k] = a.bind(["n", "k"], 1)?;
		let n = int(vm, &n.unwrap_or(Value::None))?;
		let k = match k {
			Some(k) => int(vm, &k)?,
			None => n,
		};
		if k > n {
			return Ok(Value::Int(0));
		}
		product(vm, n - k + 1, n).map(Value::int)
	},
	"gcd" => |vm, a| {
		let mut out = BigInt::from(0);
		for n in &a.pos {
			out = gcd(out, whole(vm, n)?);
		}
		Ok(Value::int(out))
	},
	"lcm" => |vm, a| {
		let mut out = BigInt::from(1);
		for n in &a.pos {
			let n = whole(vm, n)?;
			if n == 0.into() {
				return Ok(Value::Int(0));
			}
			out = (&out * &n).abs() / gcd(out, n);
		}
		Ok(Value::int(out))
	},
	"isqrt" => |vm, a| {
		let [n] = a.exactly()?;
		let n = whole(vm, &n)?;
		if n.is_negative() {
			return Err(raise("ValueError", "isqrt() argument must be nonnegative"));
		}
		Ok(Value::int(n.sqrt()))
	},
	"prod" => |vm, a| {
		let [items, start] = a.bind(["iterable", "start"], 1)?;
		let mut out = start.unwrap_or(Value::Int(1));
		for item in vm.collect(&items.unwrap_or(Value::None))? {
			out = vm.binary(super::ast::Binary::Mul, &out, &item)?;
		}
		Ok(out)
	},
	"fsum" => |vm, a| {
		let [items] = a.exactly()?;
		let (mut sum, mut lost) = (0.0f64, 0.0f64);
		for item in vm.collect(&items)? {
			let x = number(vm, &item)?;
			let next = sum + x;
			lost += if sum.abs() >= x.abs() { (sum - next) + x } else { (x - next) + sum };
			sum = next;
		}
		Ok(Value::Float(sum + lost))
	},
	"isclose" => |vm, a| {
		let [x, y, relative, absolute] = a.bind(["a", "b", "rel_tol", "abs_tol"], 2)?;
		let (x, y) = (number(vm, &x.unwrap_or(Value::None))?, number(vm, &y.unwrap_or(Value::None))?);
		let relative = match relative {
			Some(relative) => number(vm, &relative)?,
			None => 1e-9,
		};
		let absolute = match absolute {
			Some(absolute) => number(vm, &absolute)?,
			None => 0.0,
		};
		Ok(Value::Bool(x == y || (x - y).abs() <= (relative * x.abs().max(y.abs())).max(absolute)))
	},
	"isnan" => |vm, a| {
		let [x] = a.exactly()?;
		Ok(Value::Bool(number(vm, &x)?.is_nan()))
	},
	"isinf" => |vm, a| {
		let [x] = a.exactly()?;
		Ok(Value::Bool(number(vm, &x)?.is_infinite()))
	},
	"isfinite" => |vm, a| {
		let [x] = a.exactly()?;
		Ok(Value::Bool(number(vm, &x)?.is_finite()))
	},
};

const SYS: &[Native] = natives! {
	"exit" => |vm, a| {
		let class = Value::Class(types::exception("SystemExit"));
		let error = vm.call(&class, Args::of(a.pos))?;
		Err(vm.exception(&error)?)
	},
	"getrecursionlimit" => |_, _| Ok(Value::Int(1000)),
	"setrecursionlimit" => |_, _| Ok(Value::None),
	"set_int_max_str_digits" => |_, _| Ok(Value::None),
	"getsizeof" => |vm, a| {
		let [value] = a.exactly()?;
		let items = match &value {
			Value::Str(text) => text.len(),
			Value::List(_) | Value::Tuple(_) | Value::Dict(_) | Value::Set(_) => 8 * vm.len(&value)?,
			_ => 0,
		};
		Ok(Value::from(56 + items))
	},
};

thread_local! {
	/// What `perf_counter` counts from.
	static START: Instant = Instant::now();
	/// The patterns compiled so far.
	static PATTERNS: RefCell<HashMap<(String, i64), Regex>> = RefCell::default();
}

fn counter() -> Duration {
	START.with(Instant::elapsed) + Duration::from_secs(1)
}

fn now() -> Duration {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
}

const TIME: &[Native] = natives! {
	"time" => |_, _| Ok(Value::Float(now().as_secs_f64())),
	"time_ns" => |_, _| Ok(Value::Int(now().as_nanos() as i64)),
	"perf_counter" => |_, _| Ok(Value::Float(counter().as_secs_f64())),
	"perf_counter_ns" => |_, _| Ok(Value::Int(counter().as_nanos() as i64)),
	"monotonic" => |_, _| Ok(Value::Float(counter().as_secs_f64())),
	"process_time" => |_, _| Ok(Value::Float(counter().as_secs_f64())),
	"sleep" => |vm, a| {
		let [seconds] = a.exactly()?;
		let seconds = number(vm, &seconds)?;
		if seconds < 0.0 {
			return Err(raise("ValueError", "sleep length must be non-negative"));
		}
		vm.pause(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX / 4))?;
		Ok(Value::None)
	},
	"strftime" => |_, a| {
		let [format] = a.exactly()?;
		let shown = jiff::Zoned::now().strftime(&**text(&format)?).to_string();
		Ok(Value::from(shown))
	},
	"ctime" => |_, _| Ok(Value::from(jiff::Zoned::now().strftime("%a %b %e %H:%M:%S %Y").to_string())),
};

const DATETIME: &[Native] = natives! {
	// The local time now and how far it is ahead of UTC.
	"_now" => |_, _| {
		let now = jiff::Zoned::now();
		let parts = [
			i64::from(now.year()),
			i64::from(now.month()),
			i64::from(now.day()),
			i64::from(now.hour()),
			i64::from(now.minute()),
			i64::from(now.second()),
			i64::from(now.subsec_nanosecond() / 1000),
			i64::from(now.offset().seconds()),
		];
		Ok(Value::tuple(parts.map(Value::Int).to_vec()))
	},
	// How far the local time was ahead of UTC at a timestamp.
	"_offset" => |vm, a| {
		let [at] = a.exactly()?;
		let at = jiff::Timestamp::from_second(number(vm, &at)? as i64)
			.map_err(|_| raise("ValueError", "year is out of range"))?;
		Ok(Value::Int(at.to_zoned(jiff::tz::TimeZone::system()).offset().seconds().into()))
	},
};

fn generator<'v>(vm: &'v mut Vm<'_>, at: &Value) -> &'v mut Twister {
	let last = vm.state.random.len() - 1;
	let at = match at {
		Value::Int(at) => (*at as usize).min(last),
		_ => 0,
	};
	&mut vm.state.random[at]
}

const RANDOM: &[Native] = natives! {
	// A generator of its own; its number.
	"_new" => |vm, _| {
		if vm.state.random.len() > 1000 {
			vm.state.random.truncate(1);
		}
		vm.state.random.push(Twister::new(&[0]));
		Ok(Value::from(vm.state.random.len() - 1))
	},
	"_seed" => |vm, a| {
		let [at, seed] = a.exactly()?;
		let key = match seed.plain() {
			Value::None => {
				let now = now().as_nanos() as u64;
				vec![now as u32, (now >> 32) as u32]
			},
			plain => match plain.as_big() {
				Some(n) => n.magnitude().to_u32_digits(),
				None => {
					let hash = vm.hash(&seed)?;
					vec![hash as u32, (hash >> 32) as u32]
				},
			},
		};
		*generator(vm, &at) = Twister::new(&key);
		Ok(Value::None)
	},
	"_random" => |vm, a| {
		let [at] = a.exactly()?;
		Ok(Value::Float(generator(vm, &at).float()))
	},
	"_bits" => |vm, a| {
		let [at, count] = a.exactly()?;
		let count = int(vm, &count)?;
		if !(0..=100_000).contains(&count) {
			return Err(raise("ValueError", "number of bits must be non-negative"));
		}
		let mut words = Vec::new();
		let mut left = count;
		while left > 0 {
			let word = generator(vm, &at).next();
			words.push(if left < 32 { word >> (32 - left) } else { word });
			left -= 32;
		}
		Ok(Value::int(BigInt::from_slice(num_bigint::Sign::Plus, &words)))
	},
};

const OS: &[Native] = natives! {
	"getcwd" => |vm, _| Ok(Value::from(files::shown(vm.state, &vm.state.cwd))),
	"chdir" => |vm, a| {
		let [path] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let dir = files::real(vm.state, &name)?;
		if !dir.is_dir() {
			return Err(files::failed(&std::io::ErrorKind::NotFound.into(), &name));
		}
		vm.state.cwd = dir;
		Ok(Value::None)
	},
	"_list" => |vm, a| {
		let [path] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let dir = files::real(vm.state, &name)?;
		let entries = std::fs::read_dir(dir).map_err(|error| files::failed(&error, &name))?;
		let mut names: Vec<String> = entries
			.filter_map(|entry| Some(entry.ok()?.file_name().to_string_lossy().into_owned()))
			.collect();
		names.sort_unstable();
		Ok(Value::list(names.into_iter().map(Value::from).collect()))
	},
	// Whether it is a file, a folder, its size and when it changed; None
	// where nothing is.
	"_stat" => |vm, a| {
		let [path] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let Ok(meta) = files::real(vm.state, &name).and_then(|path| {
			std::fs::metadata(path).map_err(|error| files::failed(&error, &name))
		}) else {
			return Ok(Value::None);
		};
		let changed = meta
			.modified()
			.ok()
			.and_then(|at| at.duration_since(UNIX_EPOCH).ok())
			.unwrap_or_default();
		Ok(Value::tuple(vec![
			Value::Bool(meta.is_file()),
			Value::Bool(meta.is_dir()),
			Value::Int(meta.len() as i64),
			Value::Float(changed.as_secs_f64()),
		]))
	},
	"_mkdir" => |vm, a| {
		let [path, parents] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let dir = files::real(vm.state, &name)?;
		if vm.truth(&parents)? { std::fs::create_dir_all(dir) } else { std::fs::create_dir(dir) }
			.map_err(|error| files::failed(&error, &name))?;
		Ok(Value::None)
	},
	"remove" => |vm, a| {
		let [path] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let file = files::real(vm.state, &name)?;
		std::fs::remove_file(file).map_err(|error| files::failed(&error, &name))?;
		Ok(Value::None)
	},
	"rmdir" => |vm, a| {
		let [path] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let dir = files::real(vm.state, &name)?;
		if dir == vm.state.home {
			return Err(files::failed(&std::io::ErrorKind::PermissionDenied.into(), &name));
		}
		std::fs::remove_dir(dir).map_err(|error| files::failed(&error, &name))?;
		Ok(Value::None)
	},
	"rename" => |vm, a| {
		let [from, to] = a.exactly()?;
		let (from, to) = (path_text(vm, &from)?, path_text(vm, &to)?);
		let (source, target) = (files::real(vm.state, &from)?, files::real(vm.state, &to)?);
		std::fs::rename(source, target).map_err(|error| files::failed(&error, &from))?;
		Ok(Value::None)
	},
};

/// The path a string or a `Path` says.
fn path_text(vm: &mut Vm<'_>, value: &Value) -> R<String> {
	match vm.custom(value, super::value::sym::FSPATH, Vec::new())? {
		Some(path) => vm.str(&path),
		None => match value {
			Value::Str(path) => Ok(path.to_string()),
			_ => Err(type_error(format!(
				"expected str, bytes or os.PathLike object, not {}",
				types::name_of(value)
			))),
		},
	}
}

const IO: &[Native] = natives! {
	"_read" => |vm, a| {
		let [path] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let file = files::real(vm.state, &name)?;
		if file.is_dir() {
			return Err(files::failed(&std::io::ErrorKind::IsADirectory.into(), &name));
		}
		let size = std::fs::metadata(&file).map_or(0, |meta| meta.len());
		Vm::room(size as usize)?;
		let bytes = std::fs::read(file).map_err(|error| files::failed(&error, &name))?;
		Ok(Value::Bytes(Rc::new(bytes)))
	},
	// Writes bytes at the end of a file, emptied first when asked.
	"_write" => |vm, a| {
		use std::io::Write;

		let [path, bytes, empty] = a.exactly()?;
		let name = path_text(vm, &path)?;
		let file = files::real(vm.state, &name)?;
		let empty = vm.truth(&empty)?;
		let bytes = match &bytes {
			Value::Bytes(bytes) => bytes.as_slice(),
			Value::Str(text) => text.as_bytes(),
			_ => return Err(type_error("write() argument must be str")),
		};
		let mut open = std::fs::OpenOptions::new();
		open.create(true);
		if empty {
			open.write(true).truncate(true);
		} else {
			open.append(true);
		}
		open
			.open(file)
			.and_then(|mut file| file.write_all(bytes))
			.map_err(|error| files::failed(&error, &name))?;
		Ok(Value::None)
	},
	"_path" => |vm, a| {
		let [path] = a.exactly()?;
		path_text(vm, &path).map(Value::from)
	},
};

/// The pattern in the syntax the `regex` crate reads.
fn compiled(pattern: &str, flags: i64) -> R<Regex> {
	let key = (pattern.to_owned(), flags);
	if let Some(regex) = PATTERNS.with_borrow(|patterns| patterns.get(&key).cloned()) {
		return Ok(regex);
	}
	let mut source = pattern.replace("\\Z", "\\z");
	for (group, why) in [
		("(?=", "look-ahead"),
		("(?!", "look-ahead"),
		("(?<=", "look-behind"),
		("(?<!", "look-behind"),
	] {
		if source.contains(group) {
			return Err(raise(
				"ValueError",
				format!("regular expressions with {why} are not on the demo computer"),
			));
		}
	}
	// `{` that starts no repetition is itself in Python.
	if !source.contains('{') {
		source = source.replace('}', "\\}");
	}
	let regex = regex::RegexBuilder::new(&source)
		.case_insensitive(flags & 2 != 0)
		.multi_line(flags & 8 != 0)
		.dot_matches_new_line(flags & 16 != 0)
		.ignore_whitespace(flags & 64 != 0)
		.size_limit(4 << 20)
		.build()
		.map_err(|error| {
			let said = error.to_string();
			let last = said.lines().last().unwrap_or("bad pattern");
			raise("ValueError", format!("bad pattern: {}", last.trim_start_matches("error: ")))
		})?;
	PATTERNS.with_borrow_mut(|patterns| {
		if patterns.len() > 200 {
			patterns.clear();
		}
		patterns.insert(key, regex.clone());
	});
	Ok(regex)
}

const RE: &[Native] = natives! {
	// Every match from a character on (the first alone when asked): the
	// start and end of the match and its groups, in characters.
	"_find" => |vm, a| {
		let [pattern, flags, subject, from, one] = a.exactly()?;
		let regex = compiled(&text(&pattern)?, int(vm, &flags)?)?;
		let (subject, from) = (text(&subject)?, int(vm, &from)?.max(0) as usize);
		let one = vm.truth(&one)?;
		if from > subject.chars() {
			return Ok(Value::list(Vec::new()));
		}
		let ascii = subject.is_ascii();
		// Matches come in order, so characters are counted on from the last.
		let mut last = (0usize, 0usize);
		let mut out = Vec::new();
		let mut at = subject.offset(from);
		while let Some(found) = regex.captures_at(&subject, at) {
			vm.tick()?;
			let Some(whole) = found.get(0) else { break };
			let mut place = |byte: usize| {
				if ascii {
					return byte;
				}
				if byte < last.0 {
					last = (0, 0);
				}
				last = (byte, last.1 + subject[last.0..byte].chars().count());
				last.1
			};
			let spans = found
				.iter()
				.map(|group| match group {
					Some(group) => Value::tuple(vec![
						Value::from(place(group.start())),
						Value::from(place(group.end())),
					]),
					None => Value::None,
				})
				.collect();
			out.push(Value::tuple(spans));
			if one {
				break;
			}
			at = if whole.is_empty() {
				let Some(c) = subject[whole.end()..].chars().next() else { break };
				whole.end() + c.len_utf8()
			} else {
				whole.end()
			};
		}
		Ok(Value::list(out))
	},
	// The groups' names, None for one without.
	"_groups" => |vm, a| {
		let [pattern, flags] = a.exactly()?;
		let regex = compiled(&text(&pattern)?, int(vm, &flags)?)?;
		let names = regex
			.capture_names()
			.map(|name| name.map_or(Value::None, Value::from))
			.collect();
		Ok(Value::list(names))
	},
};

/// Reads JSON.
struct Reader<'a, 'v, 'h> {
	vm:    &'v mut Vm<'h>,
	text:  &'a str,
	at:    usize,
	depth: usize,
}

impl Reader<'_, '_, '_> {
	fn error(&self, message: &str) -> super::value::Exc {
		let before = &self.text[..self.at.min(self.text.len())];
		let line = before.matches('\n').count() + 1;
		let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
		raise(
			"ValueError",
			format!("{message}: line {line} column {column} (char {})", before.chars().count()),
		)
	}

	fn space(&mut self) {
		let rest = &self.text[self.at..];
		self.at += rest.len() - rest.trim_start_matches([' ', '\t', '\n', '\r']).len();
	}

	fn take(&mut self, what: &str) -> bool {
		let is = self.text[self.at..].starts_with(what);
		self.at += if is { what.len() } else { 0 };
		is
	}

	fn value(&mut self) -> R<Value> {
		self.space();
		self.vm.tick()?;
		for (word, value) in [
			("null", Value::None),
			("true", Value::Bool(true)),
			("false", Value::Bool(false)),
			("NaN", Value::Float(f64::NAN)),
			("Infinity", Value::Float(f64::INFINITY)),
			("-Infinity", Value::Float(f64::NEG_INFINITY)),
		] {
			if self.take(word) {
				return Ok(value);
			}
		}
		self.depth += 1;
		if self.depth > 200 {
			return Err(raise("RecursionError", "maximum recursion depth exceeded"));
		}
		let value = match self.text[self.at..].chars().next() {
			Some('"') => self.string().map(Value::from),
			Some('[') => self.array(),
			Some('{') => self.object(),
			Some('-' | '0'..='9') => self.number(),
			_ => Err(self.error("Expecting value")),
		};
		self.depth -= 1;
		value
	}

	fn array(&mut self) -> R<Value> {
		self.at += 1;
		let mut items = Vec::new();
		self.space();
		if self.take("]") {
			return Ok(Value::list(items));
		}
		loop {
			items.push(self.value()?);
			self.space();
			if self.take("]") {
				return Ok(Value::list(items));
			}
			if !self.take(",") {
				return Err(self.error("Expecting ',' delimiter"));
			}
		}
	}

	fn object(&mut self) -> R<Value> {
		self.at += 1;
		let dict = RefCell::new(Dict::default());
		self.space();
		if self.take("}") {
			return Ok(Value::dict(dict.into_inner()));
		}
		loop {
			self.space();
			if !self.text[self.at..].starts_with('"') {
				return Err(self.error("Expecting property name enclosed in double quotes"));
			}
			let key = self.string()?;
			self.space();
			if !self.take(":") {
				return Err(self.error("Expecting ':' delimiter"));
			}
			let value = self.value()?;
			self.vm.dict_set(&dict, Value::from(key), value)?;
			self.space();
			if self.take("}") {
				return Ok(Value::dict(dict.into_inner()));
			}
			if !self.take(",") {
				return Err(self.error("Expecting ',' delimiter"));
			}
		}
	}

	fn number(&mut self) -> R<Value> {
		let rest = &self.text[self.at..];
		let end = rest
			.find(|c: char| !matches!(c, '0'..='9' | '-' | '+' | '.' | 'e' | 'E'))
			.unwrap_or(rest.len());
		let digits = &rest[..end];
		let value = if digits.contains(['.', 'e', 'E']) {
			digits.parse().ok().map(Value::Float)
		} else {
			digits.parse::<BigInt>().ok().map(Value::int)
		};
		let value = value.ok_or_else(|| self.error("Expecting value"))?;
		self.at += end;
		Ok(value)
	}

	fn string(&mut self) -> R<String> {
		let began = self.at;
		self.at += 1;
		let mut out = String::new();
		loop {
			let Some(c) = self.text[self.at..].chars().next() else {
				self.at = began;
				return Err(self.error("Unterminated string starting at"));
			};
			self.at += c.len_utf8();
			match c {
				'"' => return Ok(out),
				'\\' => {
					let escape = self.text[self.at..].chars().next().unwrap_or(' ');
					self.at += escape.len_utf8();
					match escape {
						'n' => out.push('\n'),
						't' => out.push('\t'),
						'r' => out.push('\r'),
						'b' => out.push('\u{8}'),
						'f' => out.push('\u{c}'),
						'"' | '\\' | '/' => out.push(escape),
						'u' => {
							let first = self.unit()?;
							let code = if (0xd800..0xdc00).contains(&first) && self.take("\\u") {
								let second = self.unit()?;
								0x10000 + ((first - 0xd800) << 10) + (second.wrapping_sub(0xdc00) & 0x3ff)
							} else {
								first
							};
							out.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
						},
						_ => return Err(self.error("Invalid \\escape")),
					}
				},
				c if c < ' ' => return Err(self.error("Invalid control character at")),
				c => out.push(c),
			}
		}
	}

	fn unit(&mut self) -> R<u32> {
		let code = self
			.text
			.get(self.at..self.at + 4)
			.and_then(|digits| u32::from_str_radix(digits, 16).ok())
			.ok_or_else(|| self.error("Invalid \\uXXXX escape"))?;
		self.at += 4;
		Ok(code)
	}
}

/// How JSON is written.
struct Style {
	indent:  Option<String>,
	comma:   String,
	colon:   String,
	sort:    bool,
	ascii:   bool,
	default: Option<Value>,
}

fn json_string(text: &str, ascii: bool, out: &mut String) {
	out.push('"');
	for c in text.chars() {
		match c {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
			c if ascii && !c.is_ascii() => {
				for unit in c.encode_utf16(&mut [0; 2]) {
					out.push_str(&format!("\\u{unit:04x}"));
				}
			},
			c => out.push(c),
		}
	}
	out.push('"');
}

fn write_json(
	vm: &mut Vm<'_>,
	value: &Value,
	style: &Style,
	depth: usize,
	out: &mut String,
) -> R<()> {
	vm.tick()?;
	Vm::room(out.len())?;
	if depth > 200 {
		return Err(raise("ValueError", "Circular reference detected"));
	}
	let line = |out: &mut String, depth: usize| {
		if let Some(indent) = &style.indent {
			out.push('\n');
			out.push_str(&indent.repeat(depth));
		}
	};
	match value.plain() {
		Value::None => out.push_str("null"),
		Value::Bool(b) => out.push_str(if b { "true" } else { "false" }),
		Value::Str(text) => json_string(&text, style.ascii, out),
		Value::Float(n) if !n.is_finite() => out.push_str(if n.is_nan() {
			"NaN"
		} else if n > 0.0 {
			"Infinity"
		} else {
			"-Infinity"
		}),
		plain @ (Value::Int(_) | Value::Big(_) | Value::Float(_)) => out.push_str(&vm.repr(&plain)?),
		plain @ (Value::List(_) | Value::Tuple(_)) => {
			let items = vm.collect(&plain)?;
			if items.is_empty() {
				out.push_str("[]");
				return Ok(());
			}
			out.push('[');
			for (at, item) in items.iter().enumerate() {
				if at > 0 {
					out.push_str(&style.comma);
				}
				line(out, depth + 1);
				write_json(vm, item, style, depth + 1, out)?;
			}
			line(out, depth);
			out.push(']');
		},
		plain @ Value::Dict(_) => {
			let mut pairs = Vec::new();
			for (key, value) in vm.pairs(&plain)? {
				let key = match &key {
					Value::Str(key) => key.to_string(),
					Value::None => String::from("null"),
					Value::Bool(b) => b.to_string(),
					Value::Int(_) | Value::Float(_) | Value::Big(_) => vm.repr(&key)?,
					_ => {
						return Err(type_error(format!(
							"keys must be str, int, float, bool or None, not {}",
							types::name_of(&key)
						)));
					},
				};
				pairs.push((key, value));
			}
			if pairs.is_empty() {
				out.push_str("{}");
				return Ok(());
			}
			if style.sort {
				pairs.sort_by(|a, b| a.0.cmp(&b.0));
			}
			out.push('{');
			for (at, (key, value)) in pairs.iter().enumerate() {
				if at > 0 {
					out.push_str(&style.comma);
				}
				line(out, depth + 1);
				json_string(key, style.ascii, out);
				out.push_str(&style.colon);
				write_json(vm, value, style, depth + 1, out)?;
			}
			line(out, depth);
			out.push('}');
		},
		_ => {
			let Some(default) = &style.default else {
				return Err(type_error(format!(
					"Object of type {} is not JSON serializable",
					types::name_of(value)
				)));
			};
			let value = vm.call_with(default, vec![value.clone()])?;
			write_json(vm, &value, style, depth + 1, out)?;
		},
	}
	Ok(())
}

const JSON: &[Native] = natives! {
	"_loads" => |vm, a| {
		let [source] = a.exactly()?;
		let source = match &source {
			Value::Str(text) => text.to_string(),
			Value::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
			other => {
				return Err(type_error(format!(
					"the JSON object must be str, bytes or bytearray, not {}",
					types::name_of(other)
				)));
			},
		};
		let mut reader = Reader { vm, text: &source, at: 0, depth: 0 };
		let value = reader.value()?;
		reader.space();
		if reader.at < source.len() {
			return Err(reader.error("Extra data"));
		}
		Ok(value)
	},
	"dumps" => |vm, mut a| {
		let value = a.this()?;
		let [indent, separators, sort, ascii, default] =
			a.bind(["indent", "separators", "sort_keys", "ensure_ascii", "default"], 0)?;
		let indent = match indent {
			None | Some(Value::None) => None,
			Some(Value::Str(indent)) => Some(indent.to_string()),
			Some(count) => Some(" ".repeat(int(vm, &count)?.clamp(0, 100) as usize)),
		};
		let (mut comma, mut colon) =
			(String::from(if indent.is_some() { "," } else { ", " }), String::from(": "));
		if let Some(separators) = separators.filter(|separators| !separators.is_none())
			&& let [first, second] = vm.collect(&separators)?.as_slice()
		{
			(comma, colon) = (text(first)?.to_string(), text(second)?.to_string());
		}
		let style = Style {
			indent,
			comma,
			colon,
			sort: match sort {
				Some(sort) => vm.truth(&sort)?,
				None => false,
			},
			ascii: match ascii {
				Some(ascii) => vm.truth(&ascii)?,
				None => true,
			},
			default: default.filter(|default| !default.is_none()),
		};
		let mut out = String::new();
		write_json(vm, &value, &style, 0, &mut out)?;
		Ok(Value::from(out))
	},
};
