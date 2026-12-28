//! Metadata-card fact provider and content sniffer for certificates, keys,
//! PKCS#7 / CMS signatures (`.p7b`, `.p7s`, JAR `.rsa`/`.dsa`/`.ec`), binary
//! Apple property lists (`bplist00`..`bplist17`), `.entitlements` plists and
//! `.mobileprovision` provisioning profiles.
//!
//! All parsers operate strictly on untrusted byte slices with explicit bounds
//! and recursion caps and never panic on truncated or malformed inputs.

use std::{
	borrow::Cow,
	fmt::Write as _,
	io::{self, Cursor},
	net::{Ipv4Addr, Ipv6Addr},
	path::Path,
};

use plist::{
	Value as PlistValue,
	stream::{BinaryReader, Event},
};
use stencil_code::Kind;
use stencil_encoding::base64;
use stencil_sshkey::{
	Curve as SshCurve, Key as SshKey, PrivateKey as SshPrivateKey, PublicKey as SshPublicKey,
};
use x509_parser::{
	certification_request::X509CertificationRequest,
	extensions::{GeneralName, ParsedExtension},
	objects::{oid_registry, oid2sn},
	parse_x509_certificate,
	prelude::FromDer as _,
	public_key::{PublicKey as X509PublicKey, RSAPublicKey},
	time::ASN1Time,
	x509::{AlgorithmIdentifier, SubjectPublicKeyInfo},
};

use crate::facts::{FactProvider, FactRow, FactSheet};

/// Metadata-card fact provider registered in [`crate::facts::PROVIDERS`].
pub const PROVIDER: FactProvider = FactProvider { name: "crypto-plist", extract };

/// Maximum decoded text preview size rendered in `.ed-meta-pre` (512 KiB).
const MAX_PREVIEW_BYTES: usize = 512 * 1024;
/// Bounds the binary reader's eager object table and reference allocations.
const MAX_BINARY_PLIST_BYTES: usize = 8 * 1024 * 1024;
/// Maximum expanded events, including dictionary keys and collection ends.
const MAX_BINARY_PLIST_EVENTS: u64 = 100_000;
/// Maximum nesting of binary plist arrays and dictionaries.
const MAX_BINARY_PLIST_DEPTH: usize = 64;
/// Maximum cumulative decoded bytes in strings, keys and data.
const MAX_BINARY_PLIST_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of PEM blocks scanned in a single file.
const MAX_PEM_BLOCKS: usize = 64;
/// Maximum ASN.1 nesting depth for the defensive BER/DER inspector.
const MAX_ASN1_DEPTH: usize = 16;
/// Maximum concatenated BER constructed `OCTET STRING` size (4 MiB).
const MAX_OCTET_CONCAT: usize = 4 * 1024 * 1024;
/// Maximum number of SAN entries formatted inline before summarizing the rest.
const MAX_INLINE_SANS: usize = 16;
/// Maximum number of entitlement keys listed inline before summarizing.
const MAX_INLINE_ENTITLEMENTS: usize = 12;

/// Sniffs binary Apple plists (`bplist00`..`bplist17`), DER/BER PKCS#7
/// `SignedData` containers (e.g. `.p7b`, `.p7s`, JAR `META-INF/*.RSA`/`.DSA`/
/// `.EC`), and PEM-armored certificates, CSRs and OpenSSH private keys so they
/// open on a metadata card regardless of filename (e.g. `Info.plist`,
/// `id_ed25519`, `id_rsa`).
pub fn sniff_magic(_path: &Path, head: &[u8]) -> Option<Kind> {
	if is_binary_plist(head) || is_der_pkcs7_signed_data_prefix(head) {
		return Some(Kind::Unsupported);
	}
	let text = head
		.strip_prefix(b"\xef\xbb\xbf")
		.unwrap_or(head)
		.trim_ascii_start();
	const PEM_PREFIXES: &[&[u8]] = &[
		b"-----BEGIN CERTIFICATE-----",
		b"-----BEGIN X509 CERTIFICATE-----",
		b"-----BEGIN TRUSTED CERTIFICATE-----",
		b"-----BEGIN CERTIFICATE REQUEST-----",
		b"-----BEGIN NEW CERTIFICATE REQUEST-----",
		b"-----BEGIN OPENSSH PRIVATE KEY-----",
	];
	if PEM_PREFIXES.iter().any(|prefix| text.starts_with(prefix)) {
		return Some(Kind::Unsupported);
	}
	None
}

/// Extracts a [`FactSheet`] for certificates, CSRs, PKCS#12 archives, PKCS#7 /
/// CMS signatures, OpenSSH keys, binary Apple plists, `.entitlements` plists
/// and `.mobileprovision` profiles.
pub fn extract(path: &Path, bytes: &[u8]) -> Option<FactSheet> {
	if bytes.is_empty() {
		return None;
	}
	let ext = path
		.extension()
		.and_then(|e| e.to_str())
		.map(str::to_ascii_lowercase);
	// 1. Binary Apple property list (`bplist00`..`bplist17`), including binary
	//    `.entitlements`.
	if is_binary_plist(bytes) {
		return extract_binary_plist(bytes, ext.as_deref() == Some("entitlements"));
	}
	// 1b. XML `.entitlements` property list (keep XML `.plist` untouched so it
	//     remains in Code mode).
	if ext.as_deref() == Some("entitlements")
		&& let Some(sheet) = extract_xml_entitlements(bytes)
	{
		return Some(sheet);
	}
	// 2. Apple provisioning profiles (`.mobileprovision` / `.provisionprofile`).
	if matches!(ext.as_deref(), Some("mobileprovision" | "provisionprofile")) {
		return extract_mobileprovision(bytes, false);
	}
	if bytes.first() == Some(&0x30)
		&& let Some(sheet) = extract_mobileprovision(bytes, true)
	{
		return Some(sheet);
	}
	// 3. PEM-armored certificates, CSRs, PKCS#7, OpenSSH and PKCS#1/PKCS#8 keys.
	if find_subslice(bytes, b"-----BEGIN ").is_some()
		&& let Some(sheet) = extract_pem(bytes)
	{
		return Some(sheet);
	}
	// 4. OpenSSH one-line public keys (`.pub` or key text).
	if let Some(sheet) = extract_openssh_public_key(bytes) {
		return Some(sheet);
	}
	// 5. Binary ASN.1 DER / BER containers (PKCS#12, X.509 cert, CSR, PKCS#7).
	if bytes.first() == Some(&0x30) {
		if let Some(sheet) = extract_pkcs12(bytes) {
			return Some(sheet);
		}
		if let Some(sheet) = extract_der_certificate(bytes) {
			return Some(sheet);
		}
		if let Some(sheet) = extract_der_csr(bytes) {
			return Some(sheet);
		}
		if let Some(sheet) = extract_pkcs7(bytes, ext.as_deref()) {
			return Some(sheet);
		}
	}
	None
}

/// Returns whether `head` begins with an ASN.1 DER/BER PKCS#7 `SignedData`
/// `ContentInfo` prefix (`SEQUENCE { OID 1.2.840.113549.1.7.2, ... }`),
/// matching `.p7b`/`.p7s` bundles and JAR `META-INF/*.RSA`/`.DSA`/`.EC`
/// signature files even when the full file exceeds the sniff window.
fn is_der_pkcs7_signed_data_prefix(head: &[u8]) -> bool {
	if head.first() != Some(&0x30) || head.len() < 13 {
		return false;
	}
	let len_byte = head[1];
	let content_start = if len_byte <= 0x80 {
		2
	} else {
		let count = usize::from(len_byte & 0x7f);
		if count == 0 || count > 4 {
			return false;
		}
		2 + count
	};
	// OID 1.2.840.113549.1.7.2 (`pkcs7-signedData`).
	const SIGNED_DATA_OID_TLV: &[u8] =
		&[0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
	head
		.get(content_start..)
		.is_some_and(|rest| rest.starts_with(SIGNED_DATA_OID_TLV))
}

/// Returns whether `bytes` starts with an Apple binary plist header
/// (`bplistXX`) and is at least as long as a valid binary plist trailer (32
/// bytes).
fn is_binary_plist(bytes: &[u8]) -> bool {
	bytes.len() >= 32
		&& bytes.starts_with(b"bplist")
		&& bytes[6].is_ascii_digit()
		&& bytes[7].is_ascii_digit()
}

/// Finds the first occurrence of `needle` inside `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	if needle.is_empty() || needle.len() > haystack.len() {
		return None;
	}
	let first = needle[0];
	let mut offset = 0;
	let limit = haystack.len() - needle.len();
	while offset <= limit {
		let rel = memchr::memchr(first, &haystack[offset..=limit])?;
		let pos = offset + rel;
		if haystack[pos..].starts_with(needle) {
			return Some(pos);
		}
		offset = pos + 1;
	}
	None
}

/// Pushes a [`FactRow`] onto `rows`.
fn push_row(rows: &mut Vec<FactRow>, label: &str, value: impl Into<String>) {
	let value = value.into();
	if !value.is_empty() {
		rows.push(FactRow { label: label.to_owned(), value });
	}
}

// ---------------------------------------------------------------------------
// Binary Apple Plist & `.mobileprovision`
// ---------------------------------------------------------------------------

/// `io::Write` sink that caps stored bytes at [`MAX_PREVIEW_BYTES`] so huge
/// plists cannot cause unbounded allocations when formatted to XML.
struct LimitedWriter {
	buf:       Vec<u8>,
	limit:     usize,
	truncated: bool,
}

impl LimitedWriter {
	fn new(limit: usize) -> Self {
		Self { buf: Vec::with_capacity(limit.min(8192)), limit, truncated: false }
	}

	fn into_string(mut self) -> String {
		if self.truncated {
			let mut end = self.buf.len();
			let floor = end.saturating_sub(4);
			while end > floor && std::str::from_utf8(&self.buf[..end]).is_err() {
				end -= 1;
			}
			self.buf.truncate(end);
		}
		let mut text = String::from_utf8(self.buf)
			.unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
		if self.truncated {
			text.push_str("\n… (truncated)");
		}
		text
	}
}

impl io::Write for LimitedWriter {
	fn write(&mut self, data: &[u8]) -> io::Result<usize> {
		if self.buf.len() < self.limit {
			let avail = self.limit - self.buf.len();
			let take = avail.min(data.len());
			self.buf.extend_from_slice(&data[..take]);
			if take < data.len() {
				self.truncated = true;
			}
		} else if !data.is_empty() {
			self.truncated = true;
		}
		Ok(data.len())
	}

	fn flush(&mut self) -> io::Result<()> {
		Ok(())
	}
}

/// Formats `value` as pretty XML plist capped at [`MAX_PREVIEW_BYTES`].
fn plist_to_xml_preview(value: &PlistValue) -> Option<String> {
	let mut writer = LimitedWriter::new(MAX_PREVIEW_BYTES);
	value.to_writer_xml(&mut writer).ok()?;
	Some(writer.into_string())
}

/// Returns the human-readable type label for a plist root value.
const fn plist_value_kind(value: &PlistValue) -> &'static str {
	match value {
		PlistValue::Dictionary(_) => "Dictionary",
		PlistValue::Array(_) => "Array",
		PlistValue::String(_) => "String",
		PlistValue::Data(_) => "Data",
		PlistValue::Date(_) => "Date",
		PlistValue::Real(_) => "Real",
		PlistValue::Integer(_) => "Integer",
		PlistValue::Boolean(_) => "Boolean",
		PlistValue::Uid(_) => "UID",
		_ => "Unknown",
	}
}

/// Formats up to [`MAX_INLINE_ENTITLEMENTS`] entitlement dictionary keys as a
/// comma-separated summary string.
fn format_entitlement_keys(dict: &plist::Dictionary) -> Option<String> {
	if dict.is_empty() {
		return None;
	}
	let keys: Vec<&str> = dict
		.keys()
		.take(MAX_INLINE_ENTITLEMENTS)
		.map(String::as_str)
		.collect();
	let mut summary = keys.join(", ");
	if dict.len() > MAX_INLINE_ENTITLEMENTS {
		let extra = dict.len() - MAX_INLINE_ENTITLEMENTS;
		let _ = write!(summary, " (+{extra} more)");
	}
	Some(summary)
}

fn parse_binary_plist(bytes: &[u8]) -> Option<PlistValue> {
	if bytes.len() > MAX_BINARY_PLIST_BYTES {
		return None;
	}

	let mut depth = 0;
	let mut events_left = MAX_BINARY_PLIST_EVENTS - 1; // Root event.
	let mut payload_left = MAX_BINARY_PLIST_PAYLOAD_BYTES;
	let events = BinaryReader::new(Cursor::new(bytes)).map_while(|event| {
		let Ok(event) = event else { return Some(event) };
		match &event {
			Event::StartArray(len) | Event::StartDictionary(len) => {
				depth += 1;
				if depth > MAX_BINARY_PLIST_DEPTH {
					return None;
				}
				// Charge children and the closing event before the builder reserves
				// space for this collection. Count each occurrence of a shared
				// object.
				let len = (*len)?;
				let children = if matches!(event, Event::StartDictionary(_)) {
					len.checked_mul(2)?
				} else {
					len
				};
				events_left = events_left.checked_sub(children.checked_add(1)?)?;
			},
			Event::EndCollection => depth -= 1,
			Event::String(text) => payload_left = payload_left.checked_sub(text.len())?,
			Event::Data(data) => payload_left = payload_left.checked_sub(data.len())?,
			_ => {},
		}
		Some(Ok(event))
	});

	// BinaryReader emits exactly one root. Cutting it short leaves no complete
	// root for the builder, even if the cutoff falls on the first or last event.
	PlistValue::from_events(events).ok()
}

/// Decodes a binary Apple plist (or binary `.entitlements` file) into summary
/// facts plus XML `text_preview`.
fn extract_binary_plist(bytes: &[u8], is_entitlements: bool) -> Option<FactSheet> {
	let value = parse_binary_plist(bytes)?;
	let version = std::str::from_utf8(&bytes[..8]).unwrap_or("bplist");
	let mut rows = Vec::new();
	push_row(&mut rows, "Format", version);
	push_row(&mut rows, "Root Type", plist_value_kind(&value));
	match &value {
		PlistValue::Dictionary(dict) => {
			push_row(&mut rows, "Keys", dict.len().to_string());
			if is_entitlements {
				if let Some(app_id) = dict
					.get("application-identifier")
					.or_else(|| dict.get("com.apple.application-identifier"))
					.and_then(PlistValue::as_string)
				{
					push_row(&mut rows, "App ID", app_id);
				}
				if let Some(summary) = format_entitlement_keys(dict) {
					push_row(&mut rows, "Entitlements", summary);
				}
			}
			if let Some(bundle_id) = dict
				.get("CFBundleIdentifier")
				.and_then(PlistValue::as_string)
			{
				push_row(&mut rows, "Bundle ID", bundle_id);
			}
			if let Some(short_ver) = dict
				.get("CFBundleShortVersionString")
				.and_then(PlistValue::as_string)
			{
				push_row(&mut rows, "Version", short_ver);
			}
		},
		PlistValue::Array(items) => {
			push_row(&mut rows, "Items", items.len().to_string());
		},
		PlistValue::Data(data) => {
			push_row(&mut rows, "Bytes", data.len().to_string());
		},
		_ => {},
	}
	let text_preview = plist_to_xml_preview(&value);
	let (kind, note) = if is_entitlements {
		(
			format!("Apple Entitlements ({version})"),
			String::from("Decoded from binary entitlements property list."),
		)
	} else {
		(
			format!("Binary Property List ({version})"),
			String::from("Decoded from binary property list."),
		)
	};
	Some(FactSheet {
		kind: Some(kind),
		note: Some(note),
		rows,
		cover: None,
		text_preview,
		executable: false,
	})
}

/// Decodes an XML `.entitlements` Apple property list into a key summary plus
/// XML `text_preview`.
fn extract_xml_entitlements(bytes: &[u8]) -> Option<FactSheet> {
	let trimmed = bytes
		.strip_prefix(b"\xef\xbb\xbf")
		.unwrap_or(bytes)
		.trim_ascii_start();
	find_subslice(trimmed, b"<plist")?;
	let value = PlistValue::from_reader_xml(Cursor::new(trimmed)).ok()?;
	let mut rows = Vec::new();
	push_row(&mut rows, "Format", "XML");
	push_row(&mut rows, "Root Type", plist_value_kind(&value));
	match &value {
		PlistValue::Dictionary(dict) => {
			push_row(&mut rows, "Keys", dict.len().to_string());
			if let Some(app_id) = dict
				.get("application-identifier")
				.or_else(|| dict.get("com.apple.application-identifier"))
				.and_then(PlistValue::as_string)
			{
				push_row(&mut rows, "App ID", app_id);
			}
			if let Some(summary) = format_entitlement_keys(dict) {
				push_row(&mut rows, "Entitlements", summary);
			}
		},
		PlistValue::Array(items) => {
			push_row(&mut rows, "Items", items.len().to_string());
		},
		_ => {},
	}
	let text_preview = plist_to_xml_preview(&value);
	Some(FactSheet {
		kind: Some(String::from("Apple Entitlements")),
		note: Some(String::from("Decoded entitlements property list.")),
		rows,
		cover: None,
		text_preview,
		executable: false,
	})
}

/// Extracts facts and full XML plist from an Apple `.mobileprovision` CMS
/// envelope. When `require_profile_keys` is true (content-only probe without a
/// `.mobileprovision` extension), requires provisioning-profile keys to avoid
/// false positives on arbitrary CMS files containing XML.
fn extract_mobileprovision(bytes: &[u8], require_profile_keys: bool) -> Option<FactSheet> {
	let plist_start = find_subslice(bytes, b"<plist")?;
	let tail = &bytes[plist_start..];
	let plist_end_rel = find_subslice(tail, b"</plist>")?;
	let plist_end = plist_start + plist_end_rel + b"</plist>".len();

	// Prefer including the preceding `<?xml` declaration when close to `<plist`.
	let xml_search_start = plist_start.saturating_sub(256);
	let xml_start = find_subslice(&bytes[xml_search_start..plist_start], b"<?xml")
		.map_or(plist_start, |rel| xml_search_start + rel);

	let value = PlistValue::from_reader_xml(Cursor::new(&bytes[xml_start..plist_end]))
		.or_else(|_| PlistValue::from_reader_xml(Cursor::new(&bytes[plist_start..plist_end])))
		.ok()?;
	let dict = value.as_dictionary()?;

	if require_profile_keys {
		let has_profile_marker = dict.contains_key("UUID")
			&& (dict.contains_key("TeamIdentifier")
				|| dict.contains_key("AppIDName")
				|| dict.contains_key("Entitlements"));
		if !has_profile_marker {
			return None;
		}
	}

	let mut rows = Vec::new();
	if let Some(name) = dict.get("Name").and_then(PlistValue::as_string) {
		push_row(&mut rows, "Name", name);
	}
	let ent_dict = dict.get("Entitlements").and_then(PlistValue::as_dictionary);
	let ent_app_id = ent_dict.and_then(|e| {
		e.get("application-identifier")
			.or_else(|| e.get("com.apple.application-identifier"))
			.and_then(PlistValue::as_string)
	});
	let app_id_name = dict.get("AppIDName").and_then(PlistValue::as_string);
	match (ent_app_id, app_id_name) {
		(Some(id), Some(name)) if id != name => {
			push_row(&mut rows, "App ID", format!("{id} ({name})"));
		},
		(Some(id), _) => push_row(&mut rows, "App ID", id),
		(None, Some(name)) => push_row(&mut rows, "App ID", name),
		(None, None) => {},
	}
	if let Some(team) = dict.get("TeamName").and_then(PlistValue::as_string) {
		push_row(&mut rows, "Team", team);
	}
	if let Some(team_id) = dict.get("TeamIdentifier") {
		if let Some(items) = team_id.as_array() {
			let joined: Vec<&str> = items.iter().filter_map(PlistValue::as_string).collect();
			if !joined.is_empty() {
				push_row(&mut rows, "Team ID", joined.join(", "));
			}
		} else if let Some(single) = team_id.as_string() {
			push_row(&mut rows, "Team ID", single);
		}
	}
	if let Some(uuid) = dict.get("UUID").and_then(PlistValue::as_string) {
		push_row(&mut rows, "UUID", uuid);
	}
	if let Some(created) = dict.get("CreationDate").and_then(PlistValue::as_date) {
		push_row(&mut rows, "Created", created.to_xml_format());
	}
	if let Some(expires) = dict.get("ExpirationDate").and_then(PlistValue::as_date) {
		push_row(&mut rows, "Expires", expires.to_xml_format());
	}
	if dict
		.get("ProvisionsAllDevices")
		.and_then(PlistValue::as_boolean)
		== Some(true)
	{
		push_row(&mut rows, "Devices", "All devices");
	} else if let Some(devices) = dict
		.get("ProvisionedDevices")
		.and_then(PlistValue::as_array)
	{
		let count = devices.len();
		let suffix = if count == 1 { "device" } else { "devices" };
		push_row(&mut rows, "Devices", format!("{count} {suffix}"));
	}
	if let Some(platforms) = dict.get("Platform").and_then(PlistValue::as_array) {
		let names: Vec<&str> = platforms.iter().filter_map(PlistValue::as_string).collect();
		if !names.is_empty() {
			push_row(&mut rows, "Platform", names.join(", "));
		}
	}
	if let Some(ent) = ent_dict
		&& let Some(summary) = format_entitlement_keys(ent)
	{
		push_row(&mut rows, "Entitlements", summary);
	}

	let text_preview = plist_to_xml_preview(&value);
	Some(FactSheet {
		kind: Some(String::from("Apple Provisioning Profile")),
		note: Some(String::from("Embedded provisioning profile property list.")),
		rows,
		cover: None,
		text_preview,
		executable: false,
	})
}

// ---------------------------------------------------------------------------
// PEM Scanner & Dispatch
// ---------------------------------------------------------------------------

/// One decoded PEM block, preserving optional RFC 1421 `Proc-Type`/`DEK-Info`
/// encryption headers found in legacy private keys.
struct PemBlock {
	label:     String,
	der:       Vec<u8>,
	proc_type: Option<String>,
	dek_info:  Option<String>,
}

/// Scans `bytes` for `-----BEGIN <LABEL>-----` .. `-----END <LABEL>-----`
/// blocks, decoding each base64 body defensively.
fn parse_pem_blocks(bytes: &[u8]) -> Vec<PemBlock> {
	let Ok(text) = std::str::from_utf8(bytes) else {
		return Vec::new();
	};
	let mut blocks = Vec::new();
	let mut lines = text.lines();
	while blocks.len() < MAX_PEM_BLOCKS {
		let Some(line) = lines.next() else {
			break;
		};
		let trimmed = line.trim();
		let Some(rest) = trimmed.strip_prefix("-----BEGIN ") else {
			continue;
		};
		let Some(label) = rest.strip_suffix("-----") else {
			continue;
		};
		let label = label.trim();
		if label.is_empty() || label.contains("-----") {
			continue;
		}
		let expected_end = format!("-----END {label}-----");
		let mut body = Vec::new();
		let mut proc_type = None;
		let mut dek_info = None;
		let mut closed = false;
		for inner in lines.by_ref() {
			let t = inner.trim();
			if t == expected_end {
				closed = true;
				break;
			}
			if t.is_empty() {
				continue;
			}
			// Legacy RFC 1421 headers before the base64 body.
			if body.is_empty()
				&& let Some((key, val)) = t.split_once(':')
			{
				if key.eq_ignore_ascii_case("Proc-Type") {
					proc_type = Some(val.trim().to_owned());
					continue;
				}
				if key.eq_ignore_ascii_case("DEK-Info") {
					dek_info = Some(val.trim().to_owned());
					continue;
				}
			}
			body.extend_from_slice(t.as_bytes());
		}
		if !closed || body.is_empty() {
			continue;
		}
		let Ok(der) = base64::decode_forgiving(&body) else {
			continue;
		};
		if der.is_empty() {
			continue;
		}
		blocks.push(PemBlock { label: label.to_owned(), der, proc_type, dek_info });
	}
	blocks
}

/// Dispatches decoded PEM blocks to certificate, CSR, OpenSSH, PKCS#7 or key
/// fact extractors.
fn extract_pem(bytes: &[u8]) -> Option<FactSheet> {
	let blocks = parse_pem_blocks(bytes);
	if blocks.is_empty() {
		return None;
	}
	// OpenSSH private key block.
	if let Some(ssh) = blocks.iter().find(|b| b.label == "OPENSSH PRIVATE KEY") {
		let text = std::str::from_utf8(bytes).ok()?;
		return extract_openssh_private_key(text, &ssh.der);
	}
	// X.509 certificate(s) (single cert or multi-cert chain / bundle).
	let cert_blocks: Vec<&PemBlock> = blocks
		.iter()
		.filter(|b| {
			matches!(b.label.as_str(), "CERTIFICATE" | "X509 CERTIFICATE" | "TRUSTED CERTIFICATE")
		})
		.collect();
	if !cert_blocks.is_empty() {
		return extract_pem_certificates(&cert_blocks, &blocks);
	}
	// Certificate signing request (CSR).
	if let Some(csr) = blocks
		.iter()
		.find(|b| matches!(b.label.as_str(), "CERTIFICATE REQUEST" | "NEW CERTIFICATE REQUEST"))
	{
		return extract_der_csr(&csr.der);
	}
	// PKCS#7 / CMS bundle.
	if let Some(p7) = blocks
		.iter()
		.find(|b| matches!(b.label.as_str(), "PKCS7" | "CMS"))
	{
		return extract_pkcs7(&p7.der, None);
	}
	// Public key PEM blocks.
	if let Some(pub_block) = blocks.iter().find(|b| b.label == "PUBLIC KEY") {
		return extract_pem_spki(&pub_block.der);
	}
	if let Some(rsa_pub) = blocks.iter().find(|b| b.label == "RSA PUBLIC KEY") {
		return extract_pem_rsa_public_key(&rsa_pub.der);
	}
	// Private key PEM blocks (PKCS#8, PKCS#1, SEC1).
	if let Some(priv_block) = blocks.iter().find(|b| {
		matches!(
			b.label.as_str(),
			"PRIVATE KEY"
				| "ENCRYPTED PRIVATE KEY"
				| "RSA PRIVATE KEY"
				| "EC PRIVATE KEY"
				| "DSA PRIVATE KEY"
		)
	}) {
		return extract_pem_private_key(priv_block);
	}
	None
}

// ---------------------------------------------------------------------------
// X.509 Certificates & CSRs
// ---------------------------------------------------------------------------

/// Extracts facts from one or more PEM-encoded X.509 certificates.
fn extract_pem_certificates(
	cert_blocks: &[&PemBlock],
	all_blocks: &[PemBlock],
) -> Option<FactSheet> {
	let mut valid_count = 0usize;
	let mut first_sheet: Option<FactSheet> = None;
	for block in cert_blocks {
		if let Some(sheet) = extract_der_certificate(&block.der) {
			valid_count += 1;
			if first_sheet.is_none() {
				first_sheet = Some(sheet);
			}
		}
	}
	let mut sheet = first_sheet?;
	if valid_count > 1 {
		sheet.kind = Some(String::from("X.509 Certificate Chain"));
		push_row(&mut sheet.rows, "Chain", format!("{valid_count} certificates"));
	}
	let has_private_key = all_blocks.iter().any(|b| b.label.contains("PRIVATE KEY"));
	if has_private_key {
		push_row(&mut sheet.rows, "Private Key", "Included in PEM bundle");
	}
	Some(sheet)
}

/// Extracts facts from a single DER-encoded X.509 certificate.
fn extract_der_certificate(bytes: &[u8]) -> Option<FactSheet> {
	let (rem, cert) = parse_x509_certificate(bytes).ok()?;
	if !rem.is_empty() {
		return None;
	}
	let mut rows = Vec::new();
	let subject = cert.subject().to_string();
	let issuer = cert.issuer().to_string();
	push_row(
		&mut rows,
		"Subject",
		if subject.is_empty() {
			"(empty)"
		} else {
			&subject
		},
	);
	push_row(
		&mut rows,
		"Issuer",
		if issuer.is_empty() {
			"(empty)"
		} else {
			&issuer
		},
	);
	push_row(&mut rows, "Serial", cert.tbs_certificate.raw_serial_as_string().to_uppercase());
	push_row(&mut rows, "Not Before", format_asn1_time(&cert.validity().not_before));
	push_row(&mut rows, "Not After", format_asn1_time(&cert.validity().not_after));
	push_row(&mut rows, "Signature Algorithm", format_algorithm_oid(&cert.signature_algorithm));
	push_row(&mut rows, "Public Key", format_spki(cert.public_key()));

	if let Ok(Some(san)) = cert.subject_alternative_name()
		&& let Some(formatted) = format_general_names(&san.value.general_names)
	{
		push_row(&mut rows, "SANs", formatted);
	}
	if let Ok(Some(ku)) = cert.key_usage() {
		let usage = ku.value.to_string();
		if !usage.is_empty() {
			push_row(&mut rows, "Key Usage", usage);
		}
	}
	if let Ok(Some(eku)) = cert.extended_key_usage() {
		let eku_str = format_extended_key_usage(eku.value);
		if !eku_str.is_empty() {
			push_row(&mut rows, "Extended Key Usage", eku_str);
		}
	}
	let ca_value = match cert.basic_constraints() {
		Ok(Some(bc)) if bc.value.ca => match bc.value.path_len_constraint {
			Some(len) => format!("Yes (pathlen:{len})"),
			None => String::from("Yes"),
		},
		_ => String::from("No"),
	};
	push_row(&mut rows, "CA", ca_value);
	push_row(&mut rows, "SHA-256", format_colon_hex(&sha256(cert.as_raw())));

	Some(FactSheet {
		kind: Some(String::from("X.509 Certificate")),
		note: None,
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Extracts facts from a DER-encoded PKCS#10 Certificate Signing Request.
fn extract_der_csr(bytes: &[u8]) -> Option<FactSheet> {
	let (rem, csr) = X509CertificationRequest::from_der(bytes).ok()?;
	if !rem.is_empty() {
		return None;
	}
	let mut rows = Vec::new();
	let subject = csr.certification_request_info.subject.to_string();
	push_row(
		&mut rows,
		"Subject",
		if subject.is_empty() {
			"(empty)"
		} else {
			&subject
		},
	);
	push_row(&mut rows, "Public Key", format_spki(&csr.certification_request_info.subject_pki));
	push_row(&mut rows, "Signature Algorithm", format_algorithm_oid(&csr.signature_algorithm));

	if let Some(exts) = csr.requested_extensions() {
		for ext in exts {
			match ext {
				ParsedExtension::SubjectAlternativeName(san) => {
					if let Some(formatted) = format_general_names(&san.general_names) {
						push_row(&mut rows, "SANs", formatted);
					}
				},
				ParsedExtension::KeyUsage(ku) => {
					let usage = ku.to_string();
					if !usage.is_empty() {
						push_row(&mut rows, "Key Usage", usage);
					}
				},
				_ => {},
			}
		}
	}
	push_row(&mut rows, "SHA-256", format_colon_hex(&sha256(csr.as_raw())));

	Some(FactSheet {
		kind: Some(String::from("Certificate Signing Request (CSR)")),
		note: None,
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Extracts facts from a DER-encoded `SubjectPublicKeyInfo` (`PUBLIC KEY` PEM).
fn extract_pem_spki(der: &[u8]) -> Option<FactSheet> {
	let (rem, spki) = SubjectPublicKeyInfo::from_der(der).ok()?;
	if !rem.is_empty() {
		return None;
	}
	let mut rows = Vec::new();
	push_row(&mut rows, "Public Key", format_spki(&spki));
	push_row(&mut rows, "SHA-256", format_colon_hex(&sha256(der)));
	Some(FactSheet {
		kind: Some(String::from("Public Key (PEM)")),
		note: None,
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Extracts facts from a PKCS#1 `RSA PUBLIC KEY` PEM block.
fn extract_pem_rsa_public_key(der: &[u8]) -> Option<FactSheet> {
	let (rem, rsa) = RSAPublicKey::from_der(der).ok()?;
	if !rem.is_empty() {
		return None;
	}
	let bits = unsigned_int_bits(rsa.modulus);
	let mut rows = Vec::new();
	push_row(
		&mut rows,
		"Public Key",
		if bits > 0 {
			format!("RSA ({bits} bits)")
		} else {
			String::from("RSA")
		},
	);
	push_row(&mut rows, "SHA-256", format_colon_hex(&sha256(der)));
	Some(FactSheet {
		kind: Some(String::from("RSA Public Key (PKCS#1)")),
		note: None,
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Extracts non-secret metadata from a PEM private key (PKCS#8, PKCS#1, SEC1).
fn extract_pem_private_key(block: &PemBlock) -> Option<FactSheet> {
	let mut rows = Vec::new();
	let kind = match block.label.as_str() {
		"ENCRYPTED PRIVATE KEY" => {
			push_row(&mut rows, "Format", "PKCS#8");
			let alg = parse_pkcs8_encrypted_algorithm(&block.der);
			push_row(
				&mut rows,
				"Encryption",
				alg.map_or_else(|| String::from("Encrypted"), |a| format!("Encrypted ({a})")),
			);
			"Encrypted Private Key (PKCS#8)"
		},
		"PRIVATE KEY" => {
			push_row(&mut rows, "Format", "PKCS#8");
			if let Some(alg) = parse_pkcs8_unencrypted_algorithm(&block.der) {
				push_row(&mut rows, "Algorithm", alg);
			}
			push_row(&mut rows, "Encryption", "Unencrypted");
			"Private Key (PKCS#8)"
		},
		"RSA PRIVATE KEY" => {
			push_row(&mut rows, "Format", "PKCS#1");
			let encrypted = block
				.proc_type
				.as_deref()
				.is_some_and(|p| p.to_ascii_uppercase().contains("ENCRYPTED"));
			if encrypted {
				let cipher = block
					.dek_info
					.as_deref()
					.and_then(|d| d.split(',').next())
					.map(str::trim);
				push_row(
					&mut rows,
					"Encryption",
					cipher.map_or_else(|| String::from("Encrypted"), |c| format!("Encrypted ({c})")),
				);
			} else {
				if let Some(bits) = parse_pkcs1_rsa_private_bits(&block.der) {
					push_row(&mut rows, "Key Size", format!("RSA ({bits} bits)"));
				} else {
					push_row(&mut rows, "Algorithm", "RSA");
				}
				push_row(&mut rows, "Encryption", "Unencrypted");
			}
			"RSA Private Key (PKCS#1)"
		},
		"EC PRIVATE KEY" => {
			push_row(&mut rows, "Format", "SEC1");
			let encrypted = block
				.proc_type
				.as_deref()
				.is_some_and(|p| p.to_ascii_uppercase().contains("ENCRYPTED"));
			if encrypted {
				let cipher = block
					.dek_info
					.as_deref()
					.and_then(|d| d.split(',').next())
					.map(str::trim);
				push_row(
					&mut rows,
					"Encryption",
					cipher.map_or_else(|| String::from("Encrypted"), |c| format!("Encrypted ({c})")),
				);
			} else {
				let curve = parse_sec1_ec_curve(&block.der);
				push_row(
					&mut rows,
					"Algorithm",
					curve.map_or_else(|| String::from("EC"), |c| format!("EC ({c})")),
				);
				push_row(&mut rows, "Encryption", "Unencrypted");
			}
			"EC Private Key (SEC1)"
		},
		"DSA PRIVATE KEY" => {
			push_row(&mut rows, "Algorithm", "DSA");
			let encrypted = block
				.proc_type
				.as_deref()
				.is_some_and(|p| p.to_ascii_uppercase().contains("ENCRYPTED"));
			push_row(
				&mut rows,
				"Encryption",
				if encrypted {
					"Encrypted"
				} else {
					"Unencrypted"
				},
			);
			"DSA Private Key"
		},
		_ => return None,
	};
	Some(FactSheet {
		kind: Some(String::from(kind)),
		note: Some(String::from("Private key material is not displayed.")),
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Formats an X.509 `SubjectPublicKeyInfo` as `"Algorithm (N bits)"`.
fn format_spki(spki: &SubjectPublicKeyInfo<'_>) -> String {
	let oid_str = spki.algorithm.algorithm.to_id_string();
	match oid_str.as_str() {
		"1.3.101.112" => return String::from("Ed25519 (256 bits)"),
		"1.3.101.113" => return String::from("Ed448 (448 bits)"),
		"1.3.101.110" => return String::from("X25519 (256 bits)"),
		"1.3.101.111" => return String::from("X448 (448 bits)"),
		_ => {},
	}
	if let Ok(parsed) = spki.parsed() {
		match parsed {
			X509PublicKey::RSA(rsa) => {
				let bits = unsigned_int_bits(rsa.modulus);
				return if bits > 0 {
					format!("RSA ({bits} bits)")
				} else {
					String::from("RSA")
				};
			},
			X509PublicKey::EC(ec) => {
				let curve_oid = spki
					.algorithm
					.parameters
					.as_ref()
					.and_then(|p| p.as_oid().ok())
					.map(|o| o.to_id_string());
				let curve_label = curve_oid.as_deref().and_then(friendly_curve_oid);
				let bits = ec.key_size();
				return match (curve_label, bits) {
					(Some(curve), b) if b > 0 => format!("EC {curve} ({b} bits)"),
					(Some(curve), _) => format!("EC {curve}"),
					(None, b) if b > 0 => format!("EC ({b} bits)"),
					(None, _) => String::from("EC"),
				};
			},
			X509PublicKey::DSA(y) => {
				let bits = unsigned_int_bits(y);
				return if bits > 0 {
					format!("DSA ({bits} bits)")
				} else {
					String::from("DSA")
				};
			},
			X509PublicKey::GostR3410(_) | X509PublicKey::GostR3410_2012(_) => {
				return String::from("GOST R 34.10");
			},
			X509PublicKey::Unknown(_) => {},
		}
	}
	friendly_oid_str(&oid_str)
}

/// Formats an X.509 `AlgorithmIdentifier` OID into a friendly name.
fn format_algorithm_oid(alg: &AlgorithmIdentifier<'_>) -> String {
	let id = alg.algorithm.to_id_string();
	if let Some(name) = friendly_algorithm_oid(&id) {
		return name.to_owned();
	}
	oid2sn(&alg.algorithm, oid_registry()).map_or(id, str::to_owned)
}

/// Maps common cryptographic algorithm OIDs to crisp display labels.
fn friendly_algorithm_oid(oid: &str) -> Option<&'static str> {
	Some(match oid {
		"1.2.840.113549.1.1.1" => "RSA",
		"1.2.840.113549.1.1.4" => "MD5 with RSA",
		"1.2.840.113549.1.1.5" => "SHA-1 with RSA",
		"1.2.840.113549.1.1.10" => "RSA-PSS",
		"1.2.840.113549.1.1.11" => "SHA-256 with RSA",
		"1.2.840.113549.1.1.12" => "SHA-384 with RSA",
		"1.2.840.113549.1.1.13" => "SHA-512 with RSA",
		"1.2.840.113549.1.1.14" => "SHA-224 with RSA",
		"1.2.840.10045.2.1" => "EC",
		"1.2.840.10045.4.1" => "ECDSA with SHA-1",
		"1.2.840.10045.4.3.2" => "ECDSA with SHA-256",
		"1.2.840.10045.4.3.3" => "ECDSA with SHA-384",
		"1.2.840.10045.4.3.4" => "ECDSA with SHA-512",
		"1.2.840.10040.4.1" => "DSA",
		"1.2.840.10040.4.3" => "DSA with SHA-1",
		"2.16.840.1.101.3.4.3.2" => "DSA with SHA-256",
		"1.3.101.110" => "X25519",
		"1.3.101.111" => "X448",
		"1.3.101.112" => "Ed25519",
		"1.3.101.113" => "Ed448",
		"1.3.14.3.2.26" => "SHA-1",
		"2.16.840.1.101.3.4.2.1" => "SHA-256",
		"2.16.840.1.101.3.4.2.2" => "SHA-384",
		"2.16.840.1.101.3.4.2.3" => "SHA-512",
		"2.16.840.1.101.3.4.2.4" => "SHA-224",
		"1.2.840.113549.2.5" => "MD5",
		"1.2.840.113549.1.5.13" => "PBES2",
		"1.2.840.113549.1.12.1.1" => "PBE-SHA1-RC4-128",
		"1.2.840.113549.1.12.1.2" => "PBE-SHA1-RC4-40",
		"1.2.840.113549.1.12.1.3" => "PBE-SHA1-3DES",
		"1.2.840.113549.1.12.1.4" => "PBE-SHA1-2DES",
		"1.2.840.113549.1.12.1.5" => "PBE-SHA1-RC2-128",
		"1.2.840.113549.1.12.1.6" => "PBE-SHA1-RC2-40",
		"2.16.840.1.101.3.4.1.2" => "AES-128-CBC",
		"2.16.840.1.101.3.4.1.42" => "AES-256-CBC",
		_ => return None,
	})
}

/// Maps elliptic curve OIDs to short curve names.
fn friendly_curve_oid(oid: &str) -> Option<&'static str> {
	Some(match oid {
		"1.2.840.10045.3.1.7" => "P-256",
		"1.3.132.0.34" => "P-384",
		"1.3.132.0.35" => "P-521",
		"1.3.132.0.10" => "secp256k1",
		"1.3.36.3.3.2.8.1.1.7" => "brainpoolP256r1",
		"1.3.36.3.3.2.8.1.1.11" => "brainpoolP384r1",
		"1.3.36.3.3.2.8.1.1.13" => "brainpoolP512r1",
		_ => return None,
	})
}

/// Formats an OID string using [`friendly_algorithm_oid`] or
/// [`friendly_curve_oid`].
fn friendly_oid_str(oid: &str) -> String {
	friendly_algorithm_oid(oid)
		.or_else(|| friendly_curve_oid(oid))
		.unwrap_or(oid)
		.to_owned()
}

/// Formats a slice of X.509 `GeneralName` entries (SANs).
fn format_general_names(names: &[GeneralName<'_>]) -> Option<String> {
	if names.is_empty() {
		return None;
	}
	let mut out = Vec::with_capacity(names.len().min(MAX_INLINE_SANS));
	for name in names.iter().take(MAX_INLINE_SANS) {
		let item = match name {
			GeneralName::DNSName(dns) => format!("DNS:{dns}"),
			GeneralName::RFC822Name(email) => format!("Email:{email}"),
			GeneralName::URI(uri) => format!("URI:{uri}"),
			GeneralName::IPAddress(bytes) => match bytes.len() {
				4 => format!("IP:{}", Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])),
				16 => {
					let mut octets = [0u8; 16];
					octets.copy_from_slice(bytes);
					format!("IP:{}", Ipv6Addr::from(octets))
				},
				_ => format!("IP:{}", format_colon_hex(bytes)),
			},
			GeneralName::DirectoryName(dn) => format!("DirName:{dn}"),
			GeneralName::RegisteredID(oid) => format!("RID:{oid}"),
			other => other.to_string(),
		};
		out.push(item);
	}
	let mut joined = out.join(", ");
	if names.len() > MAX_INLINE_SANS {
		let extra = names.len() - MAX_INLINE_SANS;
		let _ = write!(joined, " (+{extra} more)");
	}
	Some(joined)
}

/// Formats X.509 Extended Key Usage flags into a comma-separated list.
fn format_extended_key_usage(eku: &x509_parser::extensions::ExtendedKeyUsage<'_>) -> String {
	let mut parts = Vec::new();
	if eku.any {
		parts.push(String::from("Any"));
	}
	if eku.server_auth {
		parts.push(String::from("Server Auth"));
	}
	if eku.client_auth {
		parts.push(String::from("Client Auth"));
	}
	if eku.code_signing {
		parts.push(String::from("Code Signing"));
	}
	if eku.email_protection {
		parts.push(String::from("Email Protection"));
	}
	if eku.time_stamping {
		parts.push(String::from("Time Stamping"));
	}
	if eku.ocsp_signing {
		parts.push(String::from("OCSP Signing"));
	}
	for oid in &eku.other {
		parts.push(oid.to_id_string());
	}
	parts.join(", ")
}

/// Bit length of a big-endian unsigned integer (ignoring leading zero bytes).
fn unsigned_int_bits(bytes: &[u8]) -> usize {
	let Some(first_nz) = bytes.iter().position(|&b| b != 0) else {
		return 0;
	};
	let trimmed = &bytes[first_nz..];
	trimmed.len() * 8 - trimmed[0].leading_zeros() as usize
}

/// Formats an [`ASN1Time`] as crisp `YYYY-MM-DD HH:MM:SS UTC`.
fn format_asn1_time(time: &ASN1Time) -> String {
	let ts = time.timestamp();
	// Guard against extreme out-of-range timestamps.
	if !(-62_167_219_200..=253_402_300_799).contains(&ts) {
		return time.to_string();
	}
	let days = ts.div_euclid(86_400);
	let secs = ts.rem_euclid(86_400);
	let (year, month, day) = civil_from_days(days);
	let hour = secs / 3_600;
	let min = (secs % 3_600) / 60;
	let sec = secs % 60;
	format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02} UTC")
}

/// Converts days since 1970-01-01 to proleptic Gregorian `(year, month, day)`.
const fn civil_from_days(z: i64) -> (i64, u32, u32) {
	let z = z + 719_468;
	let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
	let doe = (z - era * 146_097) as u64;
	let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
	let y = (yoe as i64) + era * 400;
	let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
	let mp = (5 * doy + 2) / 153;
	let d = doy - (153 * mp + 2) / 5 + 1;
	let m = if mp < 10 { mp + 3 } else { mp - 9 };
	let year = y + if m <= 2 { 1 } else { 0 };
	(year, m as u32, d as u32)
}

// ---------------------------------------------------------------------------
// OpenSSH Public & Private Keys (`stencil-sshkey`)
// ---------------------------------------------------------------------------

/// Extracts facts from an OpenSSH one-line public key (`ssh-ed25519 AAAA…`).
fn extract_openssh_public_key(bytes: &[u8]) -> Option<FactSheet> {
	let text = std::str::from_utf8(bytes).ok()?;
	let line = text
		.lines()
		.map(str::trim)
		.find(|l| !l.is_empty() && !l.starts_with('#'))?;
	let algo_token = line.split_whitespace().next()?;
	if !is_ssh_key_algorithm_prefix(algo_token) {
		return None;
	}
	let pk = SshPublicKey::from_openssh(line).ok()?;
	let mut rows = Vec::new();
	push_row(&mut rows, "Algorithm", pk.algorithm());
	if let Some(bits) = ssh_key_bits(pk.key()) {
		push_row(&mut rows, "Key Size", format!("{bits} bits"));
	}
	push_row(&mut rows, "Fingerprint", pk.fingerprint());
	if let Some(app) = ssh_sk_application(pk.key()) {
		push_row(&mut rows, "Application", app);
	}
	if !pk.comment().is_empty() {
		push_row(&mut rows, "Comment", pk.comment());
	}
	Some(FactSheet {
		kind: Some(String::from("OpenSSH Public Key")),
		note: None,
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Returns whether `token` looks like an OpenSSH key algorithm identifier.
fn is_ssh_key_algorithm_prefix(token: &str) -> bool {
	token.starts_with("ssh-")
		|| token.starts_with("ecdsa-sha2-")
		|| token.starts_with("sk-ssh-")
		|| token.starts_with("sk-ecdsa-")
}

/// Extracts facts from an `OPENSSH PRIVATE KEY` PEM block, handling both
/// unencrypted keys (via `stencil_sshkey::PrivateKey::from_openssh`) and
/// encrypted keys (by inspecting the unencrypted `openssh-key-v1` header and
/// embedded public key blob via `stencil_sshkey::PublicKey::from_blob`).
fn extract_openssh_private_key(pem_text: &str, raw: &[u8]) -> Option<FactSheet> {
	if let Ok(private) = SshPrivateKey::from_openssh(pem_text) {
		let pk = private.public();
		let mut rows = Vec::new();
		push_row(&mut rows, "Algorithm", pk.algorithm());
		if let Some(bits) = ssh_key_bits(pk.key()) {
			push_row(&mut rows, "Key Size", format!("{bits} bits"));
		}
		push_row(&mut rows, "Fingerprint", pk.fingerprint());
		push_row(&mut rows, "Encryption", "Unencrypted");
		if let Some(app) = ssh_sk_application(pk.key()) {
			push_row(&mut rows, "Application", app);
		}
		if !pk.comment().is_empty() {
			push_row(&mut rows, "Comment", pk.comment());
		}
		return Some(FactSheet {
			kind: Some(String::from("OpenSSH Private Key")),
			note: Some(String::from("Private key material is not displayed.")),
			rows,
			cover: None,
			text_preview: None,
			executable: false,
		});
	}

	// Fallback: inspect `openssh-key-v1\0` binary header (works for encrypted
	// keys and unsupported algorithms like DSA / certificates).
	let mut cursor = raw.strip_prefix(b"openssh-key-v1\0")?;
	let cipher = std::str::from_utf8(read_ssh_string(&mut cursor)?).ok()?;
	let kdf = std::str::from_utf8(read_ssh_string(&mut cursor)?).ok()?;
	let kdf_opts = read_ssh_string(&mut cursor)?;
	let num_keys = read_ssh_u32(&mut cursor)?;
	if num_keys == 0 || num_keys > 64 {
		return None;
	}
	let pub_blob = read_ssh_string(&mut cursor)?;
	let pk = SshPublicKey::from_blob(pub_blob).ok()?;

	let mut rows = Vec::new();
	push_row(&mut rows, "Algorithm", pk.algorithm());
	if let Some(bits) = ssh_key_bits(pk.key()) {
		push_row(&mut rows, "Key Size", format!("{bits} bits"));
	}
	push_row(&mut rows, "Fingerprint", pk.fingerprint());
	if cipher == "none" {
		push_row(&mut rows, "Encryption", "Unencrypted");
	} else {
		let mut enc = format!("Encrypted ({cipher}");
		if !kdf.is_empty() && kdf != "none" {
			let _ = write!(enc, ", {kdf}");
			if kdf == "bcrypt"
				&& let Some(rounds) = parse_bcrypt_rounds(kdf_opts)
			{
				let _ = write!(enc, ", {rounds} rounds");
			}
		}
		enc.push(')');
		push_row(&mut rows, "Encryption", enc);
	}
	if let Some(app) = ssh_sk_application(pk.key()) {
		push_row(&mut rows, "Application", app);
	}
	if num_keys > 1 {
		push_row(&mut rows, "Keys", num_keys.to_string());
	}
	Some(FactSheet {
		kind: Some(String::from("OpenSSH Private Key")),
		note: Some(String::from("Private key material is not displayed.")),
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Bit size of a [`SshKey`], if known.
fn ssh_key_bits(key: &SshKey) -> Option<usize> {
	match key {
		SshKey::Ed25519(_) | SshKey::SkEd25519(..) | SshKey::SkEcdsaP256(..) => Some(256),
		SshKey::Ecdsa(SshCurve::P256, _) => Some(256),
		SshKey::Ecdsa(SshCurve::P384, _) => Some(384),
		SshKey::Ecdsa(SshCurve::P521, _) => Some(521),
		SshKey::Rsa { .. } => key.rsa_bits(),
		SshKey::Other(_) => None,
	}
}

/// FIDO application string for security-key SSH keys.
fn ssh_sk_application(key: &SshKey) -> Option<&str> {
	match key {
		SshKey::SkEd25519(_, app) | SshKey::SkEcdsaP256(_, app) if !app.is_empty() => Some(app),
		_ => None,
	}
}

/// Reads a big-endian `u32` from an SSH wire buffer.
fn read_ssh_u32(buf: &mut &[u8]) -> Option<u32> {
	let (head, rest) = buf.split_first_chunk::<4>()?;
	*buf = rest;
	Some(u32::from_be_bytes(*head))
}

/// Reads a length-prefixed SSH wire string (`u32 len` + `len` bytes).
fn read_ssh_string<'a>(buf: &mut &'a [u8]) -> Option<&'a [u8]> {
	let len = usize::try_from(read_ssh_u32(buf)?).ok()?;
	if len > buf.len() {
		return None;
	}
	let (data, rest) = buf.split_at(len);
	*buf = rest;
	Some(data)
}

/// Parses the `rounds` field from OpenSSH `bcrypt` KDF options (`string salt`,
/// `uint32 rounds`).
fn parse_bcrypt_rounds(mut kdf_opts: &[u8]) -> Option<u32> {
	let _salt = read_ssh_string(&mut kdf_opts)?;
	read_ssh_u32(&mut kdf_opts)
}

// ---------------------------------------------------------------------------
// PKCS#12 / PFX & PKCS#7 / CMS Inspector (Defensive ASN.1 DER/BER)
// ---------------------------------------------------------------------------

/// OID: PKCS#7 `data`.
const OID_PKCS7_DATA: &str = "1.2.840.113549.1.7.1";
/// OID: PKCS#7 `signedData`.
const OID_PKCS7_SIGNED_DATA: &str = "1.2.840.113549.1.7.2";
/// OID: PKCS#7 `encryptedData`.
const OID_PKCS7_ENCRYPTED_DATA: &str = "1.2.840.113549.1.7.6";
/// OID: PKCS#12 `keyBag`.
const OID_P12_KEY_BAG: &str = "1.2.840.113549.1.12.10.1.1";
/// OID: PKCS#12 `pkcs8ShroudedKeyBag`.
const OID_P12_SHROUDED_KEY_BAG: &str = "1.2.840.113549.1.12.10.1.2";
/// OID: PKCS#12 `certBag`.
const OID_P12_CERT_BAG: &str = "1.2.840.113549.1.12.10.1.3";
/// OID: PKCS#12 `crlBag`.
const OID_P12_CRL_BAG: &str = "1.2.840.113549.1.12.10.1.4";
/// OID: PKCS#12 `secretBag`.
const OID_P12_SECRET_BAG: &str = "1.2.840.113549.1.12.10.1.5";
/// OID: PKCS#12 `safeContentsBag`.
const OID_P12_SAFE_CONTENTS_BAG: &str = "1.2.840.113549.1.12.10.1.6";
/// OID: PKCS#9 `x509Certificate` cert bag type.
const OID_P9_X509_CERT: &str = "1.2.840.113549.1.9.22.1";

/// One parsed ASN.1 BER/DER Tag-Length-Value element.
struct BerTlv<'a> {
	tag:   u8,
	value: &'a [u8],
	raw:   &'a [u8],
	rest:  &'a [u8],
}

/// Parses a single BER/DER TLV (supporting definite lengths and constructed
/// indefinite lengths with recursion cap [`MAX_ASN1_DEPTH`]).
fn parse_ber_tlv(input: &[u8], depth: usize) -> Option<BerTlv<'_>> {
	if depth >= MAX_ASN1_DEPTH || input.len() < 2 {
		return None;
	}
	let tag = input[0];
	// High-tag-number form (bits 0..5 all 1) is unused in PKCS#12/PKCS#7/PKCS#8.
	if tag & 0x1f == 0x1f {
		return None;
	}
	let constructed = tag & 0x20 != 0;
	let len_byte = input[1];
	if len_byte == 0x80 {
		// BER indefinite length: valid only on constructed encodings.
		if !constructed {
			return None;
		}
		let content_start = 2;
		let mut cursor = &input[content_start..];
		while cursor.len() >= 2 {
			if cursor[0] == 0x00 && cursor[1] == 0x00 {
				let content_len = input.len() - content_start - cursor.len();
				let value = &input[content_start..content_start + content_len];
				let raw = &input[..content_start + content_len + 2];
				let rest = &cursor[2..];
				return Some(BerTlv { tag, value, raw, rest });
			}
			let child = parse_ber_tlv(cursor, depth + 1)?;
			cursor = child.rest;
		}
		return None;
	}
	let (header_len, value_len) = if len_byte < 0x80 {
		(2usize, usize::from(len_byte))
	} else {
		let count = usize::from(len_byte & 0x7f);
		if count == 0 || count > 4 || input.len() < 2 + count {
			return None;
		}
		let mut len = 0usize;
		for &b in &input[2..2 + count] {
			len = (len << 8) | usize::from(b);
		}
		(2 + count, len)
	};
	let end = header_len.checked_add(value_len)?;
	if end > input.len() {
		return None;
	}
	Some(BerTlv { tag, value: &input[header_len..end], raw: &input[..end], rest: &input[end..] })
}

/// Reads a primitive (`0x04`) or constructed (`0x24`) BER `OCTET STRING` up to
/// [`MAX_OCTET_CONCAT`] bytes.
fn read_octet_string<'a>(tlv: &BerTlv<'a>, depth: usize) -> Option<Cow<'a, [u8]>> {
	if depth >= MAX_ASN1_DEPTH {
		return None;
	}
	match tlv.tag {
		0x04 => Some(Cow::Borrowed(tlv.value)),
		0x24 => {
			let mut out = Vec::new();
			let mut cursor = tlv.value;
			while !cursor.is_empty() {
				let chunk = parse_ber_tlv(cursor, depth + 1)?;
				let bytes = read_octet_string(&chunk, depth + 1)?;
				if out.len().saturating_add(bytes.len()) > MAX_OCTET_CONCAT {
					return None;
				}
				out.extend_from_slice(&bytes);
				cursor = chunk.rest;
			}
			Some(Cow::Owned(out))
		},
		_ => None,
	}
}

/// Decodes a non-negative ASN.1 `INTEGER` value fitting in `u64`.
fn decode_asn1_u64(bytes: &[u8]) -> Option<u64> {
	if bytes.is_empty() || bytes[0] & 0x80 != 0 {
		return None;
	}
	let stripped = bytes.strip_prefix(&[0]).unwrap_or(bytes);
	if stripped.len() > 8 {
		return None;
	}
	let mut val = 0u64;
	for &b in stripped {
		val = (val << 8) | u64::from(b);
	}
	Some(val)
}

/// Decodes a DER/BER `OBJECT IDENTIFIER` value into dotted decimal notation.
fn decode_oid(bytes: &[u8]) -> Option<String> {
	if bytes.is_empty() || bytes.len() > 128 {
		return None;
	}
	let mut i = 0;
	let first_sub = decode_oid_subid(bytes, &mut i)?;
	let (arc0, arc1) = if first_sub < 40 {
		(0u64, first_sub)
	} else if first_sub < 80 {
		(1u64, first_sub - 40)
	} else {
		(2u64, first_sub - 80)
	};
	let mut out = format!("{arc0}.{arc1}");
	while i < bytes.len() {
		let arc = decode_oid_subid(bytes, &mut i)?;
		let _ = write!(out, ".{arc}");
	}
	Some(out)
}

/// Reads one base-128 VLQ subidentifier from an encoded OID.
fn decode_oid_subid(bytes: &[u8], index: &mut usize) -> Option<u64> {
	if *index >= bytes.len() {
		return None;
	}
	// Reject non-canonical leading 0x80 padding byte.
	if bytes[*index] == 0x80 {
		return None;
	}
	let mut value = 0u64;
	for _ in 0..10 {
		if *index >= bytes.len() {
			return None;
		}
		let b = bytes[*index];
		*index += 1;
		value = value.checked_shl(7)? | u64::from(b & 0x7f);
		if b & 0x80 == 0 {
			return Some(value);
		}
	}
	None
}

/// Extracts facts from a PKCS#12 / PFX (RFC 7292) DER/BER container.
fn extract_pkcs12(bytes: &[u8]) -> Option<FactSheet> {
	let outer = parse_ber_tlv(bytes, 0)?;
	if outer.tag != 0x30 || !outer.rest.is_empty() {
		return None;
	}
	// 1. version INTEGER { v3(3) }
	let ver_tlv = parse_ber_tlv(outer.value, 1)?;
	if ver_tlv.tag != 0x02 {
		return None;
	}
	let version = decode_asn1_u64(ver_tlv.value)?;
	if version != 3 {
		return None;
	}
	// 2. authSafe ContentInfo
	let auth_safe_tlv = parse_ber_tlv(ver_tlv.rest, 1)?;
	if auth_safe_tlv.tag != 0x30 {
		return None;
	}
	let ct_tlv = parse_ber_tlv(auth_safe_tlv.value, 2)?;
	if ct_tlv.tag != 0x06 {
		return None;
	}
	let outer_ct = decode_oid(ct_tlv.value)?;
	if outer_ct != OID_PKCS7_DATA && outer_ct != OID_PKCS7_SIGNED_DATA {
		return None;
	}

	let mut rows = Vec::new();
	push_row(&mut rows, "Version", format!("v{version}"));

	// Inspect AuthSafe contents when `contentType == data`.
	let mut stats = Pkcs12Stats::default();
	if outer_ct == OID_PKCS7_DATA
		&& let Some(ctx0) = parse_ber_tlv(ct_tlv.rest, 2)
		&& ctx0.tag == 0xa0
		&& let Some(oct) = parse_ber_tlv(ctx0.value, 3)
		&& let Some(safe_bytes) = read_octet_string(&oct, 3)
	{
		inspect_pkcs12_auth_safe(&safe_bytes, &mut stats);
	} else if outer_ct == OID_PKCS7_SIGNED_DATA {
		stats.signed_auth_safe = true;
	}

	// Format AuthSafe summary.
	let mut auth_parts = Vec::new();
	if stats.signed_auth_safe {
		auth_parts.push(String::from("signedData"));
	}
	if stats.data_safes > 0 {
		auth_parts.push(format!("{} data", stats.data_safes));
	}
	if stats.encrypted_safes > 0 {
		auth_parts.push(format!("{} encryptedData", stats.encrypted_safes));
	}
	if stats.other_safes > 0 {
		auth_parts.push(format!("{} other", stats.other_safes));
	}
	if !auth_parts.is_empty() {
		push_row(&mut rows, "AuthSafe", auth_parts.join(", "));
	}

	// Format bag counts from unencrypted SafeContents.
	let total_bags = stats.cert_bags
		+ stats.key_bags
		+ stats.shrouded_key_bags
		+ stats.crl_bags
		+ stats.secret_bags;
	if total_bags > 0 {
		let mut bag_parts = Vec::new();
		if stats.cert_bags > 0 {
			let s = if stats.cert_bags == 1 {
				"cert"
			} else {
				"certs"
			};
			bag_parts.push(format!("{} {s}", stats.cert_bags));
		}
		if stats.key_bags > 0 {
			let s = if stats.key_bags == 1 { "key" } else { "keys" };
			bag_parts.push(format!("{} {s}", stats.key_bags));
		}
		if stats.shrouded_key_bags > 0 {
			let s = if stats.shrouded_key_bags == 1 {
				"encrypted key"
			} else {
				"encrypted keys"
			};
			bag_parts.push(format!("{} {s}", stats.shrouded_key_bags));
		}
		if stats.crl_bags > 0 {
			bag_parts.push(format!("{} CRL", stats.crl_bags));
		}
		if stats.secret_bags > 0 {
			bag_parts.push(format!("{} secret", stats.secret_bags));
		}
		push_row(&mut rows, "Bags", format!("{total_bags} ({})", bag_parts.join(", ")));
	}

	// Encryption status & algorithms.
	if !stats.encryption_algs.is_empty() {
		push_row(&mut rows, "Encryption", stats.encryption_algs.join(", "));
	} else if stats.encrypted_safes > 0 || stats.shrouded_key_bags > 0 {
		push_row(&mut rows, "Encryption", "Encrypted");
	} else if total_bags > 0 {
		push_row(&mut rows, "Encryption", "Unencrypted");
	}

	// Unencrypted X.509 certificates found inside CertBags.
	if !stats.cert_subjects.is_empty() {
		let mut summary = stats
			.cert_subjects
			.iter()
			.take(4)
			.cloned()
			.collect::<Vec<_>>()
			.join("; ");
		if stats.cert_subjects.len() > 4 {
			let extra = stats.cert_subjects.len() - 4;
			let _ = write!(summary, " (+{extra} more)");
		}
		push_row(&mut rows, "Certificates", summary);
	}

	// 3. Optional macData SEQUENCE { mac DigestInfo, macSalt OCTET STRING,
	//    iterations INTEGER DEFAULT 1 }
	if !auth_safe_tlv.rest.is_empty()
		&& let Some(mac_tlv) = parse_ber_tlv(auth_safe_tlv.rest, 1)
		&& mac_tlv.tag == 0x30
		&& let Some(digest_info) = parse_ber_tlv(mac_tlv.value, 2)
		&& digest_info.tag == 0x30
	{
		if let Some(alg_seq) = parse_ber_tlv(digest_info.value, 3)
			&& alg_seq.tag == 0x30
			&& let Some(alg_oid_tlv) = parse_ber_tlv(alg_seq.value, 4)
			&& alg_oid_tlv.tag == 0x06
			&& let Some(oid) = decode_oid(alg_oid_tlv.value)
		{
			push_row(&mut rows, "MAC Algorithm", friendly_oid_str(&oid));
		}
		if let Some(salt_tlv) = parse_ber_tlv(digest_info.rest, 2)
			&& let Some(salt) = read_octet_string(&salt_tlv, 2)
		{
			push_row(&mut rows, "MAC Salt", format!("{} bytes", salt.len()));
			let iterations = parse_ber_tlv(salt_tlv.rest, 2)
				.filter(|t| t.tag == 0x02)
				.and_then(|t| decode_asn1_u64(t.value))
				.unwrap_or(1);
			push_row(&mut rows, "MAC Iterations", iterations.to_string());
		}
	}

	let note = if stats.encrypted_safes > 0 || stats.shrouded_key_bags > 0 {
		Some(String::from(
			"Encrypted PKCS#12 container; encrypted bags require a passphrase to inspect.",
		))
	} else {
		None
	};

	Some(FactSheet {
		kind: Some(String::from("PKCS#12 Archive (PFX)")),
		note,
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

/// Summary collected while walking PKCS#12 `AuthenticatedSafe` contents.
#[derive(Default)]
struct Pkcs12Stats {
	signed_auth_safe:  bool,
	data_safes:        usize,
	encrypted_safes:   usize,
	other_safes:       usize,
	cert_bags:         usize,
	key_bags:          usize,
	shrouded_key_bags: usize,
	crl_bags:          usize,
	secret_bags:       usize,
	encryption_algs:   Vec<String>,
	cert_subjects:     Vec<String>,
}

/// Walks `AuthenticatedSafe ::= SEQUENCE OF ContentInfo`.
fn inspect_pkcs12_auth_safe(bytes: &[u8], stats: &mut Pkcs12Stats) {
	let Some(seq) = parse_ber_tlv(bytes, 0) else {
		return;
	};
	if seq.tag != 0x30 {
		return;
	}
	let mut cursor = seq.value;
	let mut count = 0usize;
	while !cursor.is_empty() && count < 64 {
		let Some(ci) = parse_ber_tlv(cursor, 1) else {
			break;
		};
		cursor = ci.rest;
		count += 1;
		if ci.tag != 0x30 {
			continue;
		}
		let Some(oid_tlv) = parse_ber_tlv(ci.value, 2) else {
			continue;
		};
		if oid_tlv.tag != 0x06 {
			continue;
		}
		let Some(oid) = decode_oid(oid_tlv.value) else {
			continue;
		};
		match oid.as_str() {
			OID_PKCS7_DATA => {
				stats.data_safes += 1;
				if let Some(ctx0) = parse_ber_tlv(oid_tlv.rest, 2)
					&& ctx0.tag == 0xa0
					&& let Some(oct) = parse_ber_tlv(ctx0.value, 3)
					&& let Some(contents) = read_octet_string(&oct, 3)
				{
					inspect_pkcs12_safe_contents(&contents, stats, 0);
				}
			},
			OID_PKCS7_ENCRYPTED_DATA => {
				stats.encrypted_safes += 1;
				if let Some(ctx0) = parse_ber_tlv(oid_tlv.rest, 2)
					&& ctx0.tag == 0xa0
					&& let Some(enc_alg) = parse_encrypted_data_algorithm(ctx0.value)
					&& !stats.encryption_algs.contains(&enc_alg)
				{
					stats.encryption_algs.push(enc_alg);
				}
			},
			_ => {
				stats.other_safes += 1;
			},
		}
	}
}

/// Walks `SafeContents ::= SEQUENCE OF SafeBag` (bounded by recursion depth).
fn inspect_pkcs12_safe_contents(bytes: &[u8], stats: &mut Pkcs12Stats, depth: usize) {
	if depth >= 4 {
		return;
	}
	let Some(seq) = parse_ber_tlv(bytes, 0) else {
		return;
	};
	if seq.tag != 0x30 {
		return;
	}
	let mut cursor = seq.value;
	let mut count = 0usize;
	while !cursor.is_empty() && count < 128 {
		let Some(bag) = parse_ber_tlv(cursor, 1) else {
			break;
		};
		cursor = bag.rest;
		count += 1;
		if bag.tag != 0x30 {
			continue;
		}
		let Some(bag_id_tlv) = parse_ber_tlv(bag.value, 2) else {
			continue;
		};
		if bag_id_tlv.tag != 0x06 {
			continue;
		}
		let Some(bag_id) = decode_oid(bag_id_tlv.value) else {
			continue;
		};
		match bag_id.as_str() {
			OID_P12_CERT_BAG => {
				stats.cert_bags += 1;
				if let Some(ctx0) = parse_ber_tlv(bag_id_tlv.rest, 2)
					&& ctx0.tag == 0xa0
					&& let Some(subject) = parse_pkcs12_cert_bag_subject(ctx0.value)
				{
					stats.cert_subjects.push(subject);
				}
			},
			OID_P12_KEY_BAG => stats.key_bags += 1,
			OID_P12_SHROUDED_KEY_BAG => {
				stats.shrouded_key_bags += 1;
				if let Some(ctx0) = parse_ber_tlv(bag_id_tlv.rest, 2)
					&& ctx0.tag == 0xa0
					&& let Some(alg) = parse_pkcs8_encrypted_algorithm(ctx0.value)
					&& !stats.encryption_algs.contains(&alg)
				{
					stats.encryption_algs.push(alg);
				}
			},
			OID_P12_CRL_BAG => stats.crl_bags += 1,
			OID_P12_SECRET_BAG => stats.secret_bags += 1,
			OID_P12_SAFE_CONTENTS_BAG => {
				if let Some(ctx0) = parse_ber_tlv(bag_id_tlv.rest, 2)
					&& ctx0.tag == 0xa0
				{
					inspect_pkcs12_safe_contents(ctx0.value, stats, depth + 1);
				}
			},
			_ => {},
		}
	}
}

/// Parses a PKCS#12 `CertBag` (`SEQUENCE { certId OID, certValue [0] OCTET
/// STRING }`) and returns the X.509 certificate's subject string when readable.
fn parse_pkcs12_cert_bag_subject(bytes: &[u8]) -> Option<String> {
	let seq = parse_ber_tlv(bytes, 0)?;
	if seq.tag != 0x30 {
		return None;
	}
	let cert_id_tlv = parse_ber_tlv(seq.value, 1)?;
	if cert_id_tlv.tag != 0x06 || decode_oid(cert_id_tlv.value)?.as_str() != OID_P9_X509_CERT {
		return None;
	}
	let ctx0 = parse_ber_tlv(cert_id_tlv.rest, 1)?;
	if ctx0.tag != 0xa0 {
		return None;
	}
	let oct = parse_ber_tlv(ctx0.value, 2)?;
	let cert_der = read_octet_string(&oct, 2)?;
	let (_, cert) = parse_x509_certificate(&cert_der).ok()?;
	let subject = cert.subject().to_string();
	Some(if subject.is_empty() {
		String::from("(empty)")
	} else {
		subject
	})
}

/// Extracts the encryption algorithm name from a PKCS#7 `EncryptedData`
/// structure.
fn parse_encrypted_data_algorithm(bytes: &[u8]) -> Option<String> {
	let seq = parse_ber_tlv(bytes, 0)?;
	if seq.tag != 0x30 {
		return None;
	}
	let ver = parse_ber_tlv(seq.value, 1)?;
	if ver.tag != 0x02 {
		return None;
	}
	let eci = parse_ber_tlv(ver.rest, 1)?;
	if eci.tag != 0x30 {
		return None;
	}
	let ct = parse_ber_tlv(eci.value, 2)?;
	if ct.tag != 0x06 {
		return None;
	}
	let alg_seq = parse_ber_tlv(ct.rest, 2)?;
	if alg_seq.tag != 0x30 {
		return None;
	}
	let alg_oid = parse_ber_tlv(alg_seq.value, 3)?;
	if alg_oid.tag != 0x06 {
		return None;
	}
	Some(friendly_oid_str(&decode_oid(alg_oid.value)?))
}

/// Extracts the encryption algorithm from PKCS#8 `EncryptedPrivateKeyInfo`.
fn parse_pkcs8_encrypted_algorithm(bytes: &[u8]) -> Option<String> {
	let seq = parse_ber_tlv(bytes, 0)?;
	if seq.tag != 0x30 {
		return None;
	}
	let alg_seq = parse_ber_tlv(seq.value, 1)?;
	if alg_seq.tag != 0x30 {
		return None;
	}
	let oid_tlv = parse_ber_tlv(alg_seq.value, 2)?;
	if oid_tlv.tag != 0x06 {
		return None;
	}
	Some(friendly_oid_str(&decode_oid(oid_tlv.value)?))
}

/// Extracts the key algorithm (and curve for EC) from PKCS#8 `PrivateKeyInfo`.
fn parse_pkcs8_unencrypted_algorithm(bytes: &[u8]) -> Option<String> {
	let seq = parse_ber_tlv(bytes, 0)?;
	if seq.tag != 0x30 {
		return None;
	}
	let ver = parse_ber_tlv(seq.value, 1)?;
	if ver.tag != 0x02 {
		return None;
	}
	let alg_seq = parse_ber_tlv(ver.rest, 1)?;
	if alg_seq.tag != 0x30 {
		return None;
	}
	let oid_tlv = parse_ber_tlv(alg_seq.value, 2)?;
	if oid_tlv.tag != 0x06 {
		return None;
	}
	let oid = decode_oid(oid_tlv.value)?;
	let base = friendly_oid_str(&oid);
	if oid == "1.2.840.10045.2.1"
		&& let Some(param_tlv) = parse_ber_tlv(oid_tlv.rest, 2)
		&& param_tlv.tag == 0x06
		&& let Some(curve_oid) = decode_oid(param_tlv.value)
	{
		return Some(format!("EC ({})", friendly_oid_str(&curve_oid)));
	}
	Some(base)
}

/// Reads the modulus bit length from an unencrypted PKCS#1 `RSAPrivateKey`.
fn parse_pkcs1_rsa_private_bits(bytes: &[u8]) -> Option<usize> {
	let seq = parse_ber_tlv(bytes, 0)?;
	if seq.tag != 0x30 {
		return None;
	}
	let ver = parse_ber_tlv(seq.value, 1)?;
	if ver.tag != 0x02 {
		return None;
	}
	let modulus = parse_ber_tlv(ver.rest, 1)?;
	if modulus.tag != 0x02 {
		return None;
	}
	let bits = unsigned_int_bits(modulus.value);
	(bits > 0).then_some(bits)
}

/// Reads the optional `[0]` named curve OID from an unencrypted SEC1
/// `ECPrivateKey`.
fn parse_sec1_ec_curve(bytes: &[u8]) -> Option<String> {
	let seq = parse_ber_tlv(bytes, 0)?;
	if seq.tag != 0x30 {
		return None;
	}
	let mut cursor = seq.value;
	for _ in 0..8 {
		let tlv = parse_ber_tlv(cursor, 1)?;
		cursor = tlv.rest;
		if tlv.tag == 0xa0
			&& let Some(oid_tlv) = parse_ber_tlv(tlv.value, 2)
			&& oid_tlv.tag == 0x06
		{
			return Some(friendly_oid_str(&decode_oid(oid_tlv.value)?));
		}
	}
	None
}

/// Extracts facts from a PKCS#7 / CMS `SignedData` bundle or detached
/// signature (`.p7b`, `.p7s`, JAR `.rsa`/`.dsa`/`.ec`, or PEM `PKCS7`/`CMS`).
fn extract_pkcs7(bytes: &[u8], ext: Option<&str>) -> Option<FactSheet> {
	let outer = parse_ber_tlv(bytes, 0)?;
	if outer.tag != 0x30 || !outer.rest.is_empty() {
		return None;
	}
	let ct_tlv = parse_ber_tlv(outer.value, 1)?;
	if ct_tlv.tag != 0x06 || decode_oid(ct_tlv.value)?.as_str() != OID_PKCS7_SIGNED_DATA {
		return None;
	}
	let ctx0 = parse_ber_tlv(ct_tlv.rest, 1)?;
	if ctx0.tag != 0xa0 {
		return None;
	}
	let signed_data = parse_ber_tlv(ctx0.value, 2)?;
	if signed_data.tag != 0x30 {
		return None;
	}
	// Walk SignedData fields: version, digestAlgorithms (SET),
	// encapContentInfo (SEQUENCE), optional [0] certificates, optional [1] crls,
	// signerInfos (SET).
	let mut cursor = signed_data.value;
	let mut seen_encap_content = false;
	let mut digest_algs: Vec<String> = Vec::new();
	let mut certs_slice: Option<&[u8]> = None;
	let mut signer_count = 0usize;
	for _ in 0..8 {
		if cursor.is_empty() {
			break;
		}
		let tlv = parse_ber_tlv(cursor, 3)?;
		cursor = tlv.rest;
		match tlv.tag {
			0x30 => {
				seen_encap_content = true;
			},
			0x31 if !seen_encap_content => {
				let mut alg_cur = tlv.value;
				let mut n = 0usize;
				while !alg_cur.is_empty() && n < 16 {
					let Some(alg_seq) = parse_ber_tlv(alg_cur, 4) else {
						break;
					};
					alg_cur = alg_seq.rest;
					n += 1;
					if alg_seq.tag == 0x30
						&& let Some(oid_tlv) = parse_ber_tlv(alg_seq.value, 5)
						&& oid_tlv.tag == 0x06
						&& let Some(oid) = decode_oid(oid_tlv.value)
					{
						let label = friendly_oid_str(&oid);
						if !digest_algs.contains(&label) {
							digest_algs.push(label);
						}
					}
				}
			},
			0xa0 => {
				certs_slice = Some(tlv.value);
			},
			0x31 if seen_encap_content => {
				let mut s_cur = tlv.value;
				while !s_cur.is_empty() && signer_count < MAX_PEM_BLOCKS {
					let Some(si_tlv) = parse_ber_tlv(s_cur, 4) else {
						break;
					};
					s_cur = si_tlv.rest;
					if si_tlv.tag == 0x30 {
						signer_count += 1;
					}
				}
			},
			_ => {},
		}
	}
	let mut cert_count = 0usize;
	let mut first_sheet: Option<FactSheet> = None;
	if let Some(mut c_cursor) = certs_slice {
		while !c_cursor.is_empty() && cert_count < MAX_PEM_BLOCKS {
			let Some(cert_tlv) = parse_ber_tlv(c_cursor, 4) else {
				break;
			};
			c_cursor = cert_tlv.rest;
			if cert_tlv.tag == 0x30
				&& let Some(sheet) = extract_der_certificate(cert_tlv.raw)
			{
				cert_count += 1;
				if first_sheet.is_none() {
					first_sheet = Some(sheet);
				}
			}
		}
	}
	let is_signature = signer_count > 0 || matches!(ext, Some("rsa" | "dsa" | "ec" | "p7s"));
	if let Some(mut sheet) = first_sheet {
		sheet.kind = Some(String::from(if is_signature {
			"PKCS#7 Signature"
		} else {
			"PKCS#7 Certificate Bundle"
		}));
		push_row(&mut sheet.rows, "Certificates", cert_count.to_string());
		if signer_count > 0 {
			push_row(&mut sheet.rows, "Signers", signer_count.to_string());
		}
		if !digest_algs.is_empty() {
			push_row(&mut sheet.rows, "Digest Algorithm", digest_algs.join(", "));
		}
		return Some(sheet);
	}
	let mut rows = Vec::new();
	push_row(&mut rows, "Content Type", "SignedData");
	if signer_count > 0 {
		push_row(&mut rows, "Signers", signer_count.to_string());
	}
	if !digest_algs.is_empty() {
		push_row(&mut rows, "Digest Algorithm", digest_algs.join(", "));
	}
	push_row(&mut rows, "SHA-256", format_colon_hex(&sha256(bytes)));
	Some(FactSheet {
		kind: Some(String::from(if is_signature {
			"PKCS#7 Signature"
		} else {
			"PKCS#7 / CMS Container"
		})),
		note: None,
		rows,
		cover: None,
		text_preview: None,
		executable: false,
	})
}

// ---------------------------------------------------------------------------
// Pure-Rust SHA-256 (FIPS 180-4) & Colon-Hex Fingerprint Formatting
// ---------------------------------------------------------------------------

/// Computes the SHA-256 digest of `data` (pure Rust, zero allocations).
fn sha256(data: &[u8]) -> [u8; 32] {
	let mut state: [u32; 8] = [
		0x6a09_e667,
		0xbb67_ae85,
		0x3c6e_f372,
		0xa54f_f53a,
		0x510e_527f,
		0x9b05_688c,
		0x1f83_d9ab,
		0x5be0_cd19,
	];
	let (chunks, rem) = data.as_chunks::<64>();
	for block in chunks {
		sha256_compress(&mut state, block);
	}
	let mut tail = [0u8; 128];
	tail[..rem.len()].copy_from_slice(rem);
	tail[rem.len()] = 0x80;
	let total_len = if rem.len() < 56 { 64 } else { 128 };
	let bit_len = (data.len() as u64).wrapping_mul(8);
	tail[total_len - 8..total_len].copy_from_slice(&bit_len.to_be_bytes());
	sha256_compress(&mut state, &tail[..64]);
	if total_len == 128 {
		sha256_compress(&mut state, &tail[64..128]);
	}
	let mut out = [0u8; 32];
	for (word, slot) in state.iter().zip(out.as_chunks_mut::<4>().0) {
		*slot = word.to_be_bytes();
	}
	out
}

/// Compresses one 64-byte SHA-256 message block into `state`.
fn sha256_compress(state: &mut [u32; 8], block: &[u8]) {
	const K: [u32; 64] = [
		0x428a_2f98,
		0x7137_4491,
		0xb5c0_fbcf,
		0xe9b5_dba5,
		0x3956_c25b,
		0x59f1_11f1,
		0x923f_82a4,
		0xab1c_5ed5,
		0xd807_aa98,
		0x1283_5b01,
		0x2431_85be,
		0x550c_7dc3,
		0x72be_5d74,
		0x80de_b1fe,
		0x9bdc_06a7,
		0xc19b_f174,
		0xe49b_69c1,
		0xefbe_4786,
		0x0fc1_9dc6,
		0x240c_a1cc,
		0x2de9_2c6f,
		0x4a74_84aa,
		0x5cb0_a9dc,
		0x76f9_88da,
		0x983e_5152,
		0xa831_c66d,
		0xb003_27c8,
		0xbf59_7fc7,
		0xc6e0_0bf3,
		0xd5a7_9147,
		0x06ca_6351,
		0x1429_2967,
		0x27b7_0a85,
		0x2e1b_2138,
		0x4d2c_6dfc,
		0x5338_0d13,
		0x650a_7354,
		0x766a_0abb,
		0x81c2_c92e,
		0x9272_2c85,
		0xa2bf_e8a1,
		0xa81a_664b,
		0xc24b_8b70,
		0xc76c_51a3,
		0xd192_e819,
		0xd699_0624,
		0xf40e_3585,
		0x106a_a070,
		0x19a4_c116,
		0x1e37_6c08,
		0x2748_774c,
		0x34b0_bcb5,
		0x391c_0cb3,
		0x4ed8_aa4a,
		0x5b9c_ca4f,
		0x682e_6ff3,
		0x748f_82ee,
		0x78a5_636f,
		0x84c8_7814,
		0x8cc7_0208,
		0x90be_fffa,
		0xa450_6ceb,
		0xbef9_a3f7,
		0xc671_78f2,
	];
	let mut w = [0u32; 64];
	for (dst, &src) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
		*dst = u32::from_be_bytes(src);
	}
	for i in 16..64 {
		let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
		let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
		w[i] = w[i - 16]
			.wrapping_add(s0)
			.wrapping_add(w[i - 7])
			.wrapping_add(s1);
	}
	let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
	for (&k, &wi) in K.iter().zip(&w) {
		let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
		let ch = (e & f) ^ ((!e) & g);
		let t1 = h
			.wrapping_add(s1)
			.wrapping_add(ch)
			.wrapping_add(k)
			.wrapping_add(wi);
		let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
		let maj = (a & b) ^ (a & c) ^ (b & c);
		let t2 = s0.wrapping_add(maj);
		h = g;
		g = f;
		f = e;
		e = d.wrapping_add(t1);
		d = c;
		c = b;
		b = a;
		a = t1.wrapping_add(t2);
	}
	state[0] = state[0].wrapping_add(a);
	state[1] = state[1].wrapping_add(b);
	state[2] = state[2].wrapping_add(c);
	state[3] = state[3].wrapping_add(d);
	state[4] = state[4].wrapping_add(e);
	state[5] = state[5].wrapping_add(f);
	state[6] = state[6].wrapping_add(g);
	state[7] = state[7].wrapping_add(h);
}

/// Formats `bytes` as uppercase colon-separated hex (`AA:BB:CC:…`).
fn format_colon_hex(bytes: &[u8]) -> String {
	let mut out = String::with_capacity(bytes.len().saturating_mul(3));
	for (i, &b) in bytes.iter().enumerate() {
		if i > 0 {
			out.push(':');
		}
		let _ = write!(out, "{b:02X}");
	}
	out
}

#[cfg(test)]
mod tests {
	use plist::{Date as PlistDate, Dictionary as PlistDictionary};
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::*;

	// --- Minimal DER builder helpers for deterministic test fixtures ---

	fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
		let mut out = Vec::with_capacity(content.len() + 6);
		out.push(tag);
		let len = content.len();
		if len < 0x80 {
			out.push(len as u8);
		} else if len <= 0xff {
			out.push(0x81);
			out.push(len as u8);
		} else {
			out.push(0x82);
			out.push((len >> 8) as u8);
			out.push((len & 0xff) as u8);
		}
		out.extend_from_slice(content);
		out
	}

	fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
		let mut body = Vec::new();
		for p in parts {
			body.extend_from_slice(p);
		}
		der_tlv(0x30, &body)
	}

	fn der_set(parts: &[Vec<u8>]) -> Vec<u8> {
		let mut body = Vec::new();
		for p in parts {
			body.extend_from_slice(p);
		}
		der_tlv(0x31, &body)
	}

	fn der_int(bytes: &[u8]) -> Vec<u8> {
		der_tlv(0x02, bytes)
	}

	fn der_oid(raw: &[u8]) -> Vec<u8> {
		der_tlv(0x06, raw)
	}

	fn der_null() -> Vec<u8> {
		vec![0x05, 0x00]
	}

	fn der_octet(bytes: &[u8]) -> Vec<u8> {
		der_tlv(0x04, bytes)
	}

	fn der_bitstring(unused_bits: u8, bytes: &[u8]) -> Vec<u8> {
		let mut body = Vec::with_capacity(bytes.len() + 1);
		body.push(unused_bits);
		body.extend_from_slice(bytes);
		der_tlv(0x03, &body)
	}

	fn der_utf8(s: &str) -> Vec<u8> {
		der_tlv(0x0c, s.as_bytes())
	}

	fn der_utc_time(s: &str) -> Vec<u8> {
		der_tlv(0x17, s.as_bytes())
	}

	fn der_ctx_constructed(tag_num: u8, inner: &[u8]) -> Vec<u8> {
		der_tlv(0xa0 | tag_num, inner)
	}

	fn der_cn_name(cn: &str) -> Vec<u8> {
		// CN OID 2.5.4.3 = 55 04 03
		der_seq(&[der_set(&[der_seq(&[der_oid(&[0x55, 0x04, 0x03]), der_utf8(cn)])])])
	}

	fn der_ec_p256_spki() -> Vec<u8> {
		// ecPublicKey 1.2.840.10045.2.1 + prime256v1 1.2.840.10045.3.1.7
		let alg = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01]),
			der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07]),
		]);
		let mut point = vec![0x04u8];
		point.extend_from_slice(&[0x11u8; 64]);
		der_seq(&[alg, der_bitstring(0, &point)])
	}

	fn der_san_extension() -> Vec<u8> {
		// SAN OID 2.5.29.17 = 55 1D 11
		let gnames = der_seq(&[
			der_tlv(0x82, b"example.com"),
			der_tlv(0x81, b"ops@example.com"),
			der_tlv(0x87, &[192, 0, 2, 1]),
		]);
		der_seq(&[der_oid(&[0x55, 0x1d, 0x11]), der_octet(&gnames)])
	}

	fn build_test_cert_der(subject_cn: &str, issuer_cn: &str, is_ca: bool) -> Vec<u8> {
		// sha256WithRSAEncryption 1.2.840.113549.1.1.11
		let sig_alg =
			der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b]), der_null()]);
		let bc_val = if is_ca {
			der_seq(&[vec![0x01, 0x01, 0xff]])
		} else {
			der_seq(&[])
		};
		// BasicConstraints 2.5.29.19 = 55 1D 13
		let bc_ext =
			der_seq(&[der_oid(&[0x55, 0x1d, 0x13]), vec![0x01, 0x01, 0xff], der_octet(&bc_val)]);
		// KeyUsage 2.5.29.15 = 55 1D 0F (digitalSignature | keyEncipherment =
		// 0xA0)
		let ku_ext = der_seq(&[der_oid(&[0x55, 0x1d, 0x0f]), der_octet(&der_bitstring(5, &[0xa0]))]);
		let exts = der_ctx_constructed(3, &der_seq(&[bc_ext, ku_ext, der_san_extension()]));
		let tbs = der_seq(&[
			der_ctx_constructed(0, &der_int(&[0x02])), // v3
			der_int(&[0x01, 0x23, 0x45, 0x67]),        // serial
			sig_alg.clone(),
			der_cn_name(issuer_cn),
			der_seq(&[der_utc_time("250101000000Z"), der_utc_time("260101000000Z")]),
			der_cn_name(subject_cn),
			der_ec_p256_spki(),
			exts,
		]);
		der_seq(&[tbs, sig_alg, der_bitstring(0, &[0xde, 0xad, 0xbe, 0xef])])
	}

	fn build_test_csr_der(subject_cn: &str) -> Vec<u8> {
		// ecdsa-with-SHA256 1.2.840.10045.4.3.2
		let sig_alg = der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02])]);
		// extensionRequest 1.2.840.113549.1.9.14 = 2A 86 48 86 F7 0D 01 09 0E
		let ext_req_attr = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x0e]),
			der_set(&[der_seq(&[der_san_extension()])]),
		]);
		let cri = der_seq(&[
			der_int(&[0x00]), // v1
			der_cn_name(subject_cn),
			der_ec_p256_spki(),
			der_ctx_constructed(0, &ext_req_attr),
		]);
		der_seq(&[cri, sig_alg, der_bitstring(0, &[0xca, 0xfe, 0xba, 0xbe])])
	}

	fn pem_wrap(label: &str, der: &[u8]) -> Vec<u8> {
		let b64 = STANDARD.encode(der);
		format!("-----BEGIN {label}-----\n{b64}\n-----END {label}-----\n").into_bytes()
	}

	fn row_value<'a>(sheet: &'a FactSheet, label: &str) -> Option<&'a str> {
		sheet
			.rows
			.iter()
			.find(|r| r.label == label)
			.map(|r| r.value.as_str())
	}

	#[test]
	fn sha256_matches_nist_vectors() {
		assert_eq!(
			format_colon_hex(&sha256(b""))
				.replace(':', "")
				.to_ascii_lowercase(),
			"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
		);
		assert_eq!(
			format_colon_hex(&sha256(b"abc"))
				.replace(':', "")
				.to_ascii_lowercase(),
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
		);
	}

	#[test]
	fn x509_certificate_der_and_pem_chain_extract_all_facts() {
		let leaf_der = build_test_cert_der("example.com", "Test Root CA", false);
		let root_der = build_test_cert_der("Test Root CA", "Test Root CA", true);

		// Raw DER certificate.
		let der_sheet = extract(Path::new("leaf.der"), &leaf_der).expect("DER cert facts");
		assert_eq!(der_sheet.kind.as_deref(), Some("X.509 Certificate"));
		assert_eq!(row_value(&der_sheet, "Subject"), Some("CN=example.com"));
		assert_eq!(row_value(&der_sheet, "Issuer"), Some("CN=Test Root CA"));
		assert_eq!(row_value(&der_sheet, "Serial"), Some("01:23:45:67"));
		assert_eq!(row_value(&der_sheet, "Not Before"), Some("2025-01-01 00:00:00 UTC"));
		assert_eq!(row_value(&der_sheet, "Not After"), Some("2026-01-01 00:00:00 UTC"));
		assert_eq!(row_value(&der_sheet, "Signature Algorithm"), Some("SHA-256 with RSA"));
		assert_eq!(row_value(&der_sheet, "Public Key"), Some("EC P-256 (256 bits)"));
		let sans = row_value(&der_sheet, "SANs").expect("SANs");
		assert!(sans.contains("DNS:example.com"));
		assert!(sans.contains("Email:ops@example.com"));
		assert!(sans.contains("IP:192.0.2.1"));
		let ku = row_value(&der_sheet, "Key Usage").expect("Key Usage");
		assert!(ku.contains("Digital Signature"));
		assert!(ku.contains("Key Encipherment"));
		assert_eq!(row_value(&der_sheet, "CA"), Some("No"));
		let expected_sha = format_colon_hex(&sha256(&leaf_der));
		assert_eq!(row_value(&der_sheet, "SHA-256"), Some(expected_sha.as_str()));

		// CA cert reports CA = Yes.
		let ca_sheet = extract(Path::new("root.crt"), &root_der).expect("CA cert facts");
		assert_eq!(row_value(&ca_sheet, "CA"), Some("Yes"));

		// PEM chain (leaf + root).
		let mut chain = pem_wrap("CERTIFICATE", &leaf_der);
		chain.extend_from_slice(&pem_wrap("CERTIFICATE", &root_der));
		let pem_sheet = extract(Path::new("fullchain.pem"), &chain).expect("PEM chain facts");
		assert_eq!(pem_sheet.kind.as_deref(), Some("X.509 Certificate Chain"));
		assert_eq!(row_value(&pem_sheet, "Subject"), Some("CN=example.com"));
		assert_eq!(row_value(&pem_sheet, "Chain"), Some("2 certificates"));
		assert_eq!(sniff_magic(Path::new("notes.txt"), &chain), Some(Kind::Unsupported));
	}

	#[test]
	fn csr_pem_and_der_extract_subject_key_sans_and_signature() {
		let csr_der = build_test_csr_der("api.example.com");
		let csr_pem = pem_wrap("CERTIFICATE REQUEST", &csr_der);

		for (name, bytes) in [("req.csr", csr_der.as_slice()), ("req.pem", csr_pem.as_slice())] {
			let sheet = extract(Path::new(name), bytes).expect("CSR facts");
			assert_eq!(sheet.kind.as_deref(), Some("Certificate Signing Request (CSR)"));
			assert_eq!(row_value(&sheet, "Subject"), Some("CN=api.example.com"));
			assert_eq!(row_value(&sheet, "Public Key"), Some("EC P-256 (256 bits)"));
			assert_eq!(row_value(&sheet, "Signature Algorithm"), Some("ECDSA with SHA-256"));
			let sans = row_value(&sheet, "SANs").expect("CSR SANs");
			assert!(sans.contains("DNS:example.com"));
		}
		assert_eq!(sniff_magic(Path::new("request.txt"), &csr_pem), Some(Kind::Unsupported));
	}

	#[test]
	fn pkcs12_extracts_version_authsafe_mac_and_unencrypted_cert_bag() {
		let cert_der = build_test_cert_der("pkcs12.example.com", "Test Root CA", false);
		// CertBag: OID 1.2.840.113549.1.9.22.1 + [0] OCTET STRING cert_der
		let cert_bag_val = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x16, 0x01]),
			der_ctx_constructed(0, &der_octet(&cert_der)),
		]);
		// SafeBag: OID 1.2.840.113549.1.12.10.1.3 + [0] cert_bag_val
		let safe_bag = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x0c, 0x0a, 0x01, 0x03]),
			der_ctx_constructed(0, &cert_bag_val),
		]);
		let safe_contents = der_seq(&[safe_bag]);
		// ContentInfo #1: data (1.2.840.113549.1.7.1)
		let ci_data = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01]),
			der_ctx_constructed(0, &der_octet(&safe_contents)),
		]);
		// ContentInfo #2: encryptedData (1.2.840.113549.1.7.6) with PBES2
		// (1.2.840.113549.1.5.13)
		let enc_data = der_seq(&[
			der_int(&[0x00]),
			der_seq(&[
				der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01]),
				der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d])]),
				der_tlv(0x80, &[0xaa, 0xbb, 0xcc, 0xdd]),
			]),
		]);
		let ci_enc = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x06]),
			der_ctx_constructed(0, &enc_data),
		]);
		let auth_safe_bytes = der_seq(&[ci_data, ci_enc]);
		let auth_safe_ci = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01]),
			der_ctx_constructed(0, &der_octet(&auth_safe_bytes)),
		]);
		// MacData: SHA-256 (2.16.840.1.101.3.4.2.1), 16-byte salt, 2048
		// iterations (0x0800)
		let mac_data = der_seq(&[
			der_seq(&[
				der_seq(&[
					der_oid(&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01]),
					der_null(),
				]),
				der_octet(&[0x01u8; 32]),
			]),
			der_octet(&[0x02u8; 16]),
			der_int(&[0x08, 0x00]),
		]);
		let pfx = der_seq(&[der_int(&[0x03]), auth_safe_ci, mac_data]);

		let sheet = extract(Path::new("identity.p12"), &pfx).expect("PKCS#12 facts");
		assert_eq!(sheet.kind.as_deref(), Some("PKCS#12 Archive (PFX)"));
		assert_eq!(row_value(&sheet, "Version"), Some("v3"));
		assert_eq!(row_value(&sheet, "AuthSafe"), Some("1 data, 1 encryptedData"));
		assert_eq!(row_value(&sheet, "Bags"), Some("1 (1 cert)"));
		assert_eq!(row_value(&sheet, "Encryption"), Some("PBES2"));
		assert_eq!(row_value(&sheet, "Certificates"), Some("CN=pkcs12.example.com"));
		assert_eq!(row_value(&sheet, "MAC Algorithm"), Some("SHA-256"));
		assert_eq!(row_value(&sheet, "MAC Salt"), Some("16 bytes"));
		assert_eq!(row_value(&sheet, "MAC Iterations"), Some("2048"));
		assert!(sheet.note.is_some());
	}

	#[test]
	fn openssh_public_and_private_keys_extract_facts() {
		let key = SshPrivateKey::ed25519("alice@workstation").expect("ed25519");
		let pub_line = key.public().to_openssh();
		let expected_fp = key.public().fingerprint();

		// Public key (`.pub`).
		let pub_sheet =
			extract(Path::new("id_ed25519.pub"), pub_line.as_bytes()).expect("SSH pub facts");
		assert_eq!(pub_sheet.kind.as_deref(), Some("OpenSSH Public Key"));
		assert_eq!(row_value(&pub_sheet, "Algorithm"), Some("ssh-ed25519"));
		assert_eq!(row_value(&pub_sheet, "Key Size"), Some("256 bits"));
		assert_eq!(row_value(&pub_sheet, "Fingerprint"), Some(expected_fp.as_str()));
		assert_eq!(row_value(&pub_sheet, "Comment"), Some("alice@workstation"));

		// Unencrypted private key (extensionless `id_ed25519`).
		let priv_pem = key.to_openssh();
		assert_eq!(
			sniff_magic(Path::new("id_ed25519"), priv_pem.as_bytes()),
			Some(Kind::Unsupported)
		);
		let priv_sheet =
			extract(Path::new("id_ed25519"), priv_pem.as_bytes()).expect("SSH priv facts");
		assert_eq!(priv_sheet.kind.as_deref(), Some("OpenSSH Private Key"));
		assert_eq!(row_value(&priv_sheet, "Algorithm"), Some("ssh-ed25519"));
		assert_eq!(row_value(&priv_sheet, "Fingerprint"), Some(expected_fp.as_str()));
		assert_eq!(row_value(&priv_sheet, "Encryption"), Some("Unencrypted"));
		assert_eq!(row_value(&priv_sheet, "Comment"), Some("alice@workstation"));

		// Encrypted OpenSSH private key: header + public blob are readable
		// without passphrase.
		let mut raw = b"openssh-key-v1\0".to_vec();
		let put_str = |dst: &mut Vec<u8>, s: &[u8]| {
			dst.extend_from_slice(&(s.len() as u32).to_be_bytes());
			dst.extend_from_slice(s);
		};
		put_str(&mut raw, b"aes256-ctr");
		put_str(&mut raw, b"bcrypt");
		let mut kdf_opts = Vec::new();
		put_str(&mut kdf_opts, &[0x42u8; 16]);
		kdf_opts.extend_from_slice(&16u32.to_be_bytes());
		put_str(&mut raw, &kdf_opts);
		raw.extend_from_slice(&1u32.to_be_bytes());
		put_str(&mut raw, key.public().blob());
		put_str(&mut raw, &[0xffu8; 64]);
		let enc_pem = pem_wrap("OPENSSH PRIVATE KEY", &raw);
		let enc_sheet = extract(Path::new("id_ed25519"), &enc_pem).expect("encrypted SSH priv");
		assert_eq!(row_value(&enc_sheet, "Algorithm"), Some("ssh-ed25519"));
		assert_eq!(row_value(&enc_sheet, "Fingerprint"), Some(expected_fp.as_str()));
		assert_eq!(
			row_value(&enc_sheet, "Encryption"),
			Some("Encrypted (aes256-ctr, bcrypt, 16 rounds)")
		);
	}

	#[test]
	fn binary_plist_decodes_to_xml_preview_and_summary_facts() {
		let mut dict = PlistDictionary::new();
		dict.insert(
			String::from("CFBundleIdentifier"),
			PlistValue::String(String::from("so.stencil.tern")),
		);
		dict.insert(
			String::from("CFBundleShortVersionString"),
			PlistValue::String(String::from("1.2.3")),
		);
		dict.insert(String::from("Enabled"), PlistValue::Boolean(true));
		let value = PlistValue::Dictionary(dict);
		let mut bin = Vec::new();
		value.to_writer_binary(&mut bin).expect("encode bplist");
		assert!(bin.starts_with(b"bplist00"));

		assert_eq!(sniff_magic(Path::new("Info.plist"), &bin), Some(Kind::Unsupported));
		let sheet = extract(Path::new("Info.plist"), &bin).expect("bplist facts");
		assert_eq!(sheet.kind.as_deref(), Some("Binary Property List (bplist00)"));
		assert_eq!(row_value(&sheet, "Root Type"), Some("Dictionary"));
		assert_eq!(row_value(&sheet, "Keys"), Some("3"));
		assert_eq!(row_value(&sheet, "Bundle ID"), Some("so.stencil.tern"));
		let preview = sheet.text_preview.as_deref().expect("XML preview");
		assert!(preview.contains("<plist"));
		assert!(preview.contains("so.stencil.tern"));
		assert!(preview.contains("<true/>"));

		// Plain XML plist is NOT sniffed as binary plist.
		assert_eq!(sniff_magic(Path::new("Info.plist"), preview.as_bytes()), None);
	}

	fn binary_plist_facts(value: &PlistValue) -> Option<FactSheet> {
		let mut bin = Vec::new();
		value.to_writer_binary(&mut bin).expect("encode bplist");
		crate::facts::extract(Path::new("test.plist"), &bin)
	}

	#[test]
	fn binary_plist_caps_expanded_events() {
		let count = usize::try_from(MAX_BINARY_PLIST_EVENTS - 2).unwrap();
		let mut value = PlistValue::Array(vec![PlistValue::Boolean(true); count]);
		let sheet = binary_plist_facts(&value).expect("within event limit");
		assert_eq!(row_value(&sheet, "Items").and_then(|items| items.parse().ok()), Some(count));
		value
			.as_array_mut()
			.unwrap()
			.push(PlistValue::Boolean(false));
		assert!(binary_plist_facts(&value).is_none());
	}

	#[test]
	fn binary_plist_caps_nesting() {
		let nested = (0..MAX_BINARY_PLIST_DEPTH)
			.fold(PlistValue::Boolean(true), |child, _| PlistValue::Array(vec![child]));
		let sheet = binary_plist_facts(&nested).expect("within depth limit");
		assert_eq!(row_value(&sheet, "Root Type"), Some("Array"));
		assert!(binary_plist_facts(&PlistValue::Array(vec![nested])).is_none());
	}

	#[test]
	fn binary_plist_caps_total_payload_and_input_bytes() {
		let data = PlistValue::Data(vec![0; MAX_BINARY_PLIST_PAYLOAD_BYTES / 2 + 1]);
		assert!(binary_plist_facts(&PlistValue::Array(vec![data.clone(), data])).is_none());
		assert!(binary_plist_facts(&PlistValue::Data(vec![0; MAX_BINARY_PLIST_BYTES])).is_none());
	}

	#[test]
	fn mobileprovision_extracts_profile_facts_and_xml_preview() {
		let mut ent = PlistDictionary::new();
		ent.insert(
			String::from("application-identifier"),
			PlistValue::String(String::from("TEAM123456.so.stencil.tern")),
		);
		ent.insert(String::from("get-task-allow"), PlistValue::Boolean(false));

		let mut dict = PlistDictionary::new();
		dict.insert(String::from("Name"), PlistValue::String(String::from("Tern App Store")));
		dict.insert(String::from("AppIDName"), PlistValue::String(String::from("Tern")));
		dict.insert(String::from("TeamName"), PlistValue::String(String::from("Stencil Labs, Inc.")));
		dict.insert(
			String::from("TeamIdentifier"),
			PlistValue::Array(vec![PlistValue::String(String::from("TEAM123456"))]),
		);
		dict.insert(
			String::from("UUID"),
			PlistValue::String(String::from("12345678-1234-1234-1234-1234567890AB")),
		);
		dict.insert(
			String::from("CreationDate"),
			PlistValue::Date(PlistDate::from_xml_format("2025-01-15T10:00:00Z").expect("date")),
		);
		dict.insert(
			String::from("ExpirationDate"),
			PlistValue::Date(PlistDate::from_xml_format("2026-01-15T10:00:00Z").expect("date")),
		);
		dict.insert(String::from("ProvisionsAllDevices"), PlistValue::Boolean(true));
		dict.insert(String::from("Entitlements"), PlistValue::Dictionary(ent));

		let mut xml = Vec::new();
		PlistValue::Dictionary(dict)
			.to_writer_xml(&mut xml)
			.expect("xml plist");
		// Wrap inside a synthetic DER CMS envelope.
		let cms = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]),
			der_octet(&xml),
		]);

		let sheet = extract(Path::new("embedded.mobileprovision"), &cms).expect("profile facts");
		assert_eq!(sheet.kind.as_deref(), Some("Apple Provisioning Profile"));
		assert_eq!(row_value(&sheet, "Name"), Some("Tern App Store"));
		assert_eq!(row_value(&sheet, "App ID"), Some("TEAM123456.so.stencil.tern (Tern)"));
		assert_eq!(row_value(&sheet, "Team"), Some("Stencil Labs, Inc."));
		assert_eq!(row_value(&sheet, "Team ID"), Some("TEAM123456"));
		assert_eq!(row_value(&sheet, "UUID"), Some("12345678-1234-1234-1234-1234567890AB"));
		assert_eq!(row_value(&sheet, "Created"), Some("2025-01-15T10:00:00Z"));
		assert_eq!(row_value(&sheet, "Expires"), Some("2026-01-15T10:00:00Z"));
		assert_eq!(row_value(&sheet, "Devices"), Some("All devices"));
		let ent_str = row_value(&sheet, "Entitlements").expect("Entitlements");
		assert!(ent_str.contains("application-identifier"));
		assert!(ent_str.contains("get-task-allow"));
		let preview = sheet.text_preview.as_deref().expect("XML preview");
		assert!(preview.contains("<plist"));
		assert!(preview.contains("Tern App Store"));
	}

	#[test]
	fn pkcs7_jar_rsa_dsa_ec_signature_extracts_cert_signers_and_digest() {
		let cert_der = build_test_cert_der("JAR Signer", "Test Root CA", false);
		// SHA-256 AlgorithmIdentifier: OID 2.16.840.1.101.3.4.2.1 + NULL.
		let sha256_alg =
			der_seq(&[der_oid(&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01]), der_null()]);
		// encapContentInfo: pkcs7-data (1.2.840.113549.1.7.1) detached.
		let encap = der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01])]);
		// SignerInfo with 128-byte dummy RSA signature so outer DER uses 0x30
		// 0x82.
		let signer_info = der_seq(&[
			der_int(&[0x01]),
			der_seq(&[der_cn_name("Test Root CA"), der_int(&[0x01, 0x23, 0x45, 0x67])]),
			sha256_alg.clone(),
			der_seq(&[der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01]), der_null()]),
			der_octet(&[0xab; 128]),
		]);
		let signed_data = der_seq(&[
			der_int(&[0x01]),
			der_set(std::slice::from_ref(&sha256_alg)),
			encap.clone(),
			der_ctx_constructed(0, &cert_der),
			der_set(&[signer_info]),
		]);
		let pkcs7_der = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]),
			der_ctx_constructed(0, &signed_data),
		]);
		assert_eq!(&pkcs7_der[..2], &[0x30, 0x82]);

		for name in ["META-INF/CERT.RSA", "META-INF/SIGN.DSA", "META-INF/APP.EC"] {
			assert_eq!(sniff_magic(Path::new(name), &pkcs7_der), Some(Kind::Unsupported), "{name}");
			let sheet = extract(Path::new(name), &pkcs7_der).expect("PKCS#7 signature facts");
			assert_eq!(sheet.kind.as_deref(), Some("PKCS#7 Signature"), "{name}");
			assert_eq!(row_value(&sheet, "Subject"), Some("CN=JAR Signer"));
			assert_eq!(row_value(&sheet, "Issuer"), Some("CN=Test Root CA"));
			assert_eq!(row_value(&sheet, "Certificates"), Some("1"));
			assert_eq!(row_value(&sheet, "Signers"), Some("1"));
			assert_eq!(row_value(&sheet, "Digest Algorithm"), Some("SHA-256"));
		}

		// Cert-only PKCS#7 bundle (`.p7b`, no signers) reports Certificate
		// Bundle.
		let bundle_sd = der_seq(&[
			der_int(&[0x01]),
			der_set(&[]),
			encap,
			der_ctx_constructed(0, &cert_der),
			der_set(&[]),
		]);
		let p7b = der_seq(&[
			der_oid(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]),
			der_ctx_constructed(0, &bundle_sd),
		]);
		let bundle_sheet = extract(Path::new("chain.p7b"), &p7b).expect("P7B bundle");
		assert_eq!(bundle_sheet.kind.as_deref(), Some("PKCS#7 Certificate Bundle"));
		assert_eq!(row_value(&bundle_sheet, "Certificates"), Some("1"));
		assert_eq!(row_value(&bundle_sheet, "Signers"), None);
	}

	#[test]
	fn entitlements_binary_and_xml_extract_keys_and_preview() {
		let mut dict = PlistDictionary::new();
		dict.insert(
			String::from("application-identifier"),
			PlistValue::String(String::from("TEAM123456.so.stencil.tern")),
		);
		dict.insert(String::from("com.apple.security.app-sandbox"), PlistValue::Boolean(true));
		dict.insert(String::from("com.apple.security.network.client"), PlistValue::Boolean(true));
		let value = PlistValue::Dictionary(dict);

		// Binary `.entitlements` (`bplist00`).
		let mut bin = Vec::new();
		value.to_writer_binary(&mut bin).expect("encode bplist");
		assert_eq!(sniff_magic(Path::new("Tern.entitlements"), &bin), Some(Kind::Unsupported));
		let bin_sheet =
			extract(Path::new("Tern.entitlements"), &bin).expect("binary entitlements facts");
		assert_eq!(bin_sheet.kind.as_deref(), Some("Apple Entitlements (bplist00)"));
		assert_eq!(row_value(&bin_sheet, "Format"), Some("bplist00"));
		assert_eq!(row_value(&bin_sheet, "Keys"), Some("3"));
		assert_eq!(row_value(&bin_sheet, "App ID"), Some("TEAM123456.so.stencil.tern"));
		let bin_ent = row_value(&bin_sheet, "Entitlements").expect("Entitlements row");
		assert!(bin_ent.contains("com.apple.security.app-sandbox"));
		assert!(bin_ent.contains("com.apple.security.network.client"));
		let bin_preview = bin_sheet.text_preview.as_deref().expect("XML preview");
		assert!(bin_preview.contains("<plist"));
		assert!(bin_preview.contains("com.apple.security.app-sandbox"));

		// XML `.entitlements` also extracts key summary + XML preview when opened
		// as a card, while plain XML `.plist` remains untouched.
		let mut xml = Vec::new();
		value.to_writer_xml(&mut xml).expect("encode xml plist");
		let xml_sheet =
			extract(Path::new("Tern.entitlements"), &xml).expect("XML entitlements facts");
		assert_eq!(xml_sheet.kind.as_deref(), Some("Apple Entitlements"));
		assert_eq!(row_value(&xml_sheet, "Format"), Some("XML"));
		assert_eq!(row_value(&xml_sheet, "Keys"), Some("3"));
		assert_eq!(row_value(&xml_sheet, "App ID"), Some("TEAM123456.so.stencil.tern"));
		let xml_ent = row_value(&xml_sheet, "Entitlements").expect("Entitlements row");
		assert!(xml_ent.contains("com.apple.security.app-sandbox"));
		assert!(
			xml_sheet
				.text_preview
				.as_deref()
				.unwrap()
				.contains("<plist")
		);

		assert_eq!(sniff_magic(Path::new("Info.plist"), &xml), None);
		assert!(extract(Path::new("Info.plist"), &xml).is_none());
	}

	#[test]
	fn corrupt_truncated_and_wrong_extension_inputs_never_panic() {
		let cert_der = build_test_cert_der("example.com", "Test Root CA", false);
		let csr_der = build_test_csr_der("example.com");

		// Truncated DER certificate and CSR at every prefix.
		for cut in 0..cert_der.len().min(64) {
			assert!(extract(Path::new("cut.der"), &cert_der[..cut]).is_none());
		}
		for cut in 0..csr_der.len().min(64) {
			assert!(extract(Path::new("cut.csr"), &csr_der[..cut]).is_none());
		}

		// Corrupt/truncated PEM, OpenSSH, PKCS#12, binary plist, mobileprovision.
		let bad_cases: &[(&str, &[u8])] = &[
			("empty.pem", b""),
			("half.pem", b"-----BEGIN CERTIFICATE-----\nMIIB"),
			("badb64.pem", b"-----BEGIN CERTIFICATE-----\n!!!not-base64!!!\n-----END CERTIFICATE-----\n"),
			("badcert.pem", b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n"),
			("badssh.pub", b"ssh-ed25519 !!!invalid!!! user@host\n"),
			("notssh.pub", b"just some plain text in a pub file\n"),
			("badssh.key", b"-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----\n"),
			("bad.p12", b"\x30\x80\x02\x01\x03"),
			("trunc.p12", b"\x30\x03\x02\x01\x03"),
			("short.plist", b"bplist00"),
			("corrupt.plist", b"bplist00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\xFF\xFF"),
			("bad.mobileprovision", b"\x30\x82\x00\x10<plist>broken"),
			("trunc.rsa", b"\x30\x82\x01\x00\x06\x09\x2a\x86\x48\x86\xf7\x0d\x01\x07\x02"),
			("bad.entitlements", b"<?xml version=\"1.0\"?><plist><broken"),
			("wrong.txt", b"hello world\n"),
			("wrong.der", b"not der at all"),
			("wrong.pfx", b"not a pfx file"),
		];
		for (name, data) in bad_cases {
			assert!(extract(Path::new(name), data).is_none(), "expected None for {name}");
		}

		// Deeply nested ASN.1 BER indefinite lengths hit recursion cap without
		// panicking.
		let mut nested = [0x30, 0x80].repeat(64);
		nested.extend_from_slice(&[0x00, 0x00].repeat(64));
		assert!(extract(Path::new("deep.p12"), &nested).is_none());
	}

	#[test]
	fn limited_writer_caps_preview_on_utf8_boundary() {
		use std::io::Write as _;

		let mut writer = LimitedWriter::new(5);
		// "abc" (3 bytes) + "é" (2 bytes) + "é" (2 bytes, overflows limit)
		writer.write_all("abcéé".as_bytes()).expect("write");
		let text = writer.into_string();
		assert!(text.starts_with("abcé"));
		assert!(text.ends_with("… (truncated)"));

		let mut split = LimitedWriter::new(4);
		// 4 bytes cuts right inside the 2-byte UTF-8 sequence for 'é'.
		split.write_all("abcé".as_bytes()).expect("write");
		let text = split.into_string();
		assert!(text.starts_with("abc\n"));
		assert!(text.ends_with("… (truncated)"));
	}
}
