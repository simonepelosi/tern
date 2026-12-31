//! This host's network interfaces, as `getifaddrs` (Windows:
//! `GetAdaptersAddresses`) lists them, and (macOS) the HTTP(S) proxies its
//! network settings name.
//!
//! [`addresses`] reads every IPv4 and IPv6 address of every interface, in the
//! system's order, with the interface's name and whether it is up.
//! `system_http_proxy` resolves the manual proxy for a URL.
//! [`primary`] names the interface the default route goes through, its kind
//! and its router.

#[cfg(unix)]
use std::ffi::CStr;
use std::{
	io,
	net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

#[cfg(target_os = "macos")]
use objc2_core_foundation::CFDictionary;
#[cfg(windows)]
use windows_sys::Win32::{
	NetworkManagement::{
		IpHelper::{
			GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
			GET_ADAPTERS_ADDRESSES_FLAGS, IP_ADAPTER_ADDRESSES_LH,
		},
		Ndis::IfOperStatusUp,
	},
	Networking::WinSock::SOCKADDR,
};

/// An IP address of one of this host's network interfaces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Address {
	/// The interface's name (`en0`, `eth0`, `tailscale0`, `utun3`; on
	/// Windows the adapter's friendly name: `Ethernet`, `Wi-Fi`,
	/// `Tailscale`).
	pub interface: String,
	/// The address.
	pub ip:        IpAddr,
	/// Whether the interface is up (`IFF_UP`; on Windows, its operational
	/// status is up).
	pub up:        bool,
	/// What kind of link the system says it is.
	pub link:      Link,
}

/// What the system says an interface is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
	/// Nothing told apart below: hardware, and virtual adapters the system
	/// shows as hardware (`ZeroTier`'s, a VM host's).
	#[default]
	Other,
	/// A tunnel: point-to-point (`IFF_POINTOPOINT`, as `WireGuard`, `utun`
	/// and `tun` are); on Windows a tunnel, PPP or proprietary virtual
	/// adapter.
	Tunnel,
	/// (Linux) a bridge with no hardware behind any port: Docker's,
	/// Podman's, libvirt's.
	VirtualBridge,
}

/// Every IPv4 and IPv6 address of this host's interfaces, in the system's
/// order (as `ifconfig` lists them); an interface with several addresses
/// appears once for each.
///
/// # Errors
/// When `getifaddrs` fails (out of memory or descriptors).
#[cfg(unix)]
pub fn addresses() -> io::Result<Vec<Address>> {
	let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
	// SAFETY: getifaddrs stores a list this function owns until freeifaddrs.
	if unsafe { libc::getifaddrs(&raw mut list) } != 0 {
		return Err(io::Error::last_os_error());
	}
	let mut out = Vec::new();
	let mut cursor = list;
	while !cursor.is_null() {
		// SAFETY: `cursor` is a node of the list getifaddrs returned, alive
		// until freeifaddrs.
		let ifa = unsafe { &*cursor };
		cursor = ifa.ifa_next;
		if ifa.ifa_addr.is_null() || ifa.ifa_name.is_null() {
			continue;
		}
		// SAFETY: a non-null `ifa_addr` points at a sockaddr whose family
		// says its layout.
		let ip = unsafe {
			match i32::from((*ifa.ifa_addr).sa_family) {
				libc::AF_INET => {
					let sin = &*ifa.ifa_addr.cast::<libc::sockaddr_in>();
					IpAddr::V4(Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)))
				},
				libc::AF_INET6 => {
					let sin6 = &*ifa.ifa_addr.cast::<libc::sockaddr_in6>();
					IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.s6_addr))
				},
				_ => continue,
			}
		};
		// SAFETY: a non-null `ifa_name` is a NUL-terminated string owned by
		// the list.
		let interface = unsafe { CStr::from_ptr(ifa.ifa_name) }
			.to_string_lossy()
			.into_owned();
		let up = ifa.ifa_flags & libc::IFF_UP as libc::c_uint != 0;
		let link = if ifa.ifa_flags & libc::IFF_POINTOPOINT as libc::c_uint != 0 {
			Link::Tunnel
		} else {
			bridge_link(&interface)
		};
		out.push(Address { interface, ip, up, link });
	}
	// SAFETY: `list` came from getifaddrs and is freed once; no reference into
	// it survives.
	unsafe { libc::freeifaddrs(list) };
	Ok(out)
}

/// Every unicast IPv4 and IPv6 address of this host's adapters.
///
/// In the system's order (as `ipconfig` lists them), each with its adapter's
/// friendly name; an adapter with several addresses appears once for each.
///
/// # Errors
/// When `GetAdaptersAddresses` fails.
#[cfg(windows)]
pub fn addresses() -> io::Result<Vec<Address>> {
	use windows_sys::Win32::NetworkManagement::IpHelper::{
		IF_TYPE_PPP, IF_TYPE_PROP_VIRTUAL, IF_TYPE_TUNNEL,
	};
	let adapters = WindowsAdapters::read(0)?;
	let mut out = Vec::new();
	for record in adapters.records() {
		// SAFETY: the name belongs to `adapters` and is valid until it drops.
		let interface = unsafe { windows_friendly_name(record.FriendlyName) };
		let up = record.OperStatus == IfOperStatusUp;
		let link = match record.IfType {
			IF_TYPE_TUNNEL | IF_TYPE_PPP | IF_TYPE_PROP_VIRTUAL => Link::Tunnel,
			_ => Link::Other,
		};
		let mut unicast = record.FirstUnicastAddress;
		while !unicast.is_null() {
			// SAFETY: `unicast` is a node of the adapter's list, in `adapters`.
			let entry = unsafe { &*unicast };
			unicast = entry.Next;
			// SAFETY: this socket address is from the adapter's unicast list.
			if let Some(ip) = unsafe { windows_ip(entry.Address.lpSockaddr) } {
				out.push(Address { interface: interface.clone(), ip, up, link });
			}
		}
	}
	Ok(out)
}

#[cfg(all(unix, not(target_os = "linux")))]
const fn bridge_link(_interface: &str) -> Link {
	Link::Other
}

#[cfg(target_os = "linux")]
fn bridge_link(interface: &str) -> Link {
	bridge_link_in(std::path::Path::new("/sys/class/net"), interface)
}

/// [`Link::VirtualBridge`] when `sys` (`/sys/class/net`) shows `interface` as
/// a bridge none of whose ports is hardware or a bond of it. A LAN bridge
/// (`br0`, Proxmox's) holds such a port.
#[cfg(any(target_os = "linux", test))]
fn bridge_link_in(sys: &std::path::Path, interface: &str) -> Link {
	let bridge = sys.join(interface);
	if !bridge.join("bridge").is_dir() {
		return Link::Other;
	}
	let hardware = |port: std::ffi::OsString| {
		let port = sys.join(port);
		port.join("device").exists() || port.join("bonding").exists()
	};
	let wired = std::fs::read_dir(bridge.join("brif"))
		.is_ok_and(|ports| ports.flatten().any(|port| hardware(port.file_name())));
	if wired {
		Link::Other
	} else {
		Link::VirtualBridge
	}
}

#[cfg(windows)]
struct WindowsAdapters(Vec<u64>);

#[cfg(windows)]
impl WindowsAdapters {
	fn read(flags: GET_ADAPTERS_ADDRESSES_FLAGS) -> io::Result<Self> {
		use windows_sys::Win32::{
			Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR},
			NetworkManagement::IpHelper::GetAdaptersAddresses,
			Networking::WinSock::AF_UNSPEC,
		};
		// An adapter may appear between asking the size and filling it in.
		const ATTEMPTS: usize = 4;
		let flags =
			flags | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
		// Microsoft's recommended initial size. The records are 8-byte aligned.
		let mut size: u32 = 15 * 1024;
		let mut buffer: Vec<u64> = Vec::new();
		let mut attempt = 0;
		loop {
			buffer.resize((size as usize).div_ceil(size_of::<u64>()), 0);
			// SAFETY: `buffer` holds at least `size` writable bytes, aligned for
			// the records.
			let status = unsafe {
				GetAdaptersAddresses(
					u32::from(AF_UNSPEC),
					flags,
					std::ptr::null(),
					buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
					&raw mut size,
				)
			};
			attempt += 1;
			match status {
				NO_ERROR => return Ok(Self(buffer)),
				ERROR_NO_DATA => return Ok(Self(Vec::new())),
				ERROR_BUFFER_OVERFLOW if attempt < ATTEMPTS => {},
				error => return Err(io::Error::from_raw_os_error(error.cast_signed())),
			}
		}
	}

	fn records(&self) -> impl Iterator<Item = &IP_ADAPTER_ADDRESSES_LH> {
		let first = (!self.0.is_empty()).then(|| {
			// SAFETY: a nonempty buffer starts with the first initialized adapter
			// record.
			unsafe { &*self.0.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>() }
		});
		std::iter::successors(first, |record| {
			// SAFETY: `Next` is null or points to another record in the same live
			// buffer.
			unsafe { record.Next.as_ref() }
		})
	}
}

/// Reads an adapter's socket address, which must be null or valid for its
/// family.
#[cfg(windows)]
unsafe fn windows_ip(sockaddr: *const SOCKADDR) -> Option<IpAddr> {
	use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_IN6};
	if sockaddr.is_null() {
		return None;
	}
	// SAFETY: the caller guarantees the address is valid for its family.
	unsafe {
		match (*sockaddr).sa_family {
			AF_INET => {
				let sin = &*sockaddr.cast::<SOCKADDR_IN>();
				Some(IpAddr::V4(Ipv4Addr::from(sin.sin_addr.S_un.S_addr.to_ne_bytes())))
			},
			AF_INET6 => {
				let sin6 = &*sockaddr.cast::<SOCKADDR_IN6>();
				Some(IpAddr::V6(Ipv6Addr::from(sin6.sin6_addr.u.Byte)))
			},
			_ => None,
		}
	}
}

/// Decodes a pointer that must be null or point to a valid NUL-terminated
/// UTF-16 name.
#[cfg(windows)]
unsafe fn windows_friendly_name(name: *const u16) -> String {
	if name.is_null() {
		return String::new();
	}
	// SAFETY: the caller guarantees all units through the terminator are
	// readable.
	let units = unsafe {
		let mut len = 0;
		while *name.add(len) != 0 {
			len += 1;
		}
		std::slice::from_raw_parts(name, len)
	};
	String::from_utf16_lossy(units)
}

/// The manual macOS HTTP(S) proxy for `target`, after the system's bypass
/// rules.
///
/// Returns an `http://` CONNECT endpoint. Does not evaluate PAC or use SOCKS.
#[cfg(target_os = "macos")]
#[must_use]
pub fn system_http_proxy(target: &str) -> Option<String> {
	use objc2_system_configuration::SCDynamicStore;

	let settings = SCDynamicStore::proxies(None)?;
	http_proxy(target, &settings)
}

/// Applies `CFNetwork`'s per-URL routing to a `SystemConfiguration` proxy
/// dictionary.
#[cfg(target_os = "macos")]
fn http_proxy(target: &str, settings: &CFDictionary) -> Option<String> {
	use objc2_cf_network::{
		CFNetworkCopyProxiesForURL, kCFProxyHostNameKey, kCFProxyPortNumberKey, kCFProxyTypeHTTP,
		kCFProxyTypeHTTPS, kCFProxyTypeKey, kCFProxyTypeNone,
	};
	use objc2_core_foundation::{CFArray, CFNumber, CFRetained, CFString, CFType, CFURL};

	let url = CFURL::from_string(None, &CFString::from_str(target), None)?;
	// SAFETY: `settings` is a SystemConfiguration proxy dictionary. CFNetwork
	// returns an array of proxy dictionaries keyed by CFStrings.
	let proxies = unsafe {
		CFRetained::cast_unchecked::<CFArray<CFDictionary<CFString, CFType>>>(
			CFNetworkCopyProxiesForURL(&url, settings),
		)
	};
	// SAFETY: CFNetwork exports these keys and type values as live CFStrings.
	let (kind, direct, http, https, hostname, port) = unsafe {
		(
			kCFProxyTypeKey,
			kCFProxyTypeNone,
			kCFProxyTypeHTTP,
			kCFProxyTypeHTTPS,
			kCFProxyHostNameKey,
			kCFProxyPortNumberKey,
		)
	};
	for proxy in proxies.iter() {
		let kind = proxy.get(kind)?.downcast::<CFString>().ok()?;
		if &*kind == direct {
			return None;
		}
		if &*kind == http || &*kind == https {
			let host = proxy
				.get(hostname)?
				.downcast::<CFString>()
				.ok()?
				.to_string();
			let port = proxy.get(port)?.downcast::<CFNumber>().ok()?.as_i32()?;
			// Secure Web Proxy is the proxy for HTTPS destinations, not
			// a TLS connection to the proxy itself.
			return Some(if host.parse::<Ipv6Addr>().is_ok() {
				format!("http://[{host}]:{port}")
			} else {
				format!("http://{host}:{port}")
			});
		}
	}
	None
}

#[cfg(all(test, target_os = "macos"))]
mod proxy_tests {
	use objc2_core_foundation::{CFArray, CFNumber, CFString, CFType};

	use super::*;

	#[test]
	fn system_proxy_selects_the_url_scheme_and_respects_exceptions() {
		let on = CFNumber::new_i32(1);
		let http = CFNumber::new_i32(8080);
		let https = CFNumber::new_i32(8443);
		let socks = CFNumber::new_i32(1080);
		let host = CFString::from_static_str("127.0.0.1");
		let exceptions = CFArray::from_objects(&[&*CFString::from_static_str("*.internal.test")]);
		let keys = [
			"HTTPEnable",
			"HTTPProxy",
			"HTTPPort",
			"HTTPSEnable",
			"HTTPSProxy",
			"HTTPSPort",
			"SOCKSEnable",
			"SOCKSProxy",
			"SOCKSPort",
			"ExceptionsList",
			"ExcludeSimpleHostnames",
		]
		.map(CFString::from_static_str);
		let settings =
			CFDictionary::<CFString, CFType>::from_slices(&keys.each_ref().map(|key| &**key), &[
				&on,
				&host,
				&http,
				&on,
				&host,
				&https,
				&on,
				&host,
				&socks,
				&exceptions,
				&on,
			]);
		let proxy = |url| http_proxy(url, settings.as_opaque());
		assert_eq!(proxy("http://build.example.test"), Some(String::from("http://127.0.0.1:8080")));
		assert_eq!(proxy("https://build.example.test"), Some(String::from("http://127.0.0.1:8443")));
		assert_eq!(proxy("https://build.internal.test"), None);
		assert_eq!(proxy("https://intranet"), None);
	}
}

/// What kind of link an interface is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkKind {
	/// Wi-Fi.
	WiFi,
	/// A cable: Ethernet, Thunderbolt, USB.
	Ethernet,
	/// A cellular modem.
	Cellular,
	/// A tunnel: a VPN (`utun3`, `wg0`, `tailscale0`).
	Vpn,
	/// Something else (a bridge, an unknown driver).
	Other,
}

/// The interface the system sends the internet's traffic through: the
/// default route's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Primary {
	/// The interface's name (`en0`, `wlan0`, `utun4`).
	pub interface: String,
	/// What kind of link it is.
	pub kind:      LinkKind,
	/// What the network settings call it (macOS: its service, `Wi-Fi`,
	/// `Thunderbolt Ethernet`, a VPN's name); `None` where they name none.
	pub label:     Option<String>,
	/// The router the default route goes through, if it names one.
	pub router:    Option<IpAddr>,
}

/// The interface the default route goes through; `None` offline.
///
/// It comes from the system's network state (macOS: the dynamic store's
/// primary IPv4, else IPv6, service; Linux: `/proc/net/route` and
/// `/sys/class/net`; Windows: up adapters with a gateway, preferring IPv4
/// and then the lowest interface metric). Other systems give `None`.
#[must_use]
#[cfg_attr(
	not(any(target_os = "macos", target_os = "linux", windows)),
	expect(
		clippy::missing_const_for_fn,
		reason = "supported platforms read the system at run time"
	)
)]
pub fn primary() -> Option<Primary> {
	#[cfg(target_os = "macos")]
	return primary_macos();
	#[cfg(target_os = "linux")]
	return primary_linux();
	#[cfg(windows)]
	return primary_windows();
	#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
	None
}

#[cfg(windows)]
fn primary_windows() -> Option<Primary> {
	use windows_sys::Win32::NetworkManagement::IpHelper::{
		GAA_FLAG_INCLUDE_GATEWAYS, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211,
		IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL,
	};
	let adapters = WindowsAdapters::read(GAA_FLAG_INCLUDE_GATEWAYS).ok()?;
	let (_, record, router) = adapters
		.records()
		.filter(|record| {
			record.OperStatus == IfOperStatusUp && record.IfType != IF_TYPE_SOFTWARE_LOOPBACK
		})
		.filter_map(|record| {
			let mut gateway = record.FirstGatewayAddress;
			let mut ipv6 = None;
			while !gateway.is_null() {
				// SAFETY: `gateway` is a node of this adapter's live gateway list.
				let entry = unsafe { &*gateway };
				gateway = entry.Next;
				// SAFETY: this socket address is from the adapter's gateway list.
				let Some(ip) = (unsafe { windows_ip(entry.Address.lpSockaddr) }) else {
					continue;
				};
				if ip.is_unspecified() {
					continue;
				}
				if ip.is_ipv4() {
					return Some(((false, record.Ipv4Metric), record, ip));
				}
				ipv6 = ipv6.or(Some(ip));
			}
			ipv6.map(|ip| ((true, record.Ipv6Metric), record, ip))
		})
		.min_by_key(|(rank, ..)| *rank)?;
	let kind = match record.IfType {
		IF_TYPE_ETHERNET_CSMACD => LinkKind::Ethernet,
		IF_TYPE_IEEE80211 => LinkKind::WiFi,
		IF_TYPE_TUNNEL => LinkKind::Vpn,
		_ => LinkKind::Other,
	};
	// SAFETY: the name belongs to `adapters` and is valid until it drops.
	let interface = unsafe { windows_friendly_name(record.FriendlyName) };
	Some(Primary { interface, kind, label: None, router: Some(router) })
}

/// Whether `interface` is a tunnel's name (`utun3`, `wg0`, `tailscale0`,
/// `ppp0`).
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn tunnel(interface: &str) -> bool {
	["utun", "ipsec", "ppp", "tun", "tap", "wg", "tailscale", "zt"]
		.iter()
		.any(|p| interface.starts_with(p))
}

/// [`primary`] from the dynamic store: `State:/Network/Global/IPv4` (or
/// `IPv6`) names the primary interface, service and router; the service's
/// setup names it and its hardware.
#[cfg(target_os = "macos")]
fn primary_macos() -> Option<Primary> {
	use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType};
	use objc2_system_configuration::SCDynamicStore;
	let dict = |key: &str| {
		let value = SCDynamicStore::value(None, &CFString::from_str(key))?;
		let dict = value.downcast::<CFDictionary>().ok()?;
		// SAFETY: the network state and setup dictionaries map `CFString`
		// keys (`kSCProp…`) to CF values.
		Some(unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(dict) })
	};
	let text = |dict: &CFDictionary<CFString, CFType>, key: &'static str| {
		dict
			.get(&CFString::from_static_str(key))
			.and_then(|value| value.downcast::<CFString>().ok())
			.map(|s| s.to_string())
			.filter(|s| !s.is_empty())
	};
	let global =
		dict("State:/Network/Global/IPv4").or_else(|| dict("State:/Network/Global/IPv6"))?;
	let interface = text(&global, "PrimaryInterface")?;
	let router = text(&global, "Router").and_then(|r| r.parse().ok());
	let service = text(&global, "PrimaryService");
	let setup = service
		.as_deref()
		.and_then(|s| dict(&format!("Setup:/Network/Service/{s}/Interface")));
	let label = service
		.as_deref()
		.and_then(|s| dict(&format!("Setup:/Network/Service/{s}")))
		.and_then(|d| text(&d, "UserDefinedName"))
		.or_else(|| setup.as_ref().and_then(|d| text(d, "UserDefinedName")));
	let hardware = setup.as_ref().and_then(|d| text(d, "Hardware"));
	let kind = setup.as_ref().and_then(|d| text(d, "Type"));
	let kind = match (hardware.as_deref(), kind.as_deref()) {
		(Some("AirPort"), _) => LinkKind::WiFi,
		(Some("WWAN"), _) | (_, Some("WWAN")) => LinkKind::Cellular,
		(_, Some("PPP" | "IPSec" | "VPN" | "L2TP")) => LinkKind::Vpn,
		_ if tunnel(&interface) => LinkKind::Vpn,
		(Some("Ethernet" | "FireWire" | "Modem"), _) | (_, Some("Ethernet")) => LinkKind::Ethernet,
		_ => LinkKind::Other,
	};
	Some(Primary { interface, kind, label, router })
}

/// [`primary`] from `/proc/net/route`: the up default route with the lowest
/// metric; its interface's kind from `/sys/class/net`.
#[cfg(target_os = "linux")]
fn primary_linux() -> Option<Primary> {
	let routes = std::fs::read_to_string("/proc/net/route").ok()?;
	let (interface, gateway) = default_route(&routes)?;
	let sys = std::path::Path::new("/sys/class/net").join(&interface);
	let kind = if sys.join("wireless").exists() || sys.join("phy80211").exists() {
		LinkKind::WiFi
	} else if tunnel(&interface) {
		LinkKind::Vpn
	} else if interface.starts_with("wwan") || interface.starts_with("rmnet") {
		LinkKind::Cellular
	} else if std::fs::read_to_string(sys.join("type")).is_ok_and(|t| t.trim() == "1") {
		LinkKind::Ethernet
	} else {
		LinkKind::Other
	};
	Some(Primary { interface, kind, label: None, router: gateway.map(IpAddr::V4) })
}

/// The interface and gateway of the up default route with the lowest
/// metric in a `/proc/net/route` table (hex fields in the kernel's byte
/// order).
#[cfg(any(target_os = "linux", test))]
fn default_route(table: &str) -> Option<(String, Option<Ipv4Addr>)> {
	/// `RTF_UP`.
	const UP: u32 = 1;
	table
		.lines()
		.skip(1)
		.filter_map(|line| {
			let f: Vec<&str> = line.split_whitespace().collect();
			let hex = |i: usize| f.get(i).and_then(|v| u32::from_str_radix(v, 16).ok());
			let (dest, gateway, flags) = (hex(1)?, hex(2)?, hex(3)?);
			let metric: u32 = f.get(6)?.parse().ok()?;
			(dest == 0 && flags & UP != 0).then(|| {
				let gateway = (gateway != 0).then(|| Ipv4Addr::from(gateway.to_ne_bytes()));
				(metric, f[0].to_owned(), gateway)
			})
		})
		.min_by_key(|(metric, ..)| *metric)
		.map(|(_, interface, gateway)| (interface, gateway))
}

#[cfg(test)]
mod route_tests {
	use super::*;

	#[test]
	fn default_route_takes_the_lowest_metric() {
		let table = "Iface\tDestination\tGateway \
		             \tFlags\tRefCnt\tUse\tMetric\tMask\neth0\t00000000\t0101A8C0\t0003\t0\t0\t600\\
		             t00000000\nwlan0\t00000000\t0100000A\t0003\t0\t0\t100\t00000000\nwlan0\\
		             t0000000A\t00000000\t0001\t0\t0\t100\t00FFFFFF\n";
		assert_eq!(
			default_route(table),
			Some((String::from("wlan0"), Some(Ipv4Addr::new(10, 0, 0, 1))))
		);
	}
}

#[cfg(test)]
mod link_tests {
	use super::*;

	/// A bridge over hardware is a LAN's; one over virtual ports alone, or
	/// none, is a host's own.
	#[test]
	fn a_bridge_with_no_hardware_behind_it_is_virtual() {
		let sys = tempfile::tempdir().expect("sys");
		for path in [
			"enp3s0/device",
			"veth1",
			"br0/bridge",
			"br0/brif/enp3s0",
			"br0/brif/veth1",
			"docker0/bridge",
			"docker0/brif/veth1",
			"virbr0/bridge",
		] {
			std::fs::create_dir_all(sys.path().join(path)).expect("made");
		}
		let link = |name| bridge_link_in(sys.path(), name);
		assert_eq!(link("br0"), Link::Other);
		assert_eq!(link("enp3s0"), Link::Other);
		assert_eq!(link("docker0"), Link::VirtualBridge);
		assert_eq!(link("virbr0"), Link::VirtualBridge);
	}
}
