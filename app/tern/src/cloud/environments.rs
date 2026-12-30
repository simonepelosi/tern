//! Project environments: Stencil's workspace API or local self-hosted
//! snapshots.

use std::{
	io::{self, Read, Seek, SeekFrom},
	path::Path,
	sync::Arc,
	time::Duration,
};

use serde::Deserialize;
use stencil_e2b::TokenSource;

use super::{
	build,
	env_store::{Record, Store},
	environment::{Definition, DefinitionError, ProjectKey},
	machines::ProviderId,
	provider::Provider,
};

/// What a Send and the environment sheet know about a project's environment.
#[derive(Clone, Debug)]
pub struct Env {
	/// Stable upstream identity.
	pub project:    ProjectKey,
	/// Current environment instructions.
	pub definition: Definition,
	/// Current definition revision.
	pub version:    u64,
	/// Most recent build's progress, independent of the active snapshot.
	pub status:     EnvStatus,
	/// Stencil environment id or self-hosted snapshot id; absent until ready.
	pub template:   Option<String>,
	/// Commit of the active snapshot.
	pub commit:     Option<String>,
	/// How a builder obtains the project's source.
	pub source:     EnvSource,
}

/// State of the latest environment build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvStatus {
	/// No build has been attempted.
	NotBuilt,
	/// A build is queued or executing.
	Building,
	/// The latest build succeeded.
	Ready {
		/// Snapshot completion time.
		built_at: jiff::Timestamp,
	},
	/// The latest build failed; an older snapshot may still be active.
	Failed {
		/// Builder diagnostic.
		error: String,
	},
}

/// Source availability for environment builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvSource {
	/// Stencil's GitHub App can fetch the code.
	Github,
	/// Stencil has no installation that can fetch the code.
	None,
	/// Self-hosted builds bundle the local default branch.
	Local,
}

/// An environment operation failed.
#[derive(Debug, thiserror::Error)]
pub enum EnvError {
	/// Account access is absent or was refused after refreshing.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_environments.sign_stencil_again"))]
	NotSignedIn,
	/// A local builder requires an upstream URL and a local default branch.
	#[error("{}", stencil_i18n::tr!(
		"daemon.cloud_environments.project_needs_upstream_local_default_branch",
	))]
	NoRemoteOrDefaultBranch,
	/// Portable instructions failed validation.
	#[error(transparent)]
	InvalidDefinition(#[from] DefinitionError),
	/// The requested environment does not exist or conflicts with another write.
	#[error("{}", stencil_i18n::tr!(
		"daemon.cloud_environments.environment_conflict",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	Conflict(String),
	/// A sandbox operation was refused or could not complete.
	#[error(transparent)]
	Provider(#[from] stencil_e2b::Error),
	/// Stencil transport, protocol, distribution or git failure.
	#[error("{0}")]
	Http(String),
	/// Reading or persisting local state failed.
	#[error(transparent)]
	Io(#[from] io::Error),
}

/// Blocking environment operations; callers must run them off the UI thread.
#[derive(Clone)]
pub struct Environments {
	backend: Backend,
}

#[derive(Clone)]
enum Backend {
	Stencil(Cloud),
	Local { provider: Provider, store: Arc<Store>, api: String },
}

impl Environments {
	/// Uses the resolved provider's account bearer or shared local store.
	pub fn new(provider: &Provider) -> Result<Self, EnvError> {
		let backend = match &provider.id {
			ProviderId::Stencil => Backend::Stencil(Cloud::new(
				provider
					.keepalive_api
					.strip_suffix("/api/e2b")
					.ok_or_else(|| {
						EnvError::Http(
							stencil_i18n::tr!("daemon.cloud_environments.invalid_stencil_origin",)
								.into_owned(),
						)
					})?
					.into(),
				provider
					.environment_auth
					.clone()
					.ok_or(EnvError::NotSignedIn)?,
			)),
			ProviderId::SelfHosted { api } => Backend::Local {
				provider: provider.clone(),
				store:    Store::load()?,
				api:      api.clone(),
			},
		};
		let this = Self { backend };
		// Recover all abandoned builders on this provider, not only the first
		// project opened after restarting Tern.
		if let Backend::Local { provider, store, api } = &this.backend {
			build::recover(store, provider, api, None)?;
		}
		Ok(this)
	}

	/// Returns the project's environment, or `None` when none exists.
	pub fn lookup(&self, project: &ProjectKey) -> Result<Option<Env>, EnvError> {
		match &self.backend {
			Backend::Stencil(cloud) => cloud.lookup(project)?.map(WireEnv::env).transpose(),
			Backend::Local { provider, store, api } => {
				build::recover(store, provider, api, Some(project))?;
				let state = store.state.lock();
				Ok(state
					.records
					.get(&Store::key(api, project))
					.map(|r| local_env(project, r)))
			},
		}
	}

	/// Saves instructions and starts a background build. Local builders bundle
	/// `root`; saving during a build replaces the next queued definition.
	pub fn save(
		&self,
		project: &ProjectKey,
		root: &Path,
		definition: &Definition,
	) -> Result<Env, EnvError> {
		definition.validate()?;
		match &self.backend {
			Backend::Stencil(cloud) => cloud.save(project, root, definition)?.env(),
			Backend::Local { provider, store, api } => {
				build::recover(store, provider, api, Some(project))?;
				let key = Store::key(api, project);
				{
					let mut state = store.state.lock();
					let hash = definition.hash();
					let record = match state.records.get(&key) {
						Some(old) => Record {
							definition:      definition.clone(),
							version:         old.version + u64::from(old.definition_hash != hash),
							definition_hash: hash,
							active:          old.active.clone(),
							previous:        old.previous.clone(),
							building:        old.building.clone(),
							last_error:      None,
							last_log_path:   old.last_log_path.clone(),
						},
						None => Record {
							definition:      definition.clone(),
							version:         1,
							definition_hash: hash,
							active:          None,
							previous:        None,
							building:        None,
							last_error:      None,
							last_log_path:   None,
						},
					};
					store.put(&mut state, &key, record)?;
				}
				build::start(store.clone(), provider.clone(), project.clone(), root.to_owned())?;
				self
					.lookup(project)?
					.ok_or_else(|| EnvError::Conflict("Environment disappeared".into()))
			},
		}
	}

	/// Starts a build of the current version without blocking on its completion.
	pub fn rebuild(&self, project: &ProjectKey, root: &Path) -> Result<(), EnvError> {
		match &self.backend {
			Backend::Stencil(cloud) => {
				let env = cloud
					.lookup(project)?
					.ok_or_else(|| EnvError::Conflict("No environment".into()))?;
				let path = cloud.path(&env)?;
				cloud.request("POST", &format!("{path}/builds"), "")?;
				Ok(())
			},
			Backend::Local { provider, store, api } => {
				build::recover(store, provider, api, Some(project))?;
				build::start(store.clone(), provider.clone(), project.clone(), root.to_owned())
			},
		}
	}

	/// Returns at most 64 KiB from the end of the last stored build log.
	pub fn log(&self, project: &ProjectKey) -> Result<Option<String>, EnvError> {
		match &self.backend {
			Backend::Stencil(cloud) => cloud.log(project),
			Backend::Local { store, api, .. } => {
				let path = store
					.state
					.lock()
					.records
					.get(&Store::key(api, project))
					.and_then(|r| r.last_log_path.clone());
				let Some(path) = path else {
					return Ok(None);
				};
				let mut file = std::fs::File::open(path)?;
				let start = file.metadata()?.len().saturating_sub(LOG_TAIL as u64);
				file.seek(SeekFrom::Start(start))?;
				Ok(Some(log_text(tail(file, LOG_TAIL)?)))
			},
		}
	}

	/// Self-hosted snapshots are stale when too old or built from another base
	/// alias or definition. Stencil handles its own rebuild policy server-side.
	pub fn stale(&self, env: &Env, now: jiff::Timestamp) -> bool {
		let Backend::Local { provider, store, api } = &self.backend else {
			return false;
		};
		let state = store.state.lock();
		let Some(record) = state.records.get(&Store::key(api, &env.project)) else {
			return false;
		};
		let Some(active) = &record.active else {
			return false;
		};
		active.template != provider.environment_template(record.definition.size)
			|| active.definition_hash != record.definition_hash
			|| now.as_second().saturating_sub(active.built_at.as_second())
				> i64::from(provider.rebuild_after_days) * 86_400
	}
}

fn local_env(project: &ProjectKey, record: &Record) -> Env {
	let status = if record.building.is_some() {
		EnvStatus::Building
	} else if let Some(error) = &record.last_error {
		EnvStatus::Failed { error: error.clone() }
	} else if let Some(active) = &record.active {
		EnvStatus::Ready { built_at: active.built_at }
	} else {
		EnvStatus::NotBuilt
	};
	Env {
		project: project.clone(),
		definition: record.definition.clone(),
		version: record.version,
		status,
		template: record.active.as_ref().map(|s| s.id.clone()),
		commit: record.active.as_ref().map(|s| s.commit.clone()),
		source: EnvSource::Local,
	}
}

const LOG_TAIL: usize = 64 * 1024;

pub(super) fn tail(mut reader: impl Read, limit: usize) -> io::Result<Vec<u8>> {
	let mut bytes = Vec::with_capacity(limit);
	let mut chunk = [0; 8192];
	loop {
		let n = reader.read(&mut chunk)?;
		if n == 0 {
			break;
		}
		let excess = (bytes.len() + n).saturating_sub(limit);
		if excess != 0 {
			bytes.drain(..excess);
		}
		bytes.extend_from_slice(&chunk[..n]);
	}
	Ok(bytes)
}

fn log_text(bytes: Vec<u8>) -> String {
	let mut text = String::from_utf8_lossy_owned(bytes);
	// Lossy decoding can expand invalid UTF-8; keep the public byte limit too.
	if text.len() > LOG_TAIL {
		text.drain(..text.ceil_char_boundary(text.len() - LOG_TAIL));
	}
	text
}

#[derive(Clone)]
struct Cloud {
	base:  String,
	auth:  Arc<dyn TokenSource>,
	agent: ureq::Agent,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireEnv {
	id:             String,
	#[serde(default)]
	workspace_id:   Option<String>,
	project_key:    ProjectKey,
	active_version: u64,
	definition:     Definition,
	active_build:   Option<ActiveBuild>,
	latest_build:   Option<WireBuild>,
	source:         String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveBuild {
	commit:      String,
	finished_at: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireBuild {
	id:          String,
	state:       String,
	finished_at: Option<i64>,
	error:       Option<String>,
	has_log:     bool,
}

impl WireEnv {
	fn env(self) -> Result<Env, EnvError> {
		self.definition.validate()?;
		let timestamp = |seconds| {
			jiff::Timestamp::from_second(seconds)
				.map_err(|e| EnvError::Http(format!("Invalid build timestamp: {e}")))
		};
		let status = match self.latest_build.as_ref().map(|b| b.state.as_str()) {
			Some("queued" | "running") => EnvStatus::Building,
			Some("failed") => EnvStatus::Failed {
				error: self
					.latest_build
					.as_ref()
					.and_then(|b| b.error.clone())
					.unwrap_or_else(|| "Build failed".into()),
			},
			Some("ready") => {
				let finished = self
					.latest_build
					.as_ref()
					.and_then(|b| b.finished_at)
					.or_else(|| self.active_build.as_ref().map(|b| b.finished_at))
					.ok_or_else(|| {
						EnvError::Http(
							stencil_i18n::tr!(
								"daemon.cloud_environments.ready_build_has_no_completion_time",
							)
							.into_owned(),
						)
					})?;
				EnvStatus::Ready { built_at: timestamp(finished)? }
			},
			Some(other) if other != "superseded" && other != "dropped" => {
				return Err(EnvError::Http(format!("Unknown environment build state: {other}")));
			},
			_ => match &self.active_build {
				Some(active) => EnvStatus::Ready { built_at: timestamp(active.finished_at)? },
				None => EnvStatus::NotBuilt,
			},
		};
		let source = match self.source.as_str() {
			"github" => EnvSource::Github,
			"none" => EnvSource::None,
			other => return Err(EnvError::Http(format!("Unknown environment source: {other}"))),
		};
		Ok(Env {
			project: self.project_key,
			definition: self.definition,
			version: self.active_version,
			status,
			template: self.active_build.as_ref().map(|_| self.id),
			commit: self.active_build.map(|b| b.commit),
			source,
		})
	}
}

impl Cloud {
	fn new(base: String, auth: Arc<dyn TokenSource>) -> Self {
		let config = stencil_thread::ureq::config()
			.timeout_global(Some(Duration::from_secs(30)))
			.timeout_connect(Some(Duration::from_secs(10)))
			.http_status_as_error(false)
			.max_redirects(0)
			.build();
		let agent = stencil_thread::ureq::agent(config);
		Self { base, auth, agent }
	}

	fn request(
		&self,
		method: &str,
		path: &str,
		body: &str,
	) -> Result<(u16, Vec<u8>, Option<String>), EnvError> {
		for refresh in [false, true] {
			let token = self
				.auth
				.token(refresh)
				.map_err(|_| EnvError::NotSignedIn)?;
			let request = ureq::http::Request::builder()
				.method(method)
				.uri(format!("{}{path}", self.base))
				.header("Authorization", format!("Bearer {token}"))
				.header("Accept", stencil_filetype::mime::APPLICATION_JSON)
				.header("Content-Type", stencil_filetype::mime::APPLICATION_JSON)
				.body(body)
				.map_err(|e| EnvError::Http(e.to_string()))?;
			let mut response = self
				.agent
				.run(request)
				.map_err(|e| EnvError::Http(e.to_string()))?;
			let status = response.status().as_u16();
			if status == 401 && !refresh {
				continue;
			}
			if status == 401 {
				return Err(EnvError::NotSignedIn);
			}
			let location = response
				.headers()
				.get("location")
				.and_then(|h| h.to_str().ok())
				.map(str::to_owned);
			let bytes = response
				.body_mut()
				.read_to_vec()
				.map_err(|e| EnvError::Http(e.to_string()))?;
			if !(200..400).contains(&status) && status != 404 {
				let message = serde_json::from_slice::<serde_json::Value>(&bytes)
					.ok()
					.and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
					.unwrap_or_else(|| format!("HTTP {status}"));
				return Err(if status == 409 {
					EnvError::Conflict(message)
				} else {
					EnvError::Http(format!("Cloud HTTP {status}: {message}"))
				});
			}
			return Ok((status, bytes, location));
		}
		Err(EnvError::NotSignedIn)
	}

	fn lookup(&self, project: &ProjectKey) -> Result<Option<WireEnv>, EnvError> {
		let query = url::form_urlencoded::Serializer::new(String::new())
			.append_pair("project", &project.0)
			.finish();
		let (status, bytes, _) = self.request("GET", &format!("/api/environments?{query}"), "")?;
		if status == 404 {
			return Ok(None);
		}
		decode(status, 200, &bytes).map(Some)
	}

	fn workspace(&self) -> Result<String, EnvError> {
		#[derive(Deserialize)]
		#[serde(rename_all = "camelCase")]
		struct Me {
			last_workspace_id: Option<String>,
		}
		let (status, bytes, _) = self.request("GET", "/api/me", "")?;
		let me: Me = decode(status, 200, &bytes)?;
		me.last_workspace_id
			.ok_or_else(|| EnvError::Conflict("No Cloud workspace".into()))
	}

	fn path(&self, env: &WireEnv) -> Result<String, EnvError> {
		let wid = match &env.workspace_id {
			Some(wid) => wid.clone(),
			None => self.workspace()?,
		};
		Ok(format!("/api/workspaces/{}/environments/{}", component(&wid), component(&env.id)))
	}

	fn patch(&self, env: &WireEnv, definition: &Definition) -> Result<WireEnv, EnvError> {
		let body = serde_json::json!({"definition": definition}).to_string();
		let (status, bytes, _) = self.request("PATCH", &self.path(env)?, &body)?;
		decode(status, 200, &bytes)
	}

	fn save(
		&self,
		project: &ProjectKey,
		root: &Path,
		definition: &Definition,
	) -> Result<WireEnv, EnvError> {
		if let Some(env) = self.lookup(project)? {
			return self.patch(&env, definition);
		}
		let wid = self.workspace()?;
		let branch = build::default_branch(root)?.1;
		let body = serde_json::json!({
			"projectKey": project, "defaultBranch": branch, "definition": definition,
		})
		.to_string();
		let path = format!("/api/workspaces/{}/environments", component(&wid));
		match self.request("POST", &path, &body) {
			Ok((status, bytes, _)) => decode(status, 201, &bytes),
			Err(EnvError::Conflict(code)) if code == "environment_exists" => {
				let env = self.lookup(project)?.ok_or(EnvError::Conflict(code))?;
				self.patch(&env, definition)
			},
			Err(error) => Err(error),
		}
	}

	fn log(&self, project: &ProjectKey) -> Result<Option<String>, EnvError> {
		let Some(env) = self.lookup(project)? else {
			return Ok(None);
		};
		let Some(build) = env.latest_build.as_ref().filter(|b| b.has_log) else {
			return Ok(None);
		};
		let path = format!("{}/builds/{}/log", self.path(&env)?, component(&build.id));
		let (status, bytes, location) = self.request("GET", &path, "")?;
		if status == 404 {
			return Ok(None);
		}
		if status == 200 {
			return Ok(Some(log_text(tail(bytes.as_slice(), LOG_TAIL)?)));
		}
		if status != 302 {
			return Err(EnvError::Http(format!("Expected log redirect, got {status}")));
		}
		let location = location.ok_or_else(|| {
			EnvError::Http(
				stencil_i18n::tr!("daemon.cloud_environments.missing_log_redirect",).into_owned(),
			)
		})?;
		let url = url::Url::parse(&self.base)
			.and_then(|base| base.join(&location))
			.map_err(|e| EnvError::Http(e.to_string()))?;
		if !matches!(url.scheme(), "http" | "https")
			|| !url.username().is_empty()
			|| url.password().is_some()
		{
			return Err(EnvError::Http(
				stencil_i18n::tr!("daemon.cloud_environments.invalid_log_url",).into_owned(),
			));
		}
		// The R2 URL is already signed: never forward the account bearer.
		let response = self
			.agent
			.get(url.as_str())
			.call()
			.map_err(|e| EnvError::Http(e.to_string()))?;
		if response.status().as_u16() != 200 {
			return Err(EnvError::Http(format!("Log HTTP {}", response.status())));
		}
		Ok(Some(log_text(tail(response.into_body().into_reader(), LOG_TAIL)?)))
	}
}

fn component(value: &str) -> String {
	url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn decode<T: serde::de::DeserializeOwned>(
	status: u16,
	expected: u16,
	bytes: &[u8],
) -> Result<T, EnvError> {
	if status != expected {
		return Err(EnvError::Http(format!("Expected HTTP {expected}, got {status}")));
	}
	serde_json::from_slice(bytes).map_err(|e| EnvError::Http(format!("Invalid Cloud response: {e}")))
}

#[cfg(test)]
mod tests {
	use serde_json::{Value, json};

	use super::{
		super::build::{Fixture, provider, record, repo, snapshot},
		*,
	};

	struct Token;
	impl TokenSource for Token {
		fn token(&self, _refresh: bool) -> Result<String, String> {
			Ok("account-token".into())
		}
	}

	fn response(state: Option<&str>, active: bool) -> Value {
		json!({
			"id": "env_example", "workspaceId": "wrk_recent",
			"projectKey": "github.com/stencil-hq/pi", "defaultBranch": "main",
			"activeVersion": 3, "definition": record().definition, "size": "default",
			"source": "github",
			"activeBuild": if active {
				json!({"id":"ebd_active","commit":"active-commit","finishedAt":100})
			} else { Value::Null },
			"latestBuild": state.map(|state| json!({
				"id":"ebd_latest","version":3,"commit":"latest-commit","state":state,
				"trigger":"definition","startedAt":90,"finishedAt":100,
				"error": if state == "failed" { Some("setup broke") } else { None },
				"hasLog":true,
			})),
		})
	}

	#[test]
	fn stencil_lookup_absence_and_build_mapping() {
		let fixture = Fixture::new(vec![
			(404, r#"{"error":"not_found"}"#.into()),
			(200, response(Some("running"), true).to_string()),
		]);
		let cloud = Cloud::new(fixture.url.clone(), Arc::new(Token));
		let project = ProjectKey("github.com/stencil-hq/pi".into());
		assert!(cloud.lookup(&project).unwrap().is_none());
		let env = cloud.lookup(&project).unwrap().unwrap().env().unwrap();
		assert_eq!(env.version, 3);
		assert_eq!(env.status, EnvStatus::Building);
		assert_eq!(env.template.as_deref(), Some("env_example"));
		assert_eq!(env.commit.as_deref(), Some("active-commit"));
		assert_eq!(env.source, EnvSource::Github);
		let requests = fixture.finish();
		assert!(
			requests[0]
				.target
				.contains("project=github.com%2Fstencil-hq%2Fpi")
		);
		assert_eq!(requests[0].headers["authorization"], "Bearer account-token");
		for (state, active, expected) in [
			(None, false, EnvStatus::NotBuilt),
			(None, true, EnvStatus::Ready { built_at: jiff::Timestamp::from_second(100).unwrap() }),
			(Some("queued"), false, EnvStatus::Building),
			(Some("ready"), true, EnvStatus::Ready {
				built_at: jiff::Timestamp::from_second(100).unwrap(),
			}),
			(Some("failed"), true, EnvStatus::Failed { error: "setup broke".into() }),
		] {
			let env = serde_json::from_value::<WireEnv>(response(state, active))
				.unwrap()
				.env()
				.unwrap();
			assert_eq!(env.status, expected);
			assert_eq!(env.template.is_some(), active);
		}
	}

	#[test]
	fn create_conflict_refetches_and_patches_workspace_environment() {
		let fixture = Fixture::new(vec![
			(404, r#"{"error":"not_found"}"#.into()),
			(200, r#"{"user":{},"workspaces":[{"id":"wrk_first"},{"id":"wrk_recent"}],"lastWorkspaceId":"wrk_recent"}"#.into()),
			(409, r#"{"error":"environment_exists"}"#.into()),
			(200, response(None, false).to_string()),
			(200, response(Some("queued"), false).to_string()),
		]);
		let cloud = Cloud::new(fixture.url.clone(), Arc::new(Token));
		let project = ProjectKey("github.com/stencil-hq/pi".into());
		let root = repo();
		let saved = cloud
			.save(&project, root.path(), &record().definition)
			.unwrap()
			.env()
			.unwrap();
		assert_eq!(saved.status, EnvStatus::Building);
		let requests = fixture.finish();
		assert_eq!(requests[1].target, "/api/me");
		assert_eq!(requests[2].method, "POST");
		assert_eq!(requests[2].target, "/api/workspaces/wrk_recent/environments");
		assert_eq!(requests[4].method, "PATCH");
		assert_eq!(requests[4].target, "/api/workspaces/wrk_recent/environments/env_example");
		let creation: Value = serde_json::from_slice(&requests[2].body).unwrap();
		assert_eq!(creation["defaultBranch"], "main");
		assert_eq!(creation["projectKey"], project.0);
		assert_eq!(creation["definition"], serde_json::to_value(record().definition).unwrap());
		let patch: Value = serde_json::from_slice(&requests[4].body).unwrap();
		assert_eq!(patch.as_object().unwrap().len(), 1);
		assert_eq!(patch["definition"], creation["definition"]);
	}

	#[test]
	fn rebuild_posts_and_log_tail_is_bounded() {
		let fixture = Fixture::new(vec![
			(200, response(Some("ready"), true).to_string()),
			(201, r#"{"id":"ebd_manual","state":"queued","hasLog":false}"#.into()),
			(200, response(Some("ready"), true).to_string()),
			(200, format!("{}end", "x".repeat(70 * 1024))),
		]);
		let environments = Environments {
			backend: Backend::Stencil(Cloud::new(fixture.url.clone(), Arc::new(Token))),
		};
		let project = ProjectKey("github.com/stencil-hq/pi".into());
		environments.rebuild(&project, Path::new("unused")).unwrap();
		let log = environments.log(&project).unwrap().unwrap();
		assert_eq!(log.len(), LOG_TAIL);
		assert!(log.ends_with("end"));
		let requests = fixture.finish();
		assert_eq!(requests[1].method, "POST");
		assert!(
			requests[1]
				.target
				.ends_with("/environments/env_example/builds")
		);
		assert!(requests[3].target.ends_with("/builds/ebd_latest/log"));
	}

	#[test]
	fn stale_table_uses_age_template_and_definition_not_latest_status() {
		let temp = tempfile::tempdir().unwrap();
		let store = Store::at(temp.path().join("environments.json")).unwrap();
		let provider = provider("http://provider.invalid");
		let project = ProjectKey("github.com/stencil-hq/pi".into());
		let key = Store::key("http://provider.invalid", &project);
		let environments = Environments {
			backend: Backend::Local {
				provider,
				store: store.clone(),
				api: "http://provider.invalid".into(),
			},
		};
		for (age, template, hash, expected) in [
			(0, "team/tern-default", true, false),
			(7 * 86_400, "team/tern-default", true, false),
			(7 * 86_400 + 1, "team/tern-default", true, true),
			(-1, "team/tern-default", true, false),
			(0, "new/tern-default", true, true),
			(0, "team/tern-default", false, true),
		] {
			let mut record = record();
			let mut active = snapshot("active");
			active.template = template.into();
			if !hash {
				active.definition_hash = "old-definition".into();
			}
			record.active = Some(active);
			record.last_error = Some("latest attempt failed".into());
			let env = local_env(&project, &record);
			store.put(&mut store.state.lock(), &key, record).unwrap();
			assert_eq!(
				environments.stale(&env, jiff::Timestamp::from_second(100 + age).unwrap()),
				expected
			);
			let stencil = Environments {
				backend: Backend::Stencil(Cloud::new("http://unused.invalid".into(), Arc::new(Token))),
			};
			assert!(!stencil.stale(&env, jiff::Timestamp::from_second(100 + age).unwrap()));
		}
	}

	#[test]
	fn auth_refresh_is_bounded_and_non_exists_conflicts_are_preserved() {
		let fixture = Fixture::new(vec![(401, "{}".into()), (401, "{}".into())]);
		let cloud = Cloud::new(fixture.url.clone(), Arc::new(Token));
		assert!(matches!(cloud.lookup(&ProjectKey("project".into())), Err(EnvError::NotSignedIn)));
		assert_eq!(fixture.finish().len(), 2);
		let fixture = Fixture::new(vec![(409, r#"{"error":"other_conflict"}"#.into())]);
		let cloud = Cloud::new(fixture.url.clone(), Arc::new(Token));
		assert!(
			matches!(cloud.request("POST", "/path", "{}"), Err(EnvError::Conflict(code)) if code == "other_conflict")
		);
		fixture.finish();
	}
}
