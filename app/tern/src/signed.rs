//! Signed build manifests: Stencil's release CI's statement of what a build
//! is, which Tern trusts instead of the build service's own answer.
//!
//! The scheme is the one omp's updater and installers share (oh-my-pi's
//! `packages/coding-agent/src/cli/build-manifest.ts`).
//!
//! Every published build carries two files on the build service, served at
//! `{origin}/web/{product}/{version}/{product}-build-manifest.txt` and
//! `….sig`. The manifest is ASCII lines, every one LF-terminated with single
//! spaces, written once by CI:
//!
//! ```text
//! product tern
//! version 0.9.51
//! channel stable
//! source stencil-hq/tern@<40 hex commit>
//! file <sha256> <size> <target> <name>
//! tree <sha256> <target>
//! ```
//!
//! with one `file` line per file of the build and, for Tern, one `tree` line
//! per archive target: the digest of the tree the archive unpacks to
//! (`update::tree`), which a tree patch's result must be. Lines whose key
//! Tern doesn't know are skipped (later additions); a singleton twice or
//! missing, or a `tree` line twice for a target, refuses it. The signature
//! is RSA PKCS #1 v1.5 over SHA-256 of [`CONTEXT`] followed by the manifest
//! bytes, made with Stencil Labs' Cloud KMS signing key.
//!
//! A manifest counts only when its signature verifies under a [`KEYS`] key.
//! It must then be the product and version offered, on the stable channel
//! when the newest build was asked for, and list the file for the target;
//! the size and SHA-256 Tern checks the download (or a patch's result)
//! against are the manifest's ([`signed`]). A caller taking several files
//! of one build fetches its manifest once ([`manifest`]) and downloads each
//! file checked against it ([`download`]).

use std::{
	borrow::Cow,
	str,
	sync::LazyLock,
	time::{Duration, Instant},
};

use rsa::{RsaPublicKey, pkcs1v15, pkcs8::DecodePublicKey as _, signature::Verifier as _};
use sha2::{Digest as _, Sha256};
use stencil_encoding::{
	base64::{Engine as _, STANDARD},
	hex,
};
use ureq::{
	Body, Error, Timeout,
	http::{Response, header},
};
use url::Url;

use crate::{account, managed::compare_versions};

/// Prefix of every signed message, so a manifest signature can never stand
/// for another kind of signature.
pub(crate) const CONTEXT: &[u8] = b"stencil.build-manifest.v1\n";

/// Largest manifest accepted: a build lists a few dozen files.
const MANIFEST_MAX: u64 = 64 * 1024;

/// Largest signature accepted (RSA 4096 is 512 bytes).
const SIGNATURE_MAX: u64 = 1024;

/// How long fetching each file may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum hops when the build service redirects a manifest or file.
const FETCH_REDIRECTS: u32 = 3;

/// Public keys (SPKI PEM) a manifest may be signed with: Stencil Labs, Inc.'s
/// Cloud KMS signing key (`stencil-labs-authenticode`, RSA 3072), which also
/// signs the Windows binaries and omp's `SHA256SUMS.txt`. A rotation adds the
/// new key here a release before CI signs with it, and in the installers
/// (`install.sh`, `install.ps1`) at the same time.
///
/// The key is omp's `STENCIL_RELEASE_KEYS` (can1357/oh-my-pi#22420). Its DER
/// `SubjectPublicKeyInfo` has SHA-256
/// `180505705a13dba0720635eca51042e9c266734d6a060a3b36732fb2d5e97ad2`, the
/// key of the Stencil Labs, Inc. certificate in omp 19.4.10's release asset
/// `SHA256SUMS.txt.p7s` (`openssl pkcs7 -inform DER -print_certs`, then
/// `openssl x509 -noout -pubkey | openssl pkey -pubin -outform DER | shasum
/// -a 256`) and of `tools/build/codesign-chain.pem`'s leaf; a test checks
/// it. `tools/build/upload.sh` reads these keys to check a release's
/// signature before publishing it.
pub(crate) const KEYS: &[&str] = &["-----BEGIN PUBLIC KEY-----
MIIBojANBgkqhkiG9w0BAQEFAAOCAY8AMIIBigKCAYEA2TicY6aI2WCeyXRkWzQi
GpiMU4R7kFR0bF2oj1zlZaG8zlftHHxmlAuJix+AUsalrkBKrJhmsjI3nr1c9aWb
vVhDJsiSh7z9u3BEoiGjgqFOp9XwkcCjKeG8MkkoMlWXLEsAk0XqeI3U+7j1CU+0
nKabtTHUM1yF/gh2MAOW1p/4Gi1JH+GaB+RR6u0WfxRDxvdNNlgeZ6GW/xGDn/9N
eEzFcf6ZH40E4NYrlxDsQrxJvX3Q6pwA47MH1k0cbzOMWp5JK/UC6wDDPtZoCgkS
KM3+qMdfOJS5J0CoALTRm4caW5iecqPB/CA+aTY+MM9iRGvcWbWndcUZnMr9Ux+1
K94E5/tVkTnCsPUwaYHEpB2tsXjfqLldV4XTeEzI1RXt0xf7cgdmDOyvze49ub6Q
DpC9u9oPwOa+sAeydeYpBuFPC9PL53xMtmrsfYCTo0OgJJaDdNxM1tLPf4BPxGoQ
c6riTAkyoC9llu8ohDNiAp5oZsvM+cAk/3QK/ZsLUD97AgMBAAE=
-----END PUBLIC KEY-----
"];

// The signing floors: the first release of each product its CI signed,
// which the release sets. The newest build (an update, a first install) is
// always taken only signed; an exact version asked for by name (a pinned
// omp, the version a cloud machine matches) is taken unsigned only below
// its product's floor, where no build was signed ([`required`]).

/// omp's signing floor.
pub(crate) const OMP_FLOOR: &str = "19.4.11";
/// ovnfs's signing floor.
pub(crate) const OVNFS_FLOOR: &str = "0.13.2";
/// ABKit's signing floor.
pub(crate) const ABKIT_FLOOR: &str = "0.2.10";
/// Tern's signing floor.
pub(crate) const TERN_FLOOR: &str = "0.9.51";

/// Whether `version` must carry a signed manifest when asked for by name:
/// it is `floor` or newer.
pub(crate) fn required(version: &str, floor: &str) -> bool {
	compare_versions(version, floor).is_ge()
}

/// The keys manifests are checked with: [`KEYS`] (and in tests the test
/// key).
static TRUSTED: LazyLock<Vec<pkcs1v15::VerifyingKey<rsa::sha2::Sha256>>> = LazyLock::new(|| {
	KEYS
		.iter()
		.map(|pem| pem_key(pem).expect("a pinned key parses"))
		.chain(test_keys())
		.map(pkcs1v15::VerifyingKey::new)
		.collect()
});

#[cfg(test)]
fn test_keys() -> Vec<RsaPublicKey> {
	vec![tests::trusted_test_key()]
}

#[cfg(not(test))]
const fn test_keys() -> Vec<RsaPublicKey> {
	Vec::new()
}

/// The DER `SubjectPublicKeyInfo` of the SPKI PEM `pem`.
fn pem_der(pem: &str) -> Option<Vec<u8>> {
	let body: String = pem
		.trim()
		.strip_prefix("-----BEGIN PUBLIC KEY-----")?
		.strip_suffix("-----END PUBLIC KEY-----")?
		.split_whitespace()
		.collect();
	STANDARD.decode(body).ok()
}

/// The RSA key in the SPKI PEM `pem`.
fn pem_key(pem: &str) -> Option<RsaPublicKey> {
	RsaPublicKey::from_public_key_der(&pem_der(pem)?).ok()
}

/// Why a build isn't taken as Stencil's.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Refusal {
	/// The build service has no manifest for the build (`404`).
	#[error("the build has no signed manifest")]
	Absent,
	/// Fetching the manifest or its signature failed.
	#[error("its signed manifest couldn't be fetched: {0}")]
	Fetch(String),
	/// The manifest or the signature is empty or too large.
	#[error("its manifest or signature is empty or too large")]
	Size,
	/// No trusted key verifies the signature.
	#[error("its manifest signature doesn't verify with Stencil's release key")]
	Untrusted,
	/// The signed bytes aren't a manifest.
	#[error("its manifest {0}")]
	Malformed(&'static str),
	/// Another product's manifest.
	#[error("its manifest is for {found}, not {expected}")]
	Product {
		/// The product offered.
		expected: String,
		/// The manifest's.
		found:    String,
	},
	/// Another version's manifest.
	#[error("its manifest is for version {found}, not {expected}")]
	Version {
		/// The version offered.
		expected: String,
		/// The manifest's.
		found:    String,
	},
	/// A canary build where a stable one was asked for.
	#[error("its manifest is for the canary channel, not stable")]
	Channel,
	/// The manifest doesn't list the file for the target.
	#[error("its manifest lists no {name} for {target}")]
	Missing {
		/// The file offered.
		name:   String,
		/// This target.
		target: String,
	},
	/// A file downloaded isn't the size or SHA-256 the manifest lists.
	#[error("its {0} isn't the size and SHA-256 its manifest lists")]
	Mismatch(String),
}

/// A build's release channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Channel {
	Stable,
	Canary,
}

/// A verified manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Manifest {
	/// The product it is a build of.
	pub(crate) product: String,
	/// Its version.
	pub(crate) version: String,
	/// Its channel.
	pub(crate) channel: Channel,
	/// `<owner>/<repo>@<commit>` it was built from.
	pub(crate) source:  String,
	/// The build's files.
	pub(crate) files:   Vec<File>,
	/// The tree digest of each archive target's archive: (target, SHA-256).
	pub(crate) trees:   Vec<(String, String)>,
}

/// What a build's signed manifest says of the file a caller takes
/// ([`signed`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Signed {
	/// The file.
	pub(crate) file: File,
	/// The tree digest of the archive for the file's target, if listed.
	pub(crate) tree: Option<String>,
}

/// A file of a signed build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct File {
	/// Its file name.
	pub(crate) name:   String,
	/// Its build service target (`macos-arm64`, `web-wasm32`, …).
	pub(crate) target: String,
	/// Its size in bytes.
	pub(crate) size:   u64,
	/// Its SHA-256, lowercase hex.
	pub(crate) sha256: String,
}

impl File {
	/// Whether `bytes` are this file: its size and SHA-256.
	///
	/// # Errors
	/// [`Refusal::Mismatch`].
	pub(crate) fn check(&self, bytes: &[u8]) -> Result<(), Refusal> {
		if bytes.len() as u64 == self.size && hex::encode(&Sha256::digest(bytes)) == self.sha256 {
			Ok(())
		} else {
			Err(Refusal::Mismatch(self.name.clone()))
		}
	}
}

/// What a caller takes from a build: the manifest must match it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Wanted<'a> {
	/// The product (`tern`, `omp`, …).
	pub(crate) product: &'a str,
	/// The version offered, or asked for by name.
	pub(crate) version: &'a str,
	/// The newest build was asked for: only a stable one counts.
	pub(crate) stable:  bool,
	/// The build service target the file is for.
	pub(crate) target:  &'a str,
	/// The file's name.
	pub(crate) name:    &'a str,
}

/// Fetches the signed manifest of `wanted`'s build from the build service at
/// `base`, verifies it and returns the file it lists for `wanted` (the size
/// and SHA-256 to check what is installed against) and the target's tree
/// digest.
///
/// # Errors
/// Why the build isn't taken.
pub(crate) fn signed(base: &str, wanted: Wanted<'_>) -> Result<Signed, Refusal> {
	let manifest = manifest(base, wanted.product, wanted.version)?;
	let file = manifest.file(wanted)?.clone();
	let tree = manifest
		.trees
		.iter()
		.find(|(target, _)| *target == wanted.target)
		.map(|(_, digest)| digest.clone());
	Ok(Signed { file, tree })
}

/// The directory of `product` `version`'s files on the build service at
/// `base`.
fn build_dir(base: &str, product: &str, version: &str) -> String {
	// The version as one path segment (a `+` would read as a space).
	let version = version.replace('+', "%2B");
	format!("{base}/web/{product}/{version}")
}

/// Fetches the signed manifest of `product` `version` from the build service
/// at `base` and verifies it. Says nothing yet about which build it must be
/// ([`Manifest::file`]).
///
/// # Errors
/// Why the build isn't taken.
pub(crate) fn manifest(base: &str, product: &str, version: &str) -> Result<Manifest, Refusal> {
	let url = format!("{}/{product}-build-manifest.txt", build_dir(base, product, version));
	let manifest = fetch(&url, MANIFEST_MAX)?;
	let signature = fetch(&format!("{url}.sig"), SIGNATURE_MAX)?;
	verify(&manifest, &signature)
}

/// Downloads `file`, which the signed manifest of `product` `version` lists,
/// from the build service at `base`, checked against the manifest
/// ([`File::check`]).
///
/// # Errors
/// The download failing or not being the file listed.
pub(crate) fn download(
	base: &str,
	product: &str,
	version: &str,
	file: &File,
) -> Result<Vec<u8>, Refusal> {
	let url = format!("{}/{}", build_dir(base, product, version), file.name);
	let bytes = fetch(&url, file.size).map_err(|why| match why {
		Refusal::Absent => Refusal::Fetch(format!("{url} answered 404")),
		Refusal::Size => Refusal::Mismatch(file.name.clone()),
		why => why,
	})?;
	file.check(&bytes)?;
	Ok(bytes)
}

/// GETs `url`, at most `max` bytes.
fn fetch(url: &str, max: u64) -> Result<Vec<u8>, Refusal> {
	let fail = |e: &dyn std::fmt::Display| Refusal::Fetch(e.to_string());
	let mut response = get(url).map_err(|e| fail(&e))?;
	match response.status().as_u16() {
		200 => {},
		404 => return Err(Refusal::Absent),
		status => return Err(fail(&format_args!("{url} answered {status}"))),
	}
	// `max + 1`: the reader refuses reading on once it has read its limit,
	// which an EOF read after exactly `max` bytes would be.
	response
		.body_mut()
		.with_config()
		.limit(max + 1)
		.read_to_vec()
		.map_err(|e| match e {
			ureq::Error::BodyExceedsLimit(_) => Refusal::Size,
			e => fail(&e),
		})
}

/// Resolves the build proxy for every redirect, preserving the total request
/// budget and each destination's system bypass rules.
fn get(url: &str) -> Result<Response<Body>, Error> {
	let start = Instant::now();
	let mut url = Cow::Borrowed(url);
	for redirects in 0..=FETCH_REDIRECTS {
		let remaining = FETCH_TIMEOUT.saturating_sub(start.elapsed());
		if remaining.is_zero() {
			return Err(Error::Timeout(Timeout::Global));
		}
		let response = account::build_http_agent(&url, Some(remaining))
			.get(url.as_ref())
			.call()?;
		if !response.status().is_redirection() {
			return Ok(response);
		}
		if redirects == FETCH_REDIRECTS {
			break;
		}
		let location = response
			.headers()
			.get(header::LOCATION)
			.and_then(|value| value.to_str().ok())
			.ok_or(Error::RedirectFailed)?;
		let next = Url::parse(&url)
			.and_then(|base| base.join(location))
			.map_err(|_| Error::RedirectFailed)?;
		url = Cow::Owned(next.into());
	}
	Err(Error::TooManyRedirects)
}

/// Checks `signature` over `manifest` with the trusted keys, then reads the
/// manifest. Says nothing yet about which build it must be
/// ([`Manifest::file`]).
///
/// # Errors
/// Sizes out of bounds, no trusted key verifying the signature, or signed
/// bytes that aren't a manifest.
pub(crate) fn verify(manifest: &[u8], signature: &[u8]) -> Result<Manifest, Refusal> {
	let within = |bytes: &[u8], max| !bytes.is_empty() && bytes.len() as u64 <= max;
	if !within(manifest, MANIFEST_MAX) || !within(signature, SIGNATURE_MAX) {
		return Err(Refusal::Size);
	}
	let signature = pkcs1v15::Signature::try_from(signature).map_err(|_| Refusal::Untrusted)?;
	let message = [CONTEXT, manifest].concat();
	if !TRUSTED
		.iter()
		.any(|key| key.verify(&message, &signature).is_ok())
	{
		return Err(Refusal::Untrusted);
	}
	Manifest::parse(manifest)
}

/// Whether `s` is non-empty and every byte `ok`.
fn all(s: &str, ok: impl Fn(u8) -> bool) -> bool {
	!s.is_empty() && s.bytes().all(ok)
}

/// `^[a-z][a-z0-9-]*$`.
fn is_product(s: &str) -> bool {
	s.starts_with(|c: char| c.is_ascii_lowercase())
		&& all(s, |b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// `^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$`.
fn is_version(s: &str) -> bool {
	let ident = |s: &str| all(s, |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
	let (rest, build) = s.split_once('+').map_or((s, None), |(r, b)| (r, Some(b)));
	let (core, pre) = rest
		.split_once('-')
		.map_or((rest, None), |(c, p)| (c, Some(p)));
	let mut numbers = core.split('.');
	(0..3).all(|_| {
		numbers
			.next()
			.is_some_and(|n| all(n, |b| b.is_ascii_digit()))
	}) && numbers.next().is_none()
		&& pre.is_none_or(ident)
		&& build.is_none_or(ident)
}

/// `^[A-Za-z0-9][A-Za-z0-9._-]*$`.
fn is_name(s: &str) -> bool {
	s.starts_with(|c: char| c.is_ascii_alphanumeric())
		&& all(s, |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// `^[a-z0-9]+(-[a-z0-9_]+)+$`.
fn is_target(s: &str) -> bool {
	let mut parts = s.split('-');
	parts
		.next()
		.is_some_and(|p| all(p, |b| b.is_ascii_lowercase() || b.is_ascii_digit()))
		&& s.contains('-')
		&& parts.all(|p| all(p, |b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
}

/// `^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+@[0-9a-f]{40}$`.
fn is_source(s: &str) -> bool {
	let part = |s: &str| all(s, |b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
	s.split_once('@').is_some_and(|(repo, commit)| {
		repo
			.split_once('/')
			.is_some_and(|(owner, name)| part(owner) && part(name))
			&& commit.len() == 40
			&& commit
				.bytes()
				.all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
	})
}

/// `^[1-9][0-9]{0,15}$`, as a number.
fn size(s: &str) -> Option<u64> {
	(s.len() <= 16 && !s.starts_with('0') && all(s, |b| b.is_ascii_digit()))
		.then(|| s.parse().ok())
		.flatten()
}

impl Manifest {
	/// Reads a manifest, refusing anything not in its format.
	///
	/// # Errors
	/// [`Refusal::Malformed`].
	fn parse(bytes: &[u8]) -> Result<Self, Refusal> {
		let bad = Refusal::Malformed;
		if bytes.iter().any(|&b| b > 0x7e || (b < 0x20 && b != b'\n')) {
			return Err(bad("is not printable ASCII"));
		}
		let text = str::from_utf8(bytes).map_err(|_| bad("is not printable ASCII"))?;
		let text = text
			.strip_suffix('\n')
			.ok_or_else(|| bad("doesn't end with a newline"))?;
		let (mut product, mut version, mut channel, mut source) = (None, None, None, None);
		let mut files: Vec<File> = Vec::new();
		let mut trees: Vec<(String, String)> = Vec::new();
		for line in text.split('\n') {
			let fields: Vec<&str> = line.split(' ').collect();
			if fields.iter().any(|field| field.is_empty()) {
				return Err(bad("has an empty field or line"));
			}
			let (key, values) = (fields[0], &fields[1..]);
			let slot = match key {
				"product" => &mut product,
				"version" => &mut version,
				"channel" => &mut channel,
				"source" => &mut source,
				"file" => {
					let &[sha256, size_text, target, name] = values else {
						return Err(bad("lists an invalid file"));
					};
					let size = size(size_text).filter(|_| {
						crate::update::is_sha256(sha256) && is_target(target) && is_name(name)
					});
					let Some(size) = size else {
						return Err(bad("lists an invalid file"));
					};
					if files.iter().any(|file| file.name == name) {
						return Err(bad("lists a file twice"));
					}
					files.push(File {
						name: name.to_owned(),
						target: target.to_owned(),
						size,
						sha256: sha256.to_owned(),
					});
					continue;
				},
				"tree" => {
					let &[digest, target] = values else {
						return Err(bad("has a malformed tree line"));
					};
					if !crate::update::is_sha256(digest) || !is_target(target) {
						return Err(bad("has a malformed tree line"));
					}
					if trees.iter().any(|(listed, _)| listed == target) {
						return Err(bad("lists a tree twice"));
					}
					trees.push((target.to_owned(), digest.to_owned()));
					continue;
				},
				// A later addition this reader doesn't need.
				_ => continue,
			};
			let &[value] = values else {
				return Err(bad("has a malformed singleton line"));
			};
			if slot.replace(value).is_some() {
				return Err(bad("has a singleton twice"));
			}
		}
		let product = product
			.filter(|p| is_product(p))
			.ok_or_else(|| bad("has no valid product"))?;
		let version = version
			.filter(|v| is_version(v))
			.ok_or_else(|| bad("has no valid version"))?;
		let channel = match channel {
			Some("stable") => Channel::Stable,
			Some("canary") => Channel::Canary,
			_ => return Err(bad("has no valid channel")),
		};
		let source = source
			.filter(|s| is_source(s))
			.ok_or_else(|| bad("has no valid source"))?;
		if files.is_empty() {
			return Err(bad("lists no files"));
		}
		Ok(Self {
			product: product.to_owned(),
			version: version.to_owned(),
			channel,
			source: source.to_owned(),
			files,
			trees,
		})
	}

	/// The file `wanted` takes, once the manifest is `wanted`'s product and
	/// version (on the stable channel when it asked for the newest).
	///
	/// # Errors
	/// What differs.
	pub(crate) fn file(&self, wanted: Wanted<'_>) -> Result<&File, Refusal> {
		if self.product != wanted.product {
			return Err(Refusal::Product {
				expected: wanted.product.to_owned(),
				found:    self.product.clone(),
			});
		}
		if self.version != wanted.version {
			return Err(Refusal::Version {
				expected: wanted.version.to_owned(),
				found:    self.version.clone(),
			});
		}
		if wanted.stable && self.channel != Channel::Stable {
			return Err(Refusal::Channel);
		}
		self
			.files
			.iter()
			.find(|file| file.name == wanted.name && file.target == wanted.target)
			.ok_or_else(|| Refusal::Missing {
				name:   wanted.name.to_owned(),
				target: wanted.target.to_owned(),
			})
	}
}

#[cfg(test)]
pub mod tests;
