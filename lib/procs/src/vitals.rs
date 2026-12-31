//! Machine-wide vital signs: a sampler far cheaper than
//! [`Sampler`](crate::Sampler) (no process table), and the thread that runs it.

#[cfg(all(desktop, unix))]
use std::ffi::CString;
#[cfg(any(test, all(desktop, not(unix))))]
use std::path::Path;
#[cfg(desktop)]
use std::{
	io,
	sync::Arc,
	thread::JoinHandle,
	time::{Duration, Instant},
};

#[cfg(desktop)]
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
#[cfg(desktop)]
use stencil_thread::{Builder, Qos, Wake};
#[cfg(not(any(target_os = "macos", wasm, target_os = "ios", target_os = "android")))]
use sysinfo::Networks;
#[cfg(desktop)]
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, RefreshKind, System};
#[cfg(all(desktop, not(unix)))]
use sysinfo::{DiskRefreshKind, Disks};

#[cfg(desktop)]
use crate::gpu::Gpu;

/// This machine's vital signs: what the widget bar's meters show.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Vitals {
	/// 1 for the first sample, one more for each after.
	pub seq:          u64,
	/// CPU use across every core, 0–100.
	pub cpu:          f32,
	/// Logical CPUs.
	pub cores:        usize,
	/// Used physical memory in bytes (as
	/// [`Totals::memory_used`](crate::Totals::memory_used)).
	pub memory_used:  u64,
	/// Physical memory in bytes.
	pub memory_total: u64,
	/// What the used memory holds and the file cache beside it, where the OS
	/// tells (macOS).
	#[serde(default)]
	pub memory_parts: Option<MemoryParts>,
	/// How hard the OS works to find memory, where it tells (macOS).
	#[serde(default)]
	pub pressure:     Option<Pressure>,
	/// Used swap in bytes.
	#[serde(default)]
	pub swap_used:    u64,
	/// Swap in bytes (macOS grows it on demand; 0 without any).
	#[serde(default)]
	pub swap_total:   u64,
	/// GPU device utilisation, 0–100; `None` where unknown.
	pub gpu:          Option<f32>,
	/// Bytes of memory the GPU has in use; `None` where unknown.
	#[serde(default)]
	pub gpu_memory:   Option<u64>,
	/// The GPU's cores; `None` where unknown.
	#[serde(default)]
	pub gpu_cores:    Option<u32>,
	/// Used bytes on the volume holding the user's home directory.
	pub disk_used:    u64,
	/// Size in bytes of that volume.
	pub disk_total:   u64,
	/// Bytes per second received on non-loopback interfaces since the previous
	/// sample (0 on the first).
	pub net_rx:       u64,
	/// Bytes per second sent on non-loopback interfaces, likewise.
	pub net_tx:       u64,
	/// 1, 5 and 15-minute load averages where the OS keeps them.
	pub load:         Option<[f64; 3]>,
	/// What the scheduler juggles, which the load averages count; `None`
	/// where the OS doesn't tell cheaply.
	#[serde(default)]
	pub tasks:        Option<Tasks>,
}

/// What physical memory holds, as Activity Monitor splits it: the parts of
/// [`Vitals::memory_used`] (they add up to it) and the file cache, which
/// the system takes back on demand and so counts as free.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryParts {
	/// Apps' own memory (anonymous pages less purgeable ones), in bytes.
	pub app:        u64,
	/// Memory the kernel keeps resident, in bytes.
	pub wired:      u64,
	/// What the compressor holds, in bytes.
	pub compressed: u64,
	/// Cached files (file-backed and purgeable pages), in bytes.
	pub cached:     u64,
}

/// How hard the OS works to find memory for what runs: macOS's memory
/// pressure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pressure {
	/// Memory is used efficiently.
	Normal,
	/// The system compresses and swaps to keep up.
	Elevated,
	/// The system is short of memory: apps slow down or get asked to quit.
	Critical,
}

/// What the scheduler juggles now: the work the load averages count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tasks {
	/// Processes; `None` where unknown (Linux).
	pub processes: Option<u32>,
	/// Threads across every process.
	pub threads:   u32,
	/// Threads running or ready to run this instant; `None` where unknown
	/// (macOS).
	pub running:   Option<u32>,
}

/// The process and thread counts of the default processor set: one Mach
/// call.
#[cfg(target_os = "macos")]
fn tasks() -> Option<Tasks> {
	// Declared here: libc's Mach functions are deprecated for the mach2
	// crate.
	unsafe extern "C" {
		static mach_task_self_: libc::mach_port_t;
		fn mach_host_self() -> libc::mach_port_t;
		fn processor_set_default(
			host: libc::mach_port_t,
			set: *mut libc::mach_port_t,
		) -> libc::kern_return_t;
		fn processor_set_statistics(
			set: libc::mach_port_t,
			flavor: libc::c_int,
			info: *mut libc::integer_t,
			count: *mut libc::mach_msg_type_number_t,
		) -> libc::kern_return_t;
		fn mach_port_deallocate(
			task: libc::mach_port_t,
			name: libc::mach_port_t,
		) -> libc::kern_return_t;
	}
	// SAFETY: plain Mach calls; `info` is valid for `count` integers, and
	// the send rights taken are given back.
	unsafe {
		let host = mach_host_self();
		let mut set: libc::mach_port_t = 0;
		let mut out = None;
		if processor_set_default(host, &raw mut set) == libc::KERN_SUCCESS {
			let mut info: libc::processor_set_load_info = std::mem::zeroed();
			let mut count = (size_of::<libc::processor_set_load_info>() / size_of::<libc::integer_t>())
				as libc::mach_msg_type_number_t;
			if processor_set_statistics(
				set,
				libc::PROCESSOR_SET_LOAD_INFO,
				(&raw mut info).cast(),
				&raw mut count,
			) == libc::KERN_SUCCESS
			{
				out = Some(Tasks {
					processes: u32::try_from(info.task_count).ok(),
					threads:   u32::try_from(info.thread_count).unwrap_or(0),
					running:   None,
				});
			}
			mach_port_deallocate(mach_task_self_, set);
		}
		mach_port_deallocate(mach_task_self_, host);
		out
	}
}

/// The running and total threads `/proc/loadavg` lists (`0.20 0.18 0.12
/// 1/80 11206`).
#[cfg(target_os = "linux")]
fn tasks() -> Option<Tasks> {
	let text = std::fs::read_to_string("/proc/loadavg").ok()?;
	let (running, threads) = text.split_whitespace().nth(3)?.split_once('/')?;
	Some(Tasks {
		processes: None,
		threads:   threads.parse().ok()?,
		running:   running.parse().ok(),
	})
}

/// Elsewhere the counts stay unknown.
#[cfg(not(any(
	target_os = "macos",
	target_os = "linux",
	wasm,
	target_os = "ios",
	target_os = "android"
)))]
const fn tasks() -> Option<Tasks> {
	None
}

/// Minimum interval between disk-space reads (`statvfs` / volume refresh).
#[cfg(desktop)]
const DISK_EVERY: Duration = Duration::from_secs(15);

/// Synchronous vitals sampler; network rates are deltas against its previous
/// call.
#[cfg(desktop)]
struct Probe {
	sys:        System,
	gpu:        Gpu,
	/// Null-terminated home directory path for direct `statvfs` on Unix.
	#[cfg(unix)]
	home_cstr:  Option<CString>,
	#[cfg(not(unix))]
	disks:      Disks,
	/// Index in `disks` of the volume holding home.
	#[cfg(not(unix))]
	home:       Option<usize>,
	/// Cached `(used, total)` home volume bytes and when it was last sampled.
	disk_cache: Option<(u64, u64, Instant)>,
	/// The virtual memory statistics, for [`MemoryParts`].
	#[cfg(target_os = "macos")]
	vm:         crate::vm::Vm,
	#[cfg(not(target_os = "macos"))]
	networks:   Networks,
	/// Received and sent byte totals of the previous sample, and when.
	prev:       Option<(u64, u64, Instant)>,
	seq:        u64,
}

#[cfg(desktop)]
impl Probe {
	fn new() -> Self {
		#[cfg(unix)]
		let home_cstr = stencil_os::user::home().and_then(|home| {
			use std::os::unix::ffi::OsStrExt as _;
			CString::new(home.as_os_str().as_bytes()).ok()
		});
		#[cfg(not(unix))]
		let (disks, home) = {
			let disks = Disks::new_with_refreshed_list_specifics(DiskRefreshKind::nothing())
				.unwrap_or_else(|error| {
					tracing::debug!(%error, "cannot list disks");
					Disks::new().expect("sysinfo has a backend on every `SUPPORTED` platform")
				});
			let home = stencil_os::user::home()
				.and_then(|home| home_volume(&home, disks.iter().map(|d| d.mount_point())));
			(disks, home)
		};
		Self {
			sys: System::new_with_specifics(RefreshKind::nothing())
				.expect("sysinfo has a backend on every `SUPPORTED` platform"),
			gpu: Gpu::new(),
			#[cfg(unix)]
			home_cstr,
			#[cfg(not(unix))]
			disks,
			#[cfg(not(unix))]
			home,
			disk_cache: None,
			#[cfg(target_os = "macos")]
			vm: crate::vm::Vm::new(),
			#[cfg(not(target_os = "macos"))]
			networks: Networks::new().expect("sysinfo has a backend on every `SUPPORTED` platform"),
			prev: None,
			seq: 0,
		}
	}

	fn sample_disk(&mut self, now: Instant) -> (u64, u64) {
		if let Some((used, total, at)) = self.disk_cache
			&& now.saturating_duration_since(at) < DISK_EVERY
		{
			return (used, total);
		}
		#[cfg(unix)]
		let reading = self.home_cstr.as_deref().and_then(statvfs_space);
		#[cfg(not(unix))]
		let reading = self.home.and_then(|i| self.disks.get_mut(i)).map(|disk| {
			disk.refresh_specifics(DiskRefreshKind::nothing().with_storage());
			let total = disk.total_space();
			(total.saturating_sub(disk.available_space()), total)
		});
		let (used, total) = reading.unwrap_or((0, 0));
		self.disk_cache = Some((used, total, now));
		(used, total)
	}

	fn sample(&mut self) -> Vitals {
		let now = Instant::now();
		self
			.sys
			.refresh_cpu_specifics(CpuRefreshKind::nothing().with_usage());
		self
			.sys
			.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram().with_swap());
		#[cfg(target_os = "macos")]
		let (memory_parts, pressure) = (self.vm.parts(), crate::vm::pressure());
		#[cfg(not(target_os = "macos"))]
		let (memory_parts, pressure) = (None, None);
		let (disk_used, disk_total) = self.sample_disk(now);

		#[cfg(target_os = "macos")]
		let (rx, tx) = network_totals();
		#[cfg(not(target_os = "macos"))]
		let (rx, tx) = {
			self.networks.refresh(true);
			self
				.networks
				.iter()
				.filter(|&(name, data)| {
					!loopback(&name.to_string_lossy(), data.ip_networks().iter().map(|n| n.addr))
				})
				.fold((0u64, 0u64), |(rx, tx), (_, d)| {
					(rx.wrapping_add(d.total_received()), tx.wrapping_add(d.total_transmitted()))
				})
		};
		let now = Instant::now();
		let (net_rx, net_tx) = self.prev.map_or((0, 0), |(prx, ptx, at)| {
			let secs = now.duration_since(at).as_secs_f64();
			(rate(prx, rx, secs), rate(ptx, tx, secs))
		});
		self.prev = Some((rx, tx, now));

		#[cfg(unix)]
		let load = System::load_average()
			.ok()
			.map(|l| [l.one, l.five, l.fifteen]);
		#[cfg(not(unix))]
		let load = None;

		let gpu = self.gpu.sample_device();
		self.seq += 1;
		Vitals {
			seq: self.seq,
			cpu: self.sys.global_cpu_usage(),
			cores: self.sys.cpus().len(),
			memory_used: self.sys.used_memory(),
			memory_total: self.sys.total_memory(),
			memory_parts,
			pressure,
			swap_used: self.sys.used_swap(),
			swap_total: self.sys.total_swap(),
			gpu: gpu.device,
			gpu_memory: gpu.memory,
			gpu_cores: gpu.cores,
			disk_used,
			disk_total,
			net_rx,
			net_tx,
			load,
			tasks: tasks(),
		}
	}
}

/// Used and total bytes of the filesystem holding `path` via a single
/// `statvfs(2)` syscall (avoids CoreFoundation volume enumeration on macOS).
#[cfg(all(desktop, unix))]
fn statvfs_space(path: &std::ffi::CStr) -> Option<(u64, u64)> {
	// SAFETY: `path` is a valid NUL-terminated string and `stat` is a properly
	// aligned writable `libc::statvfs` buffer.
	let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
	if unsafe { libc::statvfs(path.as_ptr(), &raw mut stat) } != 0 {
		return None;
	}
	let block = u64::from(stat.f_frsize);
	let total = u64::from(stat.f_blocks).saturating_mul(block);
	let avail = u64::from(stat.f_bavail).saturating_mul(block);
	Some((total.saturating_sub(avail), total))
}

/// Index of the mount point holding `home`: the longest one it lies under.
#[cfg(any(test, all(desktop, not(unix))))]
fn home_volume<'a>(home: &Path, mounts: impl Iterator<Item = &'a Path>) -> Option<usize> {
	mounts
		.enumerate()
		.filter(|(_, mount)| home.starts_with(mount))
		.max_by_key(|(_, mount)| mount.as_os_str().len())
		.map(|(i, _)| i)
}

/// Cumulative non-loopback bytes, without enumerating names or addresses per
/// interface.
#[cfg(target_os = "macos")]
fn network_totals() -> (u64, u64) {
	let mut mib = [
		libc::CTL_NET,
		libc::PF_LINK,
		libc::NETLINK_GENERIC,
		libc::IFMIB_SYSTEM,
		libc::IFMIB_IFCOUNT,
		0,
	];
	let mut count: libc::c_int = 0;
	let mut len = size_of_val(&count);
	// SAFETY: the five-element MIB reads an integer into a correctly sized
	// writable buffer.
	if unsafe {
		libc::sysctl(
			mib.as_mut_ptr(),
			5,
			(&raw mut count).cast(),
			&raw mut len,
			std::ptr::null_mut(),
			0,
		)
	} != 0
		|| len != size_of_val(&count)
	{
		return (0, 0);
	}
	mib[3] = libc::IFMIB_IFDATA;
	mib[5] = libc::IFDATA_GENERAL;
	let mut totals = (0u64, 0u64);
	for index in 1..=count {
		mib[4] = index;
		let mut data = std::mem::MaybeUninit::<libc::ifmibdata>::uninit();
		len = size_of::<libc::ifmibdata>();
		// SAFETY: the six-element MIB writes at most `len` bytes into the
		// ifmibdata buffer.
		if unsafe {
			libc::sysctl(
				mib.as_mut_ptr(),
				6,
				data.as_mut_ptr().cast(),
				&raw mut len,
				std::ptr::null_mut(),
				0,
			)
		} != 0
			|| len != size_of::<libc::ifmibdata>()
		{
			continue;
		}
		// SAFETY: the successful sysctl initialized the full ifmibdata structure.
		let data = unsafe { data.assume_init() };
		if data.ifmd_flags & libc::IFF_LOOPBACK as u32 == 0 {
			totals.0 = totals.0.wrapping_add(data.ifmd_data.ifi_ibytes);
			totals.1 = totals.1.wrapping_add(data.ifmd_data.ifi_obytes);
		}
	}
	totals
}

/// Whether an interface only loops back: named so, or all its addresses are.
#[cfg(not(any(target_os = "macos", wasm, target_os = "ios", target_os = "android")))]
fn loopback(name: &str, mut addrs: impl Iterator<Item = std::net::IpAddr>) -> bool {
	if name == "lo" || name == "lo0" || name.contains("Loopback") {
		return true;
	}
	let Some(first) = addrs.next() else {
		return false;
	};
	first.is_loopback() && addrs.all(|a| a.is_loopback())
}

/// Bytes per second between two cumulative counters `secs` apart; a counter
/// that went backwards (reset, interface gone) reads 0.
#[cfg(desktop)]
fn rate(prev: u64, now: u64, secs: f64) -> u64 {
	if secs <= 0.0 || now < prev {
		return 0;
	}
	((now - prev) as f64 / secs) as u64
}

/// Samples [`Vitals`] on its own thread every interval, waking the caller after
/// each. Dropping it stops the thread promptly.
///
/// Over the synthetic machine ([`crate::synthetic`]) it samples at once and
/// then only on [`VitalsMonitor::refresh`].
#[cfg(desktop)]
pub struct VitalsMonitor {
	shared: Arc<Shared>,
	thread: Option<JoinHandle<()>>,
}

/// State the thread and the handle share.
#[cfg(desktop)]
struct Shared {
	control: Mutex<Control>,
	changed: Condvar,
	latest:  Mutex<Option<Vitals>>,
}

/// What the handle asks of the thread.
#[cfg(desktop)]
struct Control {
	interval: Duration,
	paused:   bool,
	/// Sample now, then resume the interval.
	refresh:  bool,
	stop:     bool,
}

#[cfg(desktop)]
impl VitalsMonitor {
	/// Starts the thread: samples at once, then every `interval`.
	///
	/// # Errors
	///
	/// The OS refused the thread (out of memory or thread slots).
	pub fn start(interval: Duration, wake: Wake) -> io::Result<Self> {
		let shared = Arc::new(Shared {
			control: Mutex::new(Control { interval, paused: false, refresh: false, stop: false }),
			changed: Condvar::new(),
			latest:  Mutex::new(None),
		});
		let thread = Builder::new("vitals", Qos::Utility).spawn({
			let shared = shared.clone();
			move || run(&shared, &wake)
		})?;
		Ok(Self { shared, thread: Some(thread) })
	}

	/// The latest sample, `None` before the first one landed.
	pub fn latest(&self) -> Option<Vitals> {
		self.shared.latest.lock().clone()
	}

	/// Samples every `interval` from now on (measured from the previous sample).
	pub fn set_interval(&self, interval: Duration) {
		self.shared.control.lock().interval = interval;
		self.shared.changed.notify_one();
	}

	/// Pauses or resumes sampling; while paused the latest sample stays.
	pub fn set_paused(&self, paused: bool) {
		self.shared.control.lock().paused = paused;
		self.shared.changed.notify_one();
	}

	/// Samples now, also while paused.
	pub fn refresh(&self) {
		self.shared.control.lock().refresh = true;
		self.shared.changed.notify_one();
	}
}

#[cfg(desktop)]
impl Drop for VitalsMonitor {
	fn drop(&mut self) {
		self.shared.control.lock().stop = true;
		self.shared.changed.notify_one();
		if self
			.thread
			.take()
			.is_some_and(|thread| thread.join().is_ok())
		{
			tracing::debug!("vitals thread done");
		}
	}
}

#[cfg(desktop)]
impl std::fmt::Debug for VitalsMonitor {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let c = self.shared.control.lock();
		f.debug_struct("VitalsMonitor")
			.field("interval", &c.interval)
			.field("paused", &c.paused)
			.finish()
	}
}

/// The thread: sample, publish, wait for the next turn or a stop.
#[cfg(desktop)]
fn run(shared: &Shared, wake: &Wake) {
	tracing::debug!("vitals thread started");
	// `None`: the synthetic machine, numbered by `seq`.
	let mut probe = (!crate::synthetic()).then(Probe::new);
	let mut seq = 0;
	loop {
		if shared.control.lock().stop {
			return;
		}
		let at = Instant::now();
		let vitals = probe.as_mut().map_or_else(
			|| {
				seq += 1;
				crate::synthetic::vitals(seq)
			},
			Probe::sample,
		);
		*shared.latest.lock() = Some(vitals);
		wake.wake();

		let mut c = shared.control.lock();
		loop {
			if c.stop {
				return;
			}
			if c.refresh {
				c.refresh = false;
				break;
			}
			if c.paused {
				shared.changed.wait(&mut c);
				continue;
			}
			let Some(due) = at.checked_add(c.interval).filter(|_| probe.is_some()) else {
				shared.changed.wait(&mut c);
				continue;
			};
			if Instant::now() >= due {
				break;
			}
			shared.changed.wait_until(&mut c, due);
		}
	}
}

#[cfg(all(test, desktop))]
mod tests {
	#[cfg(not(target_os = "macos"))]
	use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

	use super::*;

	#[test]
	fn rate_divides_by_elapsed_and_zeroes_resets() {
		assert_eq!(rate(1000, 3000, 2.0), 1000);
		assert_eq!(rate(1000, 1500, 0.5), 1000);
		assert_eq!(rate(5000, 10, 1.0), 0);
		assert_eq!(rate(0, 10, 0.0), 0);
	}

	#[test]
	fn home_volume_is_the_deepest_mount_above_home() {
		let mounts = [Path::new("/"), Path::new("/home"), Path::new("/home/other"), Path::new("/ho")];
		let home = Path::new("/home/me");
		assert_eq!(home_volume(home, mounts.into_iter()), Some(1));
		assert_eq!(home_volume(Path::new("/srv"), mounts.into_iter()), Some(0));
		assert_eq!(home_volume(home, [Path::new("/mnt")].into_iter()), None);
	}

	#[cfg(unix)]
	#[test]
	fn statvfs_reads_root_volume_space_and_sample_disk_caches_for_interval() {
		let root = CString::new("/").unwrap();
		let (used, total) = statvfs_space(&root).expect("statvfs /");
		assert!(total > 0);
		assert!(used <= total);

		let mut probe = Probe::new();
		let t0 = Instant::now();
		let first = probe.sample_disk(t0);
		assert!(first.1 > 0);
		let cached_at = probe.disk_cache.unwrap().2;
		// Within DISK_EVERY, sample_disk returns cached values without advancing
		// timestamp.
		let second = probe.sample_disk(t0 + Duration::from_secs(1));
		assert_eq!(second, first);
		assert_eq!(probe.disk_cache.unwrap().2, cached_at);
		// Past DISK_EVERY, sample_disk refreshes timestamp.
		let t_later = t0 + DISK_EVERY + Duration::from_secs(1);
		let _ = probe.sample_disk(t_later);
		assert_eq!(probe.disk_cache.unwrap().2, t_later);
	}

	#[test]
	#[cfg(not(target_os = "macos"))]
	fn loopback_by_name_or_addresses() {
		let lo4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
		let lo6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
		let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 2));
		assert!(loopback("lo0", std::iter::empty()));
		assert!(loopback("weird", [lo4, lo6].into_iter()));
		assert!(!loopback("en0", [lo4, lan].into_iter()));
		assert!(!loopback("en0", std::iter::empty()));
	}
}
