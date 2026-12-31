//! The background [`Avatars`] fetcher: disk cache and network lookups on
//! [`FETCHERS`] threads. Native only ([`crate::IN_PROCESS`]).

use std::{
	collections::{HashSet, VecDeque},
	fmt::Write as _,
	path::{Path, PathBuf},
	sync::Arc,
	time::{Duration, Instant, SystemTime},
};

use parking_lot::{Condvar, Mutex};
use serde_json::Value;
use sha2::{Digest, Sha256};
use stencil_color::PremulRgba8;
use stencil_encoding::hex;
use stencil_thread::{Builder, Qos, Wake};

use super::{Avatar, SIZE, decode, noreply_urls};
use crate::forge::github_token;

/// `User-Agent` of every avatar and API request.
const USER_AGENT: &str = concat!("Tern/", env!("CARGO_PKG_VERSION"));

/// Concurrent fetch threads.
const FETCHERS: usize = 4;

/// How long a definite miss on disk suppresses refetching.
const MISS_TTL: Duration = Duration::from_hours(7 * 24);

/// How long a transport failure pauses network fetches.
const OFFLINE_PAUSE: Duration = Duration::from_secs(60);

/// Per-request deadline.
const TIMEOUT: Duration = Duration::from_secs(15);

/// The largest image or API response read, in bytes.
const MAX_BODY: u64 = 4 * 1024 * 1024;

/// Cache subdirectory (bump the version when the pixel format changes).
const CACHE_SUBDIR: &str = "avatars-v1";

/// One email to resolve.
struct Request {
	/// The email as the caller spelled it (the drain key).
	email:  String,
	/// The repository's GitHub `(owner, repo)`, if any.
	github: Option<(String, String)>,
}

/// Session-wide network knowledge shared by the fetchers.
#[derive(Default)]
struct Session {
	/// GitHub answered with a rate limit: no more API calls.
	github_blocked: bool,
	/// Repositories the API cannot see (private without a token, renamed).
	bad_repos:      HashSet<(String, String)>,
	/// Network paused until this instant after a transport failure.
	offline_until:  Option<Instant>,
}

/// What the fetchers wait on: one lock, so a shutdown cannot slip between a
/// fetcher's check and its wait.
#[derive(Default)]
struct Queue {
	/// Pending requests.
	items:  VecDeque<Request>,
	/// Set when [`Avatars`] drops.
	closed: bool,
}

/// State shared between [`Avatars`] and its fetchers.
struct Shared {
	/// The fetchers' work and shutdown, guarded together for [`Self::ready`].
	queue:   Mutex<Queue>,
	/// Signals new requests or shutdown.
	ready:   Condvar,
	/// Fetchers hand resolved avatars to [`Avatars::drain`] through it.
	done:    Mutex<Vec<(String, Avatar)>>,
	/// Fetchers share what the network said this session through it.
	session: Mutex<Session>,
	/// `<cache>/avatars-v1`, when caching.
	dir:     Option<PathBuf>,
	/// Runs after each resolved avatar.
	wake:    Wake,
}

/// The background avatar fetcher.
pub struct Avatars {
	/// Shared with the fetch threads.
	shared:    Arc<Shared>,
	/// `(email, github)` pairs already requested.
	requested: HashSet<(String, Option<(String, String)>)>,
}

impl Avatars {
	/// Starts the fetchers; avatars are cached under
	/// `cache_dir/avatars-v1` (Tern's cache directory). `wake`
	/// runs on a fetch thread after each avatar is ready. Fewer fetchers
	/// run when the OS refuses some threads; with none, avatars stay
	/// initials.
	pub fn new(cache_dir: Option<PathBuf>, wake: Wake) -> Self {
		let shared = Arc::new(Shared {
			queue: Mutex::default(),
			ready: Condvar::new(),
			done: Mutex::default(),
			session: Mutex::default(),
			dir: cache_dir.map(|dir| dir.join(CACHE_SUBDIR)),
			wake,
		});
		for index in 0..FETCHERS {
			let shared = Arc::clone(&shared);
			// Nobody waits on an avatar: its disc shows initials until it lands.
			if let Err(error) = Builder::new(format!("git-avatar-{index}"), Qos::Background)
				.spawn(move || fetch_loop(&shared))
			{
				tracing::warn!(index, %error, "cannot start an avatar fetcher");
				break;
			}
		}
		Self { shared, requested: HashSet::new() }
	}

	/// Queues `email` unless already requested with the same `github`
	/// repository (`(owner, repo)` of a github.com remote, see
	/// [`crate::forge::github_repo`]). Blank emails are ignored.
	pub fn request(&mut self, email: &str, github: Option<(String, String)>) {
		if email.trim().is_empty() || !self.requested.insert((email.to_owned(), github.clone())) {
			return;
		}
		self
			.shared
			.queue
			.lock()
			.items
			.push_back(Request { email: email.to_owned(), github });
		self.shared.ready.notify_one();
	}

	/// Forgets prior request deduplication for `email` so a later
	/// [`Self::request`] reloads it (from disk cache when available).
	pub fn forget(&mut self, email: &str) {
		let target = normalize(email);
		if target.is_empty() {
			return;
		}
		self.requested.retain(|(e, _)| normalize(e) != target);
	}

	/// Forgets all prior request deduplication (e.g. after the UI releases
	/// avatar textures on memory pressure) so visible avatars can reload.
	pub fn forget_all(&mut self) {
		self.requested.clear();
	}

	/// Takes every avatar resolved since the last call, keyed by the email
	/// as requested.
	pub fn drain(&self) -> Vec<(String, Avatar)> {
		std::mem::take(&mut *self.shared.done.lock())
	}
}

impl Drop for Avatars {
	fn drop(&mut self) {
		{
			let mut queue = self.shared.queue.lock();
			queue.closed = true;
			queue.items.clear();
		}
		self.shared.ready.notify_all();
	}
}

/// A fetch thread: resolves requests until [`Avatars`] drops.
fn fetch_loop(shared: &Shared) {
	// One agent per thread keeps connections to the few avatar hosts alive.
	let agent = http_agent(TIMEOUT);
	tracing::debug!("avatar fetcher started");
	loop {
		let request = {
			let mut queue = shared.queue.lock();
			loop {
				if queue.closed {
					tracing::debug!("avatar fetcher stopped");
					return;
				}
				if let Some(request) = queue.items.pop_front() {
					break request;
				}
				shared.ready.wait(&mut queue);
			}
		};
		if let Some(avatar) = resolve(shared, &agent, &request) {
			shared.done.lock().push((request.email, avatar));
			shared.wake.wake();
		}
	}
}

/// How a network lookup ended.
enum Lookup {
	/// Found the image bytes.
	Found(Vec<u8>),
	/// Definitely no avatar here.
	Missing,
	/// Unknown (transport error, rate limit, server error): try again another
	/// session.
	Failed,
}

/// Resolves one request: disk cache, then the network.
fn resolve(shared: &Shared, agent: &ureq::Agent, request: &Request) -> Option<Avatar> {
	let email = normalize(&request.email);
	let key = sha256_hex(&email);
	let miss_key = request
		.github
		.as_ref()
		.map_or_else(|| key.clone(), |(owner, repo)| sha256_hex(&format!("{email}\n{owner}/{repo}")));
	if let Some(dir) = &shared.dir {
		if let Some(avatar) = load_cached(dir, &key) {
			return Some(avatar);
		}
		if fresh_miss(&dir.join(format!("{miss_key}.none"))) {
			return None;
		}
	}
	if shared
		.session
		.lock()
		.offline_until
		.is_some_and(|until| Instant::now() < until)
	{
		return None;
	}
	let mut lookup = Lookup::Missing;
	for url in image_urls(&email, &key) {
		lookup = lookup_image(shared, agent, &url);
		if !matches!(lookup, Lookup::Missing) {
			break;
		}
	}
	let lookup = match lookup {
		Lookup::Missing => match &request.github {
			Some(github) => lookup_github(shared, agent, &email, github),
			None => Lookup::Missing,
		},
		other => other,
	};
	match lookup {
		Lookup::Found(bytes) => {
			let Some(avatar) = decode(&bytes) else {
				tracing::warn!(bytes = bytes.len(), "cannot decode a downloaded avatar");
				return None;
			};
			if let Some(dir) = &shared.dir {
				store_cached(dir, &key, &avatar);
			}
			Some(avatar)
		},
		Lookup::Missing => {
			if let Some(dir) = &shared.dir
				&& let Err(error) = std::fs::create_dir_all(dir)
					.and_then(|()| std::fs::write(dir.join(format!("{miss_key}.none")), b""))
			{
				tracing::warn!(dir = %dir.display(), error = %error, "cannot write a miss marker");
			}
			None
		},
		Lookup::Failed => None,
	}
}

/// Trimmed, lowercase.
fn normalize(email: &str) -> String {
	email.trim().to_lowercase()
}

/// Lowercase hex SHA-256 of `text`.
fn sha256_hex(text: &str) -> String {
	hex::encode(&Sha256::digest(text.as_bytes()))
}

/// The image URLs tried in order for `email` (hashed `key`): the GitHub
/// account avatar for `users.noreply.github.com` addresses, then Gravatar.
fn image_urls(email: &str, key: &str) -> Vec<String> {
	let mut urls = noreply_urls(email);
	urls.push(format!("https://www.gravatar.com/avatar/{key}?d=404&s={SIZE}"));
	urls
}

/// Downloads an image: 2xx → found, 404/410 → missing, else failed.
fn lookup_image(shared: &Shared, agent: &ureq::Agent, url: &str) -> Lookup {
	match get(shared, agent, url, &[]) {
		Some((status, body)) if (200..300).contains(&status) => Lookup::Found(body),
		Some((404 | 410, _)) => Lookup::Missing,
		_ => Lookup::Failed,
	}
}

/// Asks the GitHub commits API for `email`'s account avatar in `github`.
fn lookup_github(
	shared: &Shared,
	agent: &ureq::Agent,
	email: &str,
	github: &(String, String),
) -> Lookup {
	{
		let session = shared.session.lock();
		if session.github_blocked {
			return Lookup::Failed;
		}
		if session.bad_repos.contains(github) {
			return Lookup::Missing;
		}
	}
	let (owner, repo) = github;
	let url = format!(
		"https://api.github.com/repos/{owner}/{repo}/commits?per_page=1&author={}",
		percent_encode(email)
	);
	let token = github_token().map(|token| format!("Bearer {token}"));
	let mut headers = vec![("Accept", stencil_filetype::mime::APPLICATION_VND_GITHUB_JSON)];
	if let Some(token) = &token {
		headers.push(("Authorization", token));
	}
	let Some((status, body)) = get(shared, agent, &url, &headers) else {
		return Lookup::Failed;
	};
	match status {
		200..=299 => {
			let Some(avatar) = serde_json::from_slice::<Value>(&body)
				.ok()
				.and_then(|commits| {
					commits
						.pointer("/0/author/avatar_url")?
						.as_str()
						.map(str::to_owned)
				})
				.filter(|url| !url.trim().is_empty())
			else {
				return Lookup::Missing;
			};
			let separator = if avatar.contains('?') { '&' } else { '?' };
			lookup_image(shared, agent, &format!("{avatar}{separator}s={SIZE}"))
		},
		403 | 429 => {
			let mut session = shared.session.lock();
			if !session.github_blocked {
				tracing::warn!(status, "github refused avatar lookups; stopping them this session");
			}
			session.github_blocked = true;
			Lookup::Failed
		},
		404 | 409 | 422 | 451 => {
			shared.session.lock().bad_repos.insert(github.clone());
			Lookup::Missing
		},
		_ => Lookup::Failed,
	}
}

/// The HTTP agent of one fetch thread: rustls with the platform's trust
/// store, `timeout` for the whole request (connecting within at most
/// 10 s), non-2xx statuses returned as responses.
fn http_agent(timeout: Duration) -> ureq::Agent {
	let config = stencil_thread::ureq::config()
		.timeout_global(Some(timeout))
		.timeout_connect(Some(timeout.min(Duration::from_secs(10))))
		.http_status_as_error(false)
		.user_agent(USER_AGENT)
		.build();
	stencil_thread::ureq::agent(config)
}

/// The host of `url` (without scheme, credentials, path or query), for logs;
/// empty when there is none.
fn url_host(url: &str) -> &str {
	let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
	let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
	authority.rsplit('@').next().unwrap_or_default()
}

/// `GET url` with `headers`: `(status, body)`, or `None` on a transport
/// failure (which pauses the network for [`OFFLINE_PAUSE`]).
fn get(
	shared: &Shared,
	agent: &ureq::Agent,
	url: &str,
	headers: &[(&str, &str)],
) -> Option<(u16, Vec<u8>)> {
	let started = Instant::now();
	let host = url_host(url);
	let mut request = agent.get(url);
	for (name, value) in headers {
		request = request.header(*name, *value);
	}
	let result = request.call().and_then(|mut response| {
		let status = response.status().as_u16();
		let body = response
			.body_mut()
			.with_config()
			.limit(MAX_BODY)
			.read_to_vec()?;
		Ok((status, body))
	});
	result
		.inspect(|(status, body)| {
			tracing::debug!(
				host,
				status,
				bytes = body.len(),
				elapsed = ?started.elapsed(),
				"avatar request answered"
			);
		})
		.inspect_err(|error| {
			tracing::debug!(
				host,
				error = %error,
				pause = ?OFFLINE_PAUSE,
				"avatar request failed; pausing the network"
			);
			shared.session.lock().offline_until = Some(Instant::now() + OFFLINE_PAUSE);
		})
		.ok()
}

/// Percent-encodes a query value (`@` and `+` in emails).
fn percent_encode(value: &str) -> String {
	let mut encoded = String::with_capacity(value.len());
	for byte in value.bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
			encoded.push(char::from(byte));
		} else {
			let _ = write!(encoded, "%{byte:02X}");
		}
	}
	encoded
}

/// The cached avatar `dir/<key>.rgba`, if present and well-formed.
fn load_cached(dir: &Path, key: &str) -> Option<Avatar> {
	let bytes = std::fs::read(dir.join(format!("{key}.rgba"))).ok()?;
	(bytes.len() == (SIZE * SIZE * 4) as usize).then(|| Avatar {
		width:  SIZE,
		height: SIZE,
		pixels: PremulRgba8::vec_from_bytes(bytes),
	})
}

/// Writes `avatar` to `dir/<key>.rgba` atomically; failures only cost a
/// refetch.
fn store_cached(dir: &Path, key: &str, avatar: &Avatar) {
	let tmp = dir.join(format!("{key}.rgba.tmp"));
	if let Err(error) = std::fs::create_dir_all(dir)
		.and_then(|()| std::fs::write(&tmp, bytemuck::cast_slice(&avatar.pixels)))
		.and_then(|()| std::fs::rename(&tmp, dir.join(format!("{key}.rgba"))))
	{
		tracing::warn!(dir = %dir.display(), error = %error, "cannot cache an avatar");
	}
}

/// Whether the miss marker at `path` exists and is younger than
/// [`MISS_TTL`].
fn fresh_miss(path: &Path) -> bool {
	std::fs::metadata(path)
		.and_then(|meta| meta.modified())
		.ok()
		.and_then(|modified| SystemTime::now().duration_since(modified).ok())
		.is_some_and(|age| age < MISS_TTL)
}

#[cfg(test)]
mod tests {
	use stencil_color::{PremulRgba8, Rgba8};

	use super::*;

	/// A unique scratch directory under the system temp dir, removed on drop.
	struct TempDir(PathBuf);

	impl TempDir {
		/// Creates `git-avatars-<tag>-<pid>-<nanos>`.
		fn new(tag: &str) -> Self {
			let nanos = jiff::Timestamp::now().as_nanosecond();
			let dir =
				std::env::temp_dir().join(format!("git-avatars-{tag}-{}-{nanos}", std::process::id()));
			std::fs::create_dir_all(&dir).unwrap();
			Self(dir)
		}
	}

	impl Drop for TempDir {
		fn drop(&mut self) {
			let _ = std::fs::remove_dir_all(&self.0);
		}
	}

	/// Encodes straight pixels as a PNG.
	fn png(width: u32, height: u32, pixels: &[Rgba8]) -> Vec<u8> {
		let mut bytes = Vec::new();
		stencil_image::encode_png(width, height, pixels, &mut bytes).unwrap();
		bytes
	}

	/// The premultiplied pixel at `(x, y)`.
	fn pixel(avatar: &Avatar, x: usize, y: usize) -> PremulRgba8 {
		avatar.pixels[y * avatar.width as usize + x]
	}

	#[test]
	fn noreply_accounts_come_before_gravatar() {
		let gravatar = "https://www.gravatar.com/avatar/k?d=404&s=64";
		assert_eq!(image_urls("123+ada@users.noreply.github.com", "k"), [
			"https://avatars.githubusercontent.com/u/123?s=64",
			gravatar
		]);
		assert_eq!(image_urls("ada@users.noreply.github.com", "k"), [
			"https://avatars.githubusercontent.com/ada?s=64",
			gravatar
		]);
		assert_eq!(image_urls("ada@example.com", "k"), [gravatar]);
		// Malformed noreply addresses have no account to ask.
		for odd in [
			"+ada@users.noreply.github.com",
			"12x+ada@users.noreply.github.com",
			"123+@users.noreply.github.com",
		] {
			assert!(noreply_urls(odd).is_empty(), "{odd}");
		}
		assert_eq!(
			sha256_hex(&normalize("  MyEmailAddress@example.com ")),
			"84059b07d4be67b806386c0aad8070a23f18836bbaae342275dc0a83414c32ee"
		);
		assert_eq!(percent_encode("a+b@c.d"), "a%2Bb%40c.d");
	}

	#[test]
	fn png_is_cropped_downscaled_and_premultiplied() {
		// 160×128: a 16px transparent frame left/right (cropped away), then a
		// square that is opaque red on its left half and half-transparent
		// white on its right half.
		let (width, height) = (160usize, 128usize);
		let mut pixels = Vec::with_capacity(width * height);
		for _y in 0..height {
			for x in 0..width {
				pixels.push(match x {
					0..16 | 144.. => Rgba8([0, 0, 255, 255]),
					16..80 => Rgba8([255, 0, 0, 255]),
					_ => Rgba8([255, 255, 255, 128]),
				});
			}
		}
		let avatar = decode(&png(160, 128, &pixels)).unwrap();
		assert_eq!((avatar.width, avatar.height, avatar.pixels.len()), (64, 64, 64 * 64));
		assert_eq!(pixel(&avatar, 0, 0), PremulRgba8([255, 0, 0, 255]), "blue frame cropped away");
		assert_eq!(pixel(&avatar, 31, 40), PremulRgba8([255, 0, 0, 255]));
		assert_eq!(pixel(&avatar, 63, 63), PremulRgba8([128, 128, 128, 128]), "premultiplied");
		assert!(
			avatar
				.pixels
				.iter()
				.all(|&PremulRgba8([r, g, b, a])| r <= a && g <= a && b <= a)
		);
	}

	#[test]
	fn small_png_is_upscaled_bilinearly() {
		let pixels = [Rgba8([0, 0, 0, 255]), Rgba8([255, 255, 255, 255])].repeat(2);
		let avatar = decode(&png(2, 2, &pixels)).unwrap();
		assert_eq!(avatar.width, 64);
		assert_eq!(pixel(&avatar, 0, 0), PremulRgba8([0, 0, 0, 255]));
		assert_eq!(pixel(&avatar, 63, 0), PremulRgba8([255, 255, 255, 255]));
		let middle = pixel(&avatar, 32, 10).0[0];
		assert!((100..=160).contains(&middle), "blended edge, got {middle}");
	}

	#[test]
	fn cached_avatars_resolve_from_disk_without_network() {
		let temp = TempDir::new("cache");
		let dir = temp.0.join(CACHE_SUBDIR);
		let key = sha256_hex(&normalize("Cached@Example.com"));
		let stored = Avatar {
			width:  SIZE,
			height: SIZE,
			pixels: vec![PremulRgba8([7; 4]); (SIZE * SIZE) as usize],
		};
		store_cached(&dir, &key, &stored);
		// A miss marker makes a second email resolve to nothing, also offline.
		std::fs::write(dir.join(format!("{}.none", sha256_hex("missing@example.com"))), b"").unwrap();

		let (sender, woken) = flume::unbounded();
		let mut avatars = Avatars::new(Some(temp.0.clone()), Wake::Channel(sender));
		avatars.request("missing@example.com", None);
		avatars.request(" Cached@Example.com", None);
		avatars.request(" Cached@Example.com", None);
		woken.recv_timeout(Duration::from_secs(5)).unwrap();
		assert_eq!(avatars.drain(), vec![(String::from(" Cached@Example.com"), stored)]);
		assert!(woken.recv_timeout(Duration::from_millis(200)).is_err(), "deduplicated");
		assert!(avatars.drain().is_empty());
	}

	#[test]
	fn cache_rejects_malformed_files_and_stale_misses() {
		let temp = TempDir::new("malformed");
		std::fs::write(temp.0.join("k.rgba"), [1, 2, 3]).unwrap();
		assert_eq!(load_cached(&temp.0, "k"), None);
		assert!(!fresh_miss(&temp.0.join("absent.none")));
		let marker = temp.0.join("old.none");
		std::fs::write(&marker, b"").unwrap();
		assert!(fresh_miss(&marker));
		let old = SystemTime::now() - MISS_TTL - Duration::from_secs(60);
		std::fs::File::options()
			.write(true)
			.open(&marker)
			.unwrap()
			.set_modified(old)
			.unwrap();
		assert!(!fresh_miss(&marker));
	}
}
