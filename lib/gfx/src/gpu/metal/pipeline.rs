//! Shaders, layouts and render pipelines: WGSL translated to MSL with the
//! slots a layout assigns, or that MSL kept from an earlier launch
//! ([`translation`]), compiled by the device's Metal compiler.
//!
//! Each function compiles once however many pipelines ask for it: the
//! first asker translates it and hands it to Metal's compiler without
//! waiting, and every asker waits only once it needs the function. So on
//! a shader cache miss a pipeline's two functions compile at once, and so
//! do a batch's ([`Pipeline::prefetch`]).

use std::{
	borrow::Cow,
	collections::{BTreeMap, hash_map},
	fmt,
	path::Path,
	sync::{Arc, OnceLock},
};

use block2::RcBlock;
use naga::{
	ShaderStage,
	back::msl::{self, BindSamplerTarget, BindTarget, EntryPointResources},
	proc::{BoundsCheckPolicies, BoundsCheckPolicy},
};
use objc2::{
	available,
	rc::{Retained, autoreleasepool},
	runtime::ProtocolObject,
};
use objc2_foundation::{NSError, NSProcessInfo, NSString, ns_string};
use objc2_metal::{
	MTLBlendFactor, MTLBlendOperation, MTLCompileOptions, MTLCullMode, MTLDepthStencilState,
	MTLDevice, MTLFunction, MTLLanguageVersion, MTLLibrary, MTLPixelFormat, MTLPrimitiveType,
	MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLVertexDescriptor, MTLVertexFormat,
	MTLVertexStepFunction,
};
use parking_lot::{Condvar, Mutex};
use smallvec::SmallVec;
use stencil_hash::HashMap;

use super::{
	Metal,
	device::{Shared, texel},
	translation::{self, Translated},
};
use crate::gpu::{
	cache,
	kept::KeptWgsl,
	types::{
		Compare, Cull, DepthState, Entry, EntryKind, Error, Factor, LayoutDesc, PipelineDesc, Step,
		Topology, VertexFormat, VertexLayout,
	},
};

/// Buffers of a stage's argument table: bound buffers take its first
/// slots, vertex buffers its last.
pub(super) const MAX_BUFFERS: u8 = 31;
/// Textures of a stage's argument table (every Metal GPU has 31).
const MAX_TEXTURES: u8 = 31;
/// Samplers of a stage's argument table.
const MAX_SAMPLERS: u8 = 16;

/// The index of the vertex stage in per-stage arrays.
pub(super) const VERTEX: usize = 0;
/// The index of the fragment stage in per-stage arrays.
pub(super) const FRAGMENT: usize = 1;

/// The argument table slot of vertex buffer `slot`.
pub(super) const fn vertex_slot(slot: u32) -> usize {
	MAX_BUFFERS as usize - 1 - slot as usize
}

/// The argument table an entry is bound in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Table {
	Buffer,
	Texture,
	Sampler,
}

/// Where a layout entry is bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Placed {
	/// The WGSL binding number.
	pub(super) binding: u32,
	pub(super) table:   Table,
	/// A uniform block bound with a per-bind offset.
	pub(super) dynamic: bool,
	/// Its slot in the vertex and the fragment stage's table, where the
	/// stage reads it.
	pub(super) at:      [Option<u8>; 2],
}

/// The slots of a layout's entries in each stage's argument tables.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Slots {
	/// Per group, its entries' slots, in their order.
	pub(super) groups:  Vec<Box<[Placed]>>,
	/// Per stage, the slot of the buffer holding the sizes of the
	/// runtime-sized arrays it reads, where it reads storage arrays.
	pub(super) sizes:   [Option<u8>; 2],
	/// Per stage, the buffer slots taken (sizes included).
	pub(super) buffers: [u8; 2],
	/// Hash of the structural fields, computed once for shader cache lookups.
	fingerprint:        u64,
}

impl Slots {
	/// Slots for `groups`, numbered in each stage and table from 0, group
	/// after group, then the sizes buffer.
	fn place(groups: &[&[Entry]]) -> Result<Self, String> {
		let mut next = [[0u8; 3]; 2];
		let mut storage = [false; 2];
		let mut placed = Vec::with_capacity(groups.len());
		for entries in groups {
			let mut group = Vec::with_capacity(entries.len());
			for entry in *entries {
				let (table, dynamic) = match entry.kind {
					EntryKind::Uniform { dynamic, .. } => (Table::Buffer, dynamic),
					EntryKind::Storage => (Table::Buffer, false),
					EntryKind::Texture { .. } => (Table::Texture, false),
					EntryKind::Sampler => (Table::Sampler, false),
				};
				let reads = [entry.stages.vertex(), entry.stages.fragment()];
				let mut at = [None; 2];
				for stage in [VERTEX, FRAGMENT] {
					if reads[stage] {
						at[stage] = Some(next[stage][table as usize]);
						next[stage][table as usize] += 1;
						storage[stage] |= entry.kind == EntryKind::Storage;
					}
				}
				group.push(Placed { binding: entry.binding, table, dynamic, at });
			}
			placed.push(group.into_boxed_slice());
		}
		let mut sizes = [None; 2];
		for stage in [VERTEX, FRAGMENT] {
			if storage[stage] {
				sizes[stage] = Some(next[stage][Table::Buffer as usize]);
				next[stage][Table::Buffer as usize] += 1;
			}
			let [buffers, textures, samplers] = next[stage];
			if buffers > MAX_BUFFERS || textures > MAX_TEXTURES || samplers > MAX_SAMPLERS {
				return Err(format!(
					"{buffers} buffers, {textures} textures and {samplers} samplers in a stage, past \
					 Metal's {MAX_BUFFERS}, {MAX_TEXTURES} and {MAX_SAMPLERS}"
				));
			}
		}
		let buffers = [next[VERTEX][0], next[FRAGMENT][0]];
		let fingerprint = stencil_hash::hash((&placed, sizes, buffers));
		Ok(Self { groups: placed, sizes, buffers, fingerprint })
	}

	/// The resources of `stage` as naga's MSL writer binds them.
	fn resources(&self, stage: usize) -> EntryPointResources {
		let mut resources = BTreeMap::new();
		for (group, entries) in self.groups.iter().enumerate() {
			for placed in &**entries {
				let Some(slot) = placed.at[stage] else {
					continue;
				};
				let mut target = BindTarget::default();
				match placed.table {
					Table::Buffer => target.buffer = Some(slot),
					Table::Texture => target.texture = Some(slot),
					Table::Sampler => target.sampler = Some(BindSamplerTarget::Resource(slot)),
				}
				let binding = naga::ResourceBinding { group: group as u32, binding: placed.binding };
				resources.insert(binding, target);
			}
		}
		EntryPointResources { resources, immediates_buffer: None, sizes_buffer: self.sizes[stage] }
	}

	/// The group and entry index of each runtime-sized array `module`
	/// reads, in the order of its sizes buffer (its global variables').
	fn sized(&self, stage: usize, module: &naga::Module) -> Result<Option<SizedArrays>, Error> {
		let entries = module
			.global_variables
			.iter()
			.filter(|(_, var)| {
				module.types[var.ty]
					.inner
					.needs_host_buffer_byte_size(&module.types)
			})
			.map(|(_, var)| {
				let binding = var.binding.as_ref()?;
				let group = self.groups.get(binding.group as usize)?;
				let entry = group
					.iter()
					.position(|placed| placed.binding == binding.binding)?;
				Some((binding.group as u8, entry as u8))
			})
			.collect::<Option<SmallVec<[(u8, u8); MAX_BUFFERS as usize]>>>()
			.ok_or_else(|| {
				Error::Gpu(
					stencil_i18n::tr!("error.a_runtime_sized_array_outside_the_layout").into_owned(),
				)
			})?;
		Ok(self.sizes[stage]
			.filter(|_| !entries.is_empty())
			.map(|slot| SizedArrays { slot, entries: entries.as_slice().into() }))
	}
}

/// A binding layout. Cloning shares it.
#[derive(Clone, Debug)]
pub struct Layout(Arc<Slots>);

impl Layout {
	/// The layout of `desc`.
	pub(super) fn new(desc: &LayoutDesc<'_>) -> Result<Self, Error> {
		Slots::place(desc.groups)
			.map(|slots| Self(Arc::new(slots)))
			.map_err(|error| {
				Error::Gpu(stencil_i18n::tr!("error.layout", detail = desc.label, error = error))
			})
	}
}

/// A stage's function, and the group and entry of each runtime-sized array
/// it reads, in the order of its sizes buffer.
type Compiled = (Retained<ProtocolObject<dyn MTLFunction>>, Option<SizedArrays>);
type ConstantKey = (Box<str>, u64);

/// One compile of a function, which every caller asking for it while it
/// runs shares: a failed translation or Metal's completion handler settles
/// it, and callers wait for that only once they need the function.
#[derive(Default)]
struct Flight {
	/// The outcome, once settled.
	result:  OnceLock<Result<Compiled, Error>>,
	/// Held while checking for the outcome before sleeping, and while
	/// announcing it, so no waiter misses the wake.
	waiting: Mutex<()>,
	/// Wakes the callers waiting for the outcome.
	settled: Condvar,
}

impl Flight {
	/// Stores the outcome and wakes every caller waiting for it.
	fn settle(&self, result: Result<Compiled, Error>) {
		let first = self.result.set(result);
		debug_assert!(first.is_ok(), "a flight settles once");
		let _waiting = self.waiting.lock();
		self.settled.notify_all();
	}

	/// The outcome, waiting for it while the compile runs.
	fn wait(&self) -> Result<Compiled, Error> {
		if let Some(result) = self.result.get() {
			return result.clone();
		}
		let mut waiting = self.waiting.lock();
		loop {
			if let Some(result) = self.result.get() {
				return result.clone();
			}
			self.settled.wait(&mut waiting);
		}
	}
}

/// A borrowed specialization key. Like `Wgsl::stage`, use the last value for
/// each name. Strictly sorted inputs need no duplicate search.
#[derive(Clone, Copy)]
struct Constants<'a> {
	values: &'a [(&'a str, f64)],
	sorted: bool,
}

impl<'a> Constants<'a> {
	fn new(values: &'a [(&'a str, f64)]) -> Self {
		Self { values, sorted: values.windows(2).all(|pair| pair[0].0 < pair[1].0) }
	}

	fn effective(self) -> impl Iterator<Item = (&'a str, u64)> {
		self
			.values
			.iter()
			.enumerate()
			.filter_map(move |(i, &(name, value))| {
				(self.sorted || !self.values[i + 1..].iter().any(|&(later, _)| later == name))
					.then_some((name, value.to_bits()))
			})
	}

	fn fingerprint(self) -> u64 {
		// Only bucket selection; `matches` still compares the full names and
		// bits.
		self
			.effective()
			.fold(0, |hash, constant| hash ^ stencil_hash::hash(constant))
	}

	fn matches(self, cached: &[ConstantKey]) -> bool {
		if self.sorted {
			return self
				.effective()
				.eq(cached.iter().map(|(name, bits)| (name.as_ref(), *bits)));
		}
		self.effective().try_fold(0, |count, (name, bits)| {
			let index = cached
				.binary_search_by(|(key, _)| key.as_ref().cmp(name))
				.ok()?;
			(cached[index].1 == bits).then_some(count + 1)
		}) == Some(cached.len())
	}

	fn owned(self) -> Box<[ConstantKey]> {
		let mut values: Box<[_]> = self
			.effective()
			.map(|(name, bits)| (Box::<str>::from(name), bits))
			.collect();
		if !self.sorted {
			values.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
		}
		values
	}
}

/// A function's device registry ID, MSL version, stage and content hash.
type Key = (u64, MTLLanguageVersion, ShaderStage, u64);

/// Indexed by [`Key`]. Lookups check equality inside the bucket without
/// allocating an owned key. Holds compiled and compiling functions; a
/// failed compile leaves before it settles, so later calls retry it.
type Functions = HashMap<Key, SmallVec<[Cached; 1]>>;

struct Cached {
	entry:     Box<str>,
	slots:     Arc<Slots>,
	constants: Box<[ConstantKey]>,
	flight:    Arc<Flight>,
}

/// A WGSL module and its compiled Metal specializations. Cloning shares them.
#[derive(Clone)]
pub struct Shader(Arc<Module>);

struct Module {
	label:     Box<str>,
	wgsl:      KeptWgsl,
	functions: Mutex<Functions>,
}

impl fmt::Debug for Shader {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_tuple("Shader").field(&self.0.label).finish()
	}
}

impl Shader {
	/// A module from WGSL source, translated per pipeline. It is parsed and
	/// validated now, unless the shader cache knows it valid.
	pub(super) fn new(label: &str, wgsl: &str) -> Result<Self, Error> {
		Self::new_in(label, wgsl, cache::dir().map(Cow::Borrowed))
	}

	/// [`Self::new`] keeping its translations in `dir`.
	fn new_in(label: &str, wgsl: &str, dir: Option<Cow<'static, Path>>) -> Result<Self, Error> {
		let wgsl = KeptWgsl::new(label, wgsl, dir)?;
		Ok(Self(Arc::new(Module { label: label.into(), wgsl, functions: Mutex::default() })))
	}

	/// The compile of the function of `entry` for `stage` with `constants`,
	/// its resources at the slots of `slots`, started now unless it is
	/// compiled or in flight. Its flight gives the function and the
	/// runtime-sized arrays it reads.
	fn start(
		&self,
		raw: &ProtocolObject<dyn MTLDevice>,
		version: MTLLanguageVersion,
		stage: ShaderStage,
		entry: &str,
		constants: &[(&str, f64)],
		slots: &Arc<Slots>,
	) -> Arc<Flight> {
		let constants = Constants::new(constants);
		let fingerprint = stencil_hash::hash((entry, slots.fingerprint, constants.fingerprint()));
		let key = (raw.registryID(), version, stage, fingerprint);
		let flight = {
			let mut functions = self.0.functions.lock();
			let bucket = functions.entry(key).or_default();
			if let Some(cached) = bucket.iter().find(|cached| {
				cached.entry.as_ref() == entry
					&& (Arc::ptr_eq(&cached.slots, slots) || cached.slots.as_ref() == slots.as_ref())
					&& constants.matches(&cached.constants)
			}) {
				return Arc::clone(&cached.flight);
			}
			let flight = Arc::new(Flight::default());
			bucket.push(Cached {
				entry:     entry.into(),
				slots:     Arc::clone(slots),
				constants: constants.owned(),
				flight:    Arc::clone(&flight),
			});
			flight
		};
		if let Err(error) = self.compile(raw, key, entry, constants.values, slots, &flight) {
			self.fail(key, &flight, error);
		}
		flight
	}

	/// Settles `flight` with `error` once it left the cache: its waiters see
	/// this attempt's diagnostic, and later calls compile it again.
	fn fail(&self, key: Key, flight: &Arc<Flight>, error: Error) {
		if let hash_map::Entry::Occupied(mut bucket) = self.0.functions.lock().entry(key) {
			bucket
				.get_mut()
				.retain(|cached| !Arc::ptr_eq(&cached.flight, flight));
			if bucket.get().is_empty() {
				bucket.remove();
			}
		}
		flight.settle(Err(error));
	}

	/// `entry` of `stage` in MSL, written with `options`, its resources at
	/// the slots of `slots`.
	fn translate(
		&self,
		stage: ShaderStage,
		entry: &str,
		constants: &[(&str, f64)],
		slots: &Slots,
		options: &msl::Options,
	) -> Result<Translated, Error> {
		let label = &self.0.label;
		let (module, info) = self.0.wgsl.get()?.stage(stage, entry, constants)?;
		let pipeline_options = msl::PipelineOptions {
			entry_point: Some((stage, entry.to_owned())),
			..msl::PipelineOptions::default()
		};
		let (source, translated) = msl::write_string(&module, &info, options, &pipeline_options)
			.map_err(|error| {
				Error::Gpu(stencil_i18n::tr!(
					"error.shader_to_msl",
					label = label.as_ref(),
					entry = entry,
					error = error.to_string(),
				))
			})?;
		let name = translated
			.entry_point_names
			.into_iter()
			.next()
			.and_then(Result::ok)
			.ok_or_else(|| {
				Error::Gpu(stencil_i18n::tr!(
					"error.shader_was_not_written",
					label = label.as_ref(),
					entry = entry
				))
			})?;
		let sized = slots.sized(table_stage(stage), &module)?;
		Ok(Translated { name, source, sized })
	}

	/// Takes a miss of the functions made so far from the shader cache, else
	/// translates it, outside the functions' lock, and hands its MSL to
	/// Metal's compiler, whose completion handler settles `flight`; the
	/// translation's error otherwise.
	fn compile(
		&self,
		raw: &ProtocolObject<dyn MTLDevice>,
		key: Key,
		entry: &str,
		constants: &[(&str, f64)],
		slots: &Slots,
		flight: &Arc<Flight>,
	) -> Result<(), Error> {
		let (_, version, stage, _) = key;
		let options = options(version, entry, slots.resources(table_stage(stage)));
		let digest = self.0.wgsl.digest();
		let kept = self
			.0
			.wgsl
			.dir()
			.map(|dir| (dir, translation::key(digest, stage, entry, constants, slots, &options)));
		let translated =
			if let Some(translated) = kept.and_then(|(dir, key)| translation::load(key, dir)) {
				translated
			} else {
				let translated = self.translate(stage, entry, constants, slots, &options)?;
				if let Some((dir, key)) = kept {
					translation::store(key, dir, &translated);
				}
				translated
			};
		let Translated { name, source, sized } = translated;
		let compile = MTLCompileOptions::new();
		compile.setLanguageVersion(version);
		if available!(macos = 11.0, ios = 13.0) {
			compile.setPreserveInvariance(true);
		}
		let msl = NSString::from_str(&source);
		let compiling = Compiling {
			shader: self.clone(),
			key,
			flight: Arc::clone(flight),
			entry: entry.into(),
			name,
			source,
			sized,
		};
		let handler =
			RcBlock::new(move |library: *mut ProtocolObject<dyn MTLLibrary>, error: *mut NSError| {
				// SAFETY: Metal passes the new library, else the error, each
				// alive for the call.
				let (library, error) = unsafe { (library.as_ref(), error.as_ref()) };
				autoreleasepool(|_| compiling.finish(library, error));
			});
		// SAFETY: `handler` is a valid block. Metal copies it (retaining it
		// and what it holds, past the device's last handle) and calls it
		// once, on a thread of its own: what it holds crosses threads
		// (`Compiling` is `Send + Sync`).
		unsafe {
			raw.newLibraryWithSource_options_completionHandler(
				&msl,
				Some(&compile),
				RcBlock::as_ptr(&handler),
			);
		}
		Ok(())
	}
}

/// What Metal's completion handler needs to settle a function's flight.
struct Compiling {
	shader: Shader,
	key:    Key,
	flight: Arc<Flight>,
	entry:  Box<str>,
	/// The name MSL gives the entry point.
	name:   String,
	/// The MSL, logged when Metal rejects it.
	source: String,
	sized:  Option<SizedArrays>,
}

/// The completion handler holding a [`Compiling`] runs on Metal's threads.
const _: () = {
	const fn crosses_threads<T: Send + Sync>() {}
	crosses_threads::<Compiling>();
};

impl Compiling {
	/// Settles the flight with the entry point's function from `library`,
	/// else with Metal's `error`.
	fn finish(&self, library: Option<&ProtocolObject<dyn MTLLibrary>>, error: Option<&NSError>) {
		let label = &self.shader.0.label;
		let entry = &*self.entry;
		let function = if let Some(library) = library {
			library
				.newFunctionWithName(&NSString::from_str(&self.name))
				.ok_or_else(|| {
					Error::Gpu(stencil_i18n::tr!(
						"error.shader_no_function",
						label = label.to_string(),
						name = self.name.clone()
					))
				})
		} else {
			let source = &self.source;
			tracing::debug!(shader = %label, entry, %source, "MSL Metal rejected");
			Err(Error::Gpu(stencil_i18n::tr!(
				"error.shader_2",
				label = label.to_string(),
				entry = entry.to_string(),
				detail_3 = error.map_or_default(|error| error.localizedDescription().to_string())
			)))
		};
		match function {
			Ok(function) => self.flight.settle(Ok((function, self.sized.clone()))),
			Err(error) => self.shader.fail(self.key, &self.flight, error),
		}
	}
}

/// The index of `stage` in per-stage arrays.
fn table_stage(stage: ShaderStage) -> usize {
	if stage == ShaderStage::Vertex {
		VERTEX
	} else {
		FRAGMENT
	}
}

/// The MSL writer's options for `entry` with `resources`, as wgpu-hal set
/// them: out-of-range indices read the last element (`Restrict`), loops
/// are bounded, integer division is checked.
fn options(
	version: MTLLanguageVersion,
	entry: &str,
	resources: EntryPointResources,
) -> msl::Options {
	let restrict = BoundsCheckPolicy::Restrict;
	msl::Options {
		lang_version: ((version.0 >> 16) as u8, (version.0 & 0xffff) as u8),
		per_entry_point_map: BTreeMap::from([(entry.to_owned(), resources)]),
		inline_samplers: Vec::new(),
		spirv_cross_compatibility: false,
		fake_missing_bindings: false,
		bounds_check_policies: BoundsCheckPolicies {
			index:         restrict,
			buffer:        restrict,
			image_load:    restrict,
			binding_array: BoundsCheckPolicy::Unchecked,
		},
		zero_initialize_workgroup_memory: true,
		force_loop_bounding: true,
		task_dispatch_limits: None,
		mesh_shader_primitive_indices_clamp: true,
		emit_int_div_checks: true,
		ray_query_initialization_tracking: true,
	}
}

/// Bumped when the cached MSL probe layout or probing semantics change.
const MSL_CACHE_FORMAT: u32 = 1;

/// Supported MSL versions ordered from newest to oldest.
const MSL_VERSIONS: [MTLLanguageVersion; 8] = [
	MTLLanguageVersion::Version4_0,
	MTLLanguageVersion::Version3_2,
	MTLLanguageVersion::Version3_1,
	MTLLanguageVersion::Version3_0,
	MTLLanguageVersion::Version2_4,
	MTLLanguageVersion::Version2_3,
	MTLLanguageVersion::Version2_2,
	MTLLanguageVersion::Version2_1,
];

/// In-process cache of the probed MSL version for the first GPU seen
/// (`(device.registryID(), version, from_cache)`).
static PROBED_MSL: Mutex<Option<(u64, MTLLanguageVersion, bool)>> = Mutex::new(None);

/// Newest MSL version the running OS advertises.
fn msl_ceiling() -> MTLLanguageVersion {
	use MTLLanguageVersion as V;
	if available!(macos = 26.0, ios = 26.0) {
		V::Version4_0
	} else if available!(macos = 15.0, ios = 18.0) {
		V::Version3_2
	} else if available!(macos = 14.0, ios = 17.0) {
		V::Version3_1
	} else if available!(macos = 13.0, ios = 16.0) {
		V::Version3_0
	} else if available!(macos = 12.0, ios = 15.0) {
		V::Version2_4
	} else if available!(macos = 11.0, ios = 14.0) {
		V::Version2_3
	} else if available!(macos = 10.15, ios = 13.0) {
		V::Version2_2
	} else {
		V::Version2_1
	}
}

/// Disk cache key for the MSL compiler probe, keyed by OS version/build,
/// GPU device name and the OS ceiling version (matching `metal/archive.rs`,
/// unlike boot-volatile `MTLDevice.registryID()`).
fn msl_cache_key(os: &str, device_name: &str, ceiling: MTLLanguageVersion) -> cache::Key {
	let ceiling_bits = u64::try_from(ceiling.0).unwrap_or(0);
	cache::Key::new("msl", &(os, device_name, ceiling_bits, MSL_CACHE_FORMAT))
}

/// Loads a cached MSL probe result from `dir`, rejecting corrupt, unknown or
/// out-of-ceiling entries.
fn load_cached_msl(
	dir: &Path,
	key: cache::Key,
	ceiling: MTLLanguageVersion,
) -> Option<MTLLanguageVersion> {
	let bytes = key.load(dir)?;
	let raw = u64::from_le_bytes(bytes.as_slice().try_into().ok()?);
	let version = MTLLanguageVersion(usize::try_from(raw).ok()?);
	(version <= ceiling && MSL_VERSIONS.contains(&version)).then_some(version)
}

/// Stores a probed MSL version atomically in `dir`.
fn store_cached_msl(dir: &Path, key: cache::Key, version: MTLLanguageVersion) {
	if let Ok(raw) = u64::try_from(version.0) {
		key.store(dir, &raw.to_le_bytes());
	}
}

/// Resolves the newest accepted MSL version using the disk cache in `dir`
/// before falling back to `probe`. Returns `(version, from_cache, verified)`
/// where `verified` is `false` only when `probe` failed to compile any version.
fn newest_msl_in(
	dir: Option<&Path>,
	os: &str,
	device_name: &str,
	ceiling: MTLLanguageVersion,
	probe: impl FnOnce() -> Option<MTLLanguageVersion>,
) -> (MTLLanguageVersion, bool, bool) {
	let key = dir.map(|_| msl_cache_key(os, device_name, ceiling));
	if let (Some(dir), Some(key)) = (dir, key)
		&& let Some(version) = load_cached_msl(dir, key, ceiling)
	{
		return (version, true, true);
	}
	let Some(version) = probe() else {
		return (ceiling, false, false);
	};
	if let (Some(dir), Some(key)) = (dir, key) {
		store_cached_msl(dir, key, version);
	}
	(version, false, true)
}

/// Bypasses the disk cache in `dir`, re-runs `probe`, and overwrites (or
/// removes on total probe failure) the cached entry.
fn reprobe_msl_in(
	dir: Option<&Path>,
	os: &str,
	device_name: &str,
	ceiling: MTLLanguageVersion,
	probe: impl FnOnce() -> Option<MTLLanguageVersion>,
) -> (MTLLanguageVersion, bool) {
	let key = dir.map(|_| msl_cache_key(os, device_name, ceiling));
	if let Some(version) = probe() {
		if let (Some(dir), Some(key)) = (dir, key) {
			store_cached_msl(dir, key, version);
		}
		(version, true)
	} else {
		if let (Some(dir), Some(key)) = (dir, key) {
			let _ = std::fs::remove_file(key.path(dir));
		}
		(ceiling, false)
	}
}

/// Probes `raw`'s live Metal compiler from `ceiling` downward for the newest
/// accepted MSL version.
fn probe_live_msl(
	raw: &ProtocolObject<dyn MTLDevice>,
	device_name: &str,
	ceiling: MTLLanguageVersion,
) -> Option<MTLLanguageVersion> {
	let options = MTLCompileOptions::new();
	let probe = ns_string!("kernel void probe() {}");
	let accepted = MSL_VERSIONS
		.into_iter()
		.filter(|&version| version <= ceiling)
		.find(|&version| {
			options.setLanguageVersion(version);
			raw.newLibraryWithSource_options_error(probe, Some(&options))
				.is_ok()
		});
	if let Some(version) = accepted
		&& version != ceiling
	{
		tracing::warn!(
			device = %device_name,
			rejected = ?(ceiling.0 >> 16, ceiling.0 & 0xffff),
			using = ?(version.0 >> 16, version.0 & 0xffff),
			"the Metal compiler rejects the system's newest MSL"
		);
	}
	accepted
}

/// The newest MSL version `raw`'s compiler accepts, found by compiling an
/// empty kernel with each from the OS's newest down: patched Macs pair a
/// new macOS with an older GPU driver whose compiler rejects the OS's
/// newest ("invalid value 'metal3.2'"), which failed every pipeline. The OS's
/// newest when none compiles, so pipelines report the compiler's own error.
///
/// Cached in-process (`PROBED_MSL`, keyed by `registryID()`) and atomically on
/// disk in the shared GPU cache directory keyed by `(os_version,
/// device.name())` (stable across reboots, matching `metal/archive.rs`).
/// Returns `(version, from_cache)`; if a disk-cached version is later rejected
/// by a replaced driver/compiler, [`reprobe_msl`] invalidates it and re-probes
/// live once.
pub(super) fn newest_msl(raw: &ProtocolObject<dyn MTLDevice>) -> (MTLLanguageVersion, bool) {
	let registry_id = raw.registryID();
	if let Some((cached_id, version, from_cache)) = *PROBED_MSL.lock()
		&& cached_id == registry_id
	{
		return (version, from_cache);
	}
	let ceiling = msl_ceiling();
	let os = NSProcessInfo::processInfo()
		.operatingSystemVersionString()
		.to_string();
	let device_name = raw.name().to_string();
	let (version, from_cache, verified) =
		newest_msl_in(cache::dir(), &os, &device_name, ceiling, || {
			probe_live_msl(raw, &device_name, ceiling)
		});
	if verified {
		*PROBED_MSL.lock() = Some((registry_id, version, from_cache));
	}
	(version, from_cache)
}

/// Re-probes `raw`'s live compiler after a disk-cached MSL version was
/// rejected, replacing the disk and in-process cache entries.
pub(super) fn reprobe_msl(raw: &ProtocolObject<dyn MTLDevice>) -> MTLLanguageVersion {
	let registry_id = raw.registryID();
	let ceiling = msl_ceiling();
	let os = NSProcessInfo::processInfo()
		.operatingSystemVersionString()
		.to_string();
	let device_name = raw.name().to_string();
	let (version, verified) = reprobe_msl_in(cache::dir(), &os, &device_name, ceiling, || {
		probe_live_msl(raw, &device_name, ceiling)
	});
	if verified {
		*PROBED_MSL.lock() = Some((registry_id, version, false));
	} else {
		*PROBED_MSL.lock() = None;
	}
	version
}

/// A render pipeline and the draw state that comes with it. Cloning
/// shares it.
#[derive(Clone)]
pub struct Pipeline(Arc<Piped>);

/// The slot and the ordered group/entry indices of the runtime-sized arrays
/// read by one stage.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct SizedArrays {
	/// The buffer argument that holds the byte lengths.
	pub(super) slot:    u8,
	/// Each array's group and entry index, in shader order.
	pub(super) entries: Arc<[(u8, u8)]>,
}

impl SizedArrays {
	/// The groups whose bindings supply the sizes bytes.
	pub(super) fn groups(stages: &[Option<Self>; 2]) -> u8 {
		stages
			.iter()
			.flatten()
			.flat_map(|arrays| arrays.entries.iter())
			.fold(0, |groups, &(group, _)| groups | (1 << group))
	}
}

/// What a pipeline sets on the encoder.
pub(super) struct Piped {
	pub(super) state:        Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
	pub(super) slots:        Arc<Slots>,
	pub(super) primitive:    MTLPrimitiveType,
	pub(super) cull:         MTLCullMode,
	pub(super) depth:        Option<Retained<ProtocolObject<dyn MTLDepthStencilState>>>,
	/// Where each stage reads its runtime-sized array lengths, if any.
	pub(super) sized:        [Option<SizedArrays>; 2],
	/// A bit per group referenced by either stage's sizes buffer.
	pub(super) sized_groups: u8,
}

impl fmt::Debug for Pipeline {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Pipeline")
			.field("primitive", &self.0.primitive)
			.field("slots", &self.0.slots)
			.finish_non_exhaustive()
	}
}

/// Whether the vertex stage's argument table holds `desc`'s vertex buffers
/// after the buffers its layout binds.
fn fits_buffers(desc: &PipelineDesc<'_, Metal>) -> bool {
	usize::from(desc.layout.0.buffers[VERTEX]) + desc.buffers.len() <= usize::from(MAX_BUFFERS)
}

/// The index of `depth`'s state in [`Shared::depth_states`].
pub(super) const fn depth_index(depth: DepthState) -> usize {
	(matches!(depth.compare, Compare::Always) as usize) * 2 + depth.write as usize
}

const fn factor(factor: Factor) -> MTLBlendFactor {
	match factor {
		Factor::Zero => MTLBlendFactor::Zero,
		Factor::One => MTLBlendFactor::One,
		Factor::SrcAlpha => MTLBlendFactor::SourceAlpha,
		Factor::OneMinusSrcAlpha => MTLBlendFactor::OneMinusSourceAlpha,
		Factor::Dst => MTLBlendFactor::DestinationColor,
		Factor::OneMinusDst => MTLBlendFactor::OneMinusDestinationColor,
		Factor::OneMinusSrc => MTLBlendFactor::OneMinusSourceColor,
		Factor::OneMinusDstAlpha => MTLBlendFactor::OneMinusDestinationAlpha,
	}
}

/// The vertex descriptor of `buffers`: slot `n` at the argument table's
/// slot `vertex_slot(n)` ([`vertex_slot`]).
fn vertex_descriptor(buffers: &[VertexLayout<'_>]) -> Retained<MTLVertexDescriptor> {
	let desc = MTLVertexDescriptor::new();
	let (layouts, attributes) = (desc.layouts(), desc.attributes());
	for (slot, buffer) in buffers.iter().enumerate() {
		let index = vertex_slot(slot as u32);
		// SAFETY: `index` is below 31, the table's size; strides and offsets
		// are the pipeline's, which the front keeps within the vertex.
		unsafe {
			let layout = layouts.objectAtIndexedSubscript(index);
			layout.setStride(buffer.stride as usize);
			layout.setStepFunction(match buffer.step {
				Step::Vertex => MTLVertexStepFunction::PerVertex,
				Step::Instance => MTLVertexStepFunction::PerInstance,
			});
			layout.setStepRate(1);
			for attribute in buffer.attributes {
				let raw = attributes.objectAtIndexedSubscript(attribute.location as usize);
				raw.setFormat(match attribute.format {
					VertexFormat::F32 => MTLVertexFormat::Float,
					VertexFormat::F32x2 => MTLVertexFormat::Float2,
					VertexFormat::F32x3 => MTLVertexFormat::Float3,
					VertexFormat::F32x4 => MTLVertexFormat::Float4,
					VertexFormat::Unorm8x4 => MTLVertexFormat::UChar4Normalized,
					VertexFormat::U32 => MTLVertexFormat::UInt,
					VertexFormat::I32x2 => MTLVertexFormat::Int2,
				});
				raw.setOffset(attribute.offset as usize);
				raw.setBufferIndex(index);
			}
		}
	}
	desc
}

impl Pipeline {
	/// Starts compiling the functions `desc`'s pipeline needs, unless they
	/// are compiled or in flight, without waiting for them: a batch has
	/// every compile in flight before any of its builds waits on one.
	pub(super) fn prefetch(shared: &Shared, desc: &PipelineDesc<'_, Metal>) {
		if !fits_buffers(desc) {
			return;
		}
		Self::start(shared, shared.msl(), desc);
	}

	/// The flights of `desc`'s vertex and fragment functions, both started.
	fn start(
		shared: &Shared,
		msl: MTLLanguageVersion,
		desc: &PipelineDesc<'_, Metal>,
	) -> [Arc<Flight>; 2] {
		let slots = &desc.layout.0;
		[
			desc
				.shader
				.start(&shared.raw, msl, ShaderStage::Vertex, desc.vertex, &[], slots),
			desc.shader.start(
				&shared.raw,
				msl,
				ShaderStage::Fragment,
				desc.fragment,
				desc.constants,
				slots,
			),
		]
	}

	/// The pipeline `desc` describes, compiled now.
	pub(super) fn new(shared: &Shared, desc: &PipelineDesc<'_, Metal>) -> Result<Self, Error> {
		let slots = &desc.layout.0;
		let fail = |error: String| {
			Error::Gpu(stencil_i18n::tr!(
				"error.pipeline",
				detail = desc.label.to_string(),
				error = error
			))
		};
		if !fits_buffers(desc) {
			return Err(fail("its bindings and vertex buffers pass 31 buffers".to_owned()));
		}
		// Both stages compile at once; the vertex stage's error comes first.
		// If a disk-cached MSL version is rejected (e.g. a root-patched Mac
		// replaced its compiler without changing the OS build string), re-probe
		// live once and retry with the accepted version.
		let (vertex, vertex_sized, fragment, fragment_sized) = loop {
			let attempted = shared.msl();
			let [vertex, fragment] = Self::start(shared, attempted, desc);
			let v = vertex.wait();
			let f = fragment.wait();
			match (v, f) {
				(Ok((vertex, vertex_sized)), Ok((fragment, fragment_sized))) => {
					break (vertex, vertex_sized, fragment, fragment_sized);
				},
				(Err(err), _) | (Ok(_), Err(err)) => {
					if shared.reprobe_msl(attempted) {
						continue;
					}
					return Err(err);
				},
			}
		};
		let raw = MTLRenderPipelineDescriptor::new();
		raw.setVertexFunction(Some(&vertex));
		raw.setFragmentFunction(Some(&fragment));
		if !desc.buffers.is_empty() {
			raw.setVertexDescriptor(Some(&vertex_descriptor(desc.buffers)));
		}
		// SAFETY: attachment 0 exists on every device.
		let color = unsafe { raw.colorAttachments().objectAtIndexedSubscript(0) };
		color.setPixelFormat(texel(desc.format));
		if let Some(blend) = desc.blend {
			color.setBlendingEnabled(true);
			color.setSourceRGBBlendFactor(factor(blend.color[0]));
			color.setDestinationRGBBlendFactor(factor(blend.color[1]));
			color.setRgbBlendOperation(MTLBlendOperation::Add);
			color.setSourceAlphaBlendFactor(factor(blend.alpha[0]));
			color.setDestinationAlphaBlendFactor(factor(blend.alpha[1]));
			color.setAlphaBlendOperation(MTLBlendOperation::Add);
		}
		raw.setRasterSampleCount(desc.samples as usize);
		raw.setAlphaToCoverageEnabled(desc.alpha_to_coverage);
		if desc.depth.is_some() {
			raw.setDepthAttachmentPixelFormat(MTLPixelFormat::Depth32Float);
		}
		if let Some(label) = super::label(desc.label) {
			raw.setLabel(Some(&label));
		}
		let state = match &shared.archive {
			Some(archive) => archive.build(&shared.raw, raw),
			None => shared.raw.newRenderPipelineStateWithDescriptor_error(&raw),
		}
		.map_err(|error| fail(error.localizedDescription().to_string()))?;
		let sized = [vertex_sized, fragment_sized];
		Ok(Self(Arc::new(Piped {
			state,
			slots: Arc::clone(slots),
			primitive: match desc.topology {
				Topology::Triangles => MTLPrimitiveType::Triangle,
				Topology::TriangleStrip => MTLPrimitiveType::TriangleStrip,
				Topology::Lines => MTLPrimitiveType::Line,
			},
			cull: match desc.cull {
				Cull::None => MTLCullMode::None,
				Cull::Front => MTLCullMode::Front,
				Cull::Back => MTLCullMode::Back,
			},
			depth: desc
				.depth
				.map(|depth| Retained::clone(&shared.depth_states[depth_index(depth)])),
			sized_groups: SizedArrays::groups(&sized),
			sized,
		})))
	}

	/// What it sets on the encoder.
	pub(super) fn piped(&self) -> &Piped {
		&self.0
	}

	/// Whether `other` is the same pipeline.
	pub(super) fn same(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, Barrier};

	use naga::ShaderStage;
	use objc2::rc::{Retained, autoreleasepool};
	use objc2_metal::{MTLCreateSystemDefaultDevice, MTLLanguageVersion};
	use stencil_thread::{Builder, Qos};

	use super::{
		Constants, FRAGMENT, MAX_BUFFERS, Placed, Shader, Slots, Table, VERTEX, newest_msl, options,
		translation, vertex_slot,
	};
	use crate::gpu::{
		kept,
		shader::Wgsl,
		types::{Entry, EntryKind, Error, Stages},
	};

	const fn entry(binding: u32, stages: Stages, kind: EntryKind) -> Entry {
		Entry { binding, stages, kind }
	}

	const UNIFORM: EntryKind = EntryKind::Uniform { size: 16, dynamic: true };
	const TEXTURE: EntryKind = EntryKind::Texture { array: false, filterable: true };

	#[test]
	fn specialization_keys_use_last_values_and_exact_bits() {
		let canonical = Constants::new(&[("a", -0.0), ("b", 1.0)]);
		let repeated = Constants::new(&[("a", 0.0), ("b", 1.0), ("a", -0.0)]);
		let owned = canonical.owned();
		assert_eq!(canonical.fingerprint(), repeated.fingerprint());
		assert!(repeated.matches(&owned));
		assert!(canonical.matches(&repeated.owned()));

		assert!(!Constants::new(&[("a", 0.0), ("b", 1.0)]).matches(&owned));
		assert!(!Constants::new(&[("b", 1.0), ("b", 1.0)]).matches(&owned));
		assert!(!Constants::new(&[("a", -0.0), ("b", 1.0), ("c", 1.0)]).matches(&owned));
	}

	#[test]
	fn simultaneous_specializations_share_the_metal_function_and_sizes() {
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let (version, _) = newest_msl(&raw);
			let shader = Shader::new(
				"test",
				"
				override BIAS: f32 = 0.0;
				override GAIN: f32 = 1.0;
				@group(0) @binding(4) var<storage, read> values: array<vec4f>;
				@fragment fn fs() -> @location(0) vec4f {
					return values[0u] * GAIN + vec4f(BIAS);
				}
				",
			)
			.unwrap();
			let entries = [entry(4, Stages::Fragment, EntryKind::Storage)];
			let slots = Arc::new(Slots::place(&[&entries]).unwrap());
			let equivalent_slots = Arc::new(Slots::place(&[&entries]).unwrap());

			for _ in 0..2 {
				let failed = shader
					.start(&raw, version, ShaderStage::Fragment, "missing", &[], &slots)
					.wait();
				assert_eq!(
					failed.err(),
					Some(Error::Gpu("shader has no Fragment entry point `missing`".to_owned()))
				);
				assert!(shader.0.functions.lock().is_empty());
			}

			let ready = Barrier::new(2);
			let (first, concurrent) = std::thread::scope(|scope| {
				let worker = Builder::new("metal-cache-test", Qos::User)
					.spawn_scoped(scope, || {
						autoreleasepool(|_| {
							ready.wait();
							shader
								.start(
									&raw,
									version,
									ShaderStage::Fragment,
									"fs",
									&[("GAIN", 1.0), ("BIAS", 0.0), ("GAIN", 2.0)],
									&equivalent_slots,
								)
								.wait()
						})
					})
					.unwrap();
				ready.wait();
				let first = shader
					.start(
						&raw,
						version,
						ShaderStage::Fragment,
						"fs",
						&[("BIAS", 0.0), ("GAIN", 2.0)],
						&slots,
					)
					.wait();
				(first.unwrap(), worker.join().unwrap().unwrap())
			});
			assert_eq!(Retained::as_ptr(&first.0), Retained::as_ptr(&concurrent.0));
			let sized = first.1.unwrap();
			assert_eq!(sized.slot, 1);
			assert_eq!(&*sized.entries, &[(0, 0)]);
			assert!(Arc::ptr_eq(&sized.entries, &concurrent.1.unwrap().entries));

			if version > MTLLanguageVersion::Version2_1 {
				let older = shader
					.start(
						&raw,
						MTLLanguageVersion::Version2_1,
						ShaderStage::Fragment,
						"fs",
						&[("BIAS", 0.0), ("GAIN", 2.0)],
						&slots,
					)
					.wait()
					.unwrap();
				assert!(!Arc::ptr_eq(&sized.entries, &older.1.unwrap().entries));
			}
		});
	}

	#[test]
	fn a_shader_the_cache_knows_builds_from_kept_msl_and_fails_as_before() {
		const SOURCE: &str = "
			override GAIN: f32 = 1.0;
			@group(0) @binding(4) var<storage, read> values: array<vec4f>;
			@group(0) @binding(5) var<storage, read> others: array<vec4f>;
			@fragment fn fs() -> @location(0) vec4f {
				return values[0u] * GAIN + others[0u];
			}
		";
		autoreleasepool(|_| {
			let raw = MTLCreateSystemDefaultDevice().expect("a Metal device");
			let (version, _) = newest_msl(&raw);
			// A folder of this test's own: the process's shader cache folder
			// stays unset.
			let temp = tempfile::tempdir().unwrap();
			let dir = temp.path().to_path_buf();
			let shader =
				|| Shader::new_in("test", SOURCE, Some(std::borrow::Cow::Owned(dir.clone()))).unwrap();
			let [four, five] =
				[4, 5].map(|binding| entry(binding, Stages::Fragment, EntryKind::Storage));
			let slots = Arc::new(Slots::place(&[&[four, five]]).unwrap());
			let swapped = Arc::new(Slots::place(&[&[five, four]]).unwrap());
			let gain: &[(&str, f64)] = &[("GAIN", 0.5)];
			let build = |shader: &Shader, entry: &str, constants, slots: &Arc<Slots>| {
				shader
					.start(&raw, version, ShaderStage::Fragment, entry, constants, slots)
					.wait()
					.map(|(_, sized)| sized.unwrap().entries.to_vec())
			};

			let first = shader();
			assert!(first.0.wgsl.parsed(), "an unknown source parses as the shader is made");
			assert_eq!(build(&first, "fs", gain, &slots).unwrap(), [(0, 0), (0, 1)]);
			// The entries are written in the background.
			let digest = first.0.wgsl.digest();
			let stage = translation::key(
				digest,
				ShaderStage::Fragment,
				"fs",
				gain,
				&slots,
				&options(version, "fs", slots.resources(FRAGMENT)),
			);
			let await_kept = || {
				let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
				while !(kept::validated(digest, &dir) && translation::load(stage, &dir).is_some()) {
					assert!(std::time::Instant::now() < deadline, "the mark and the MSL are kept");
					std::thread::sleep(std::time::Duration::from_millis(10));
				}
			};
			await_kept();

			let again = shader();
			assert!(!again.0.wgsl.parsed(), "a known source waits to parse");
			assert_eq!(build(&again, "fs", gain, &slots).unwrap(), [(0, 0), (0, 1)]);
			assert!(!again.0.wgsl.parsed(), "a kept stage builds without parsing");
			// What the cache lacks parses then: another layout, value or
			// entry point.
			assert_eq!(build(&again, "fs", gain, &swapped).unwrap(), [(0, 1), (0, 0)]);
			assert!(again.0.wgsl.parsed(), "another layout is another stage");
			let other = shader();
			build(&other, "fs", &[("GAIN", 2.0)], &slots).unwrap();
			assert!(other.0.wgsl.parsed(), "another value is another stage");
			assert_eq!(
				build(&shader(), "missing", &[], &slots),
				Err(Error::Gpu("shader has no Fragment entry point `missing`".to_owned()))
			);
			assert!(build(&shader(), "fs", &[("SINK", 1.0)], &slots).is_err());

			// A damaged entry is translated anew.
			let path = stage.path(&dir);
			let mut bytes = std::fs::read(&path).unwrap();
			*bytes.last_mut().unwrap() ^= 1;
			std::fs::write(&path, bytes).unwrap();
			let fresh = shader();
			assert_eq!(build(&fresh, "fs", gain, &slots).unwrap(), [(0, 0), (0, 1)]);
			assert!(fresh.0.wgsl.parsed(), "a damaged stage parses");
			await_kept();
		});
	}

	#[test]
	fn each_stage_numbers_its_own_tables_group_after_group() {
		let main = [
			entry(0, Stages::Both, UNIFORM),
			entry(1, Stages::Vertex, EntryKind::Storage),
			entry(2, Stages::Fragment, EntryKind::Storage),
		];
		let texture =
			[entry(0, Stages::Fragment, TEXTURE), entry(1, Stages::Fragment, EntryKind::Sampler)];
		let slots = Slots::place(&[&main, &texture, &[entry(3, Stages::Both, TEXTURE)]]).unwrap();
		let at = |group: usize, entry: usize| slots.groups[group][entry].at;
		assert_eq!(at(0, 0), [Some(0), Some(0)]);
		assert_eq!(at(0, 1), [Some(1), None]);
		assert_eq!(at(0, 2), [None, Some(1)]);
		assert_eq!(at(1, 0), [None, Some(0)]);
		assert_eq!(at(1, 1), [None, Some(0)]);
		assert_eq!(at(2, 0), [Some(0), Some(1)]);
		assert_eq!(slots.groups[0][0], Placed {
			binding: 0,
			table:   Table::Buffer,
			dynamic: true,
			at:      [Some(0), Some(0)],
		});
		// The sizes buffer follows each stage's own buffers.
		assert_eq!(slots.sizes, [Some(2), Some(2)]);
		assert_eq!(slots.buffers, [3, 3]);
	}

	#[test]
	fn a_stage_without_storage_arrays_has_no_sizes_buffer() {
		let slots = Slots::place(&[&[
			entry(0, Stages::Both, UNIFORM),
			entry(1, Stages::Fragment, EntryKind::Storage),
		]])
		.unwrap();
		assert_eq!(slots.sizes, [None, Some(2)]);
		assert_eq!(slots.buffers[VERTEX], 1);
	}

	#[test]
	fn vertex_buffers_take_the_last_slots_and_tables_have_limits() {
		assert_eq!(vertex_slot(0), 30);
		assert_eq!(vertex_slot(7), 23);
		let many: Vec<Entry> = (0..u32::from(MAX_BUFFERS))
			.map(|n| entry(n, Stages::Vertex, UNIFORM))
			.collect();
		assert!(Slots::place(&[&many]).is_ok(), "31 buffers fit");
		let mut storage = many;
		storage[0].kind = EntryKind::Storage;
		assert!(Slots::place(&[&storage]).is_err(), "with the sizes buffer they do not");
	}

	#[test]
	fn sizes_follow_the_modules_runtime_arrays_in_declaration_order() {
		let wgsl = Wgsl::parse(
			"test",
			"
			struct Fixed { a: vec4f }
			@group(0) @binding(4) var<storage, read> late: array<u32>;
			@group(0) @binding(1) var<uniform> fixed: Fixed;
			@group(1) @binding(0) var<storage, read> early: array<vec4f>;
			@fragment fn fs() -> @location(0) vec4f {
				return early[0] + vec4f(f32(late[0])) + fixed.a;
			}
			",
		)
		.unwrap();
		let slots = Slots::place(&[
			&[
				entry(1, Stages::Fragment, EntryKind::Uniform { size: 16, dynamic: false }),
				entry(4, Stages::Fragment, EntryKind::Storage),
			],
			&[entry(0, Stages::Fragment, EntryKind::Storage)],
		])
		.unwrap();
		let (module, _) = wgsl.stage(ShaderStage::Fragment, "fs", &[]).unwrap();
		let sized = slots.sized(FRAGMENT, &module).unwrap().unwrap();
		assert_eq!(&*sized.entries, &[(0, 1), (1, 0)]);
		let resources = slots.resources(FRAGMENT);
		assert_eq!(resources.sizes_buffer, Some(3));
		let late = naga::ResourceBinding { group: 0, binding: 4 };
		assert_eq!(resources.resources[&late].buffer, Some(1));
	}

	#[test]
	fn newest_msl_disk_cache_hits_and_reprobes_on_key_or_corruption_change() {
		let dir =
			std::env::temp_dir().join(format!("stencil-msl-probe-cache-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		let ceiling = MTLLanguageVersion::Version3_2;

		let mut probes = 0usize;
		let (first, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.3 (24D60)", "Apple M3", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_1)
			});
		assert_eq!(first, MTLLanguageVersion::Version3_1);
		assert!(!from_cache);
		assert!(verified);
		assert_eq!(probes, 1);

		// Warm launch with identical OS and GPU name skips probing (stable across
		// reboots) and flags `from_cache = true`.
		let (warm, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.3 (24D60)", "Apple M3", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_2)
			});
		assert_eq!(warm, MTLLanguageVersion::Version3_1);
		assert!(from_cache);
		assert!(verified);
		assert_eq!(probes, 1);

		// Replaced compiler/driver rejects the cached version without changing
		// the OS build or GPU name: one-shot re-probe bypasses the cache, finds
		// the downgraded working version, and overwrites disk cache so future
		// warm launches use it directly.
		let (reprobed, verified) =
			super::reprobe_msl_in(Some(&dir), "macOS 15.3 (24D60)", "Apple M3", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_0)
			});
		assert_eq!(reprobed, MTLLanguageVersion::Version3_0);
		assert!(verified);
		assert_eq!(probes, 2);
		let (after_reprobe, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.3 (24D60)", "Apple M3", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_2)
			});
		assert_eq!(after_reprobe, MTLLanguageVersion::Version3_0);
		assert!(from_cache);
		assert!(verified);
		assert_eq!(probes, 2);

		// OS update invalidates cache and re-probes.
		let (updated_os, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.4 (24E248)", "Apple M3", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_2)
			});
		assert_eq!(updated_os, MTLLanguageVersion::Version3_2);
		assert!(!from_cache);
		assert!(verified);
		assert_eq!(probes, 3);

		// GPU device name change invalidates cache and re-probes.
		let (other_gpu, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.4 (24E248)", "Apple M4", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_0)
			});
		assert_eq!(other_gpu, MTLLanguageVersion::Version3_0);
		assert!(!from_cache);
		assert!(verified);
		assert_eq!(probes, 4);

		// Corrupt cached payload is rejected and triggers a re-probe.
		let key = super::msl_cache_key("macOS 15.4 (24E248)", "Apple M4", ceiling);
		key.store(&dir, &u64::MAX.to_le_bytes());
		let (repaired, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.4 (24E248)", "Apple M4", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_1)
			});
		assert_eq!(repaired, MTLLanguageVersion::Version3_1);
		assert!(!from_cache);
		assert!(verified);
		assert_eq!(probes, 5);

		// Failed probe returns ceiling without poisoning disk cache.
		let (failed, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.5 (24F1)", "Apple M4 Pro", ceiling, || {
				probes += 1;
				None
			});
		assert_eq!(failed, ceiling);
		assert!(!from_cache);
		assert!(!verified);
		assert_eq!(probes, 6);
		let (retried, from_cache, verified) =
			super::newest_msl_in(Some(&dir), "macOS 15.5 (24F1)", "Apple M4 Pro", ceiling, || {
				probes += 1;
				Some(MTLLanguageVersion::Version3_2)
			});
		assert_eq!(retried, MTLLanguageVersion::Version3_2);
		assert!(!from_cache);
		assert!(verified);
		assert_eq!(probes, 7);

		let _ = std::fs::remove_dir_all(&dir);
	}
}
