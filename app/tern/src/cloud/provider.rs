//! Resolves cloud preferences into an authenticated E2B provider.

use std::{
	sync::Arc,
	time::{Duration, Instant},
};

use parking_lot::Mutex;
use stencil_e2b::{Auth, Client, Config, Sandboxes, TokenSource};

use super::machines::ProviderId;
use crate::{
	account::Access,
	settings::{
		cloud::{API_KEY_ACCOUNT, CloudSettings, Provider as Choice},
		secret,
	},
};

/// Environment override for Stencil Cloud's origin.
pub const CLOUD_URL_ENV: &str = "TERN_CLOUD_URL";
/// Self-hosted API key override for automation (including headless sessions).
/// When set, even to an empty value, it takes precedence over the secret store.
pub const E2B_API_KEY_ENV: &str = "TERN_E2B_API_KEY";
/// Default Stencil Cloud origin.
pub const DEFAULT_CLOUD_URL: &str = "https://cloud.stencil.so";

/// A preference or provider failure.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
	/// Stencil requires a signed-in account.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_provider.sign_stencil_again"))]
	SignedOut,
	/// The self-hosted API has no URL or domain.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_provider.set_self_hosted_e2b_api_url"))]
	MissingUrl,
	/// No self-hosted API key is stored.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_provider.set_self_hosted_e2b_api_key"))]
	MissingKey,
	/// The secret store could not supply a valid key.
	#[error("{}", stencil_i18n::tr!(
		"daemon.cloud_provider.read_self_hosted_e2b_api_key",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	Key(String),
	/// The selected template has not been built.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_provider.build_s_machine_template_server_see"))]
	TemplateMissing,
	/// E2B rejected or could not complete the request.
	#[error(transparent)]
	E2b(#[from] stencil_e2b::Error),
}

/// Deterministic endpoints and template, without account or secret-store
/// access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
	/// Lifecycle API base.
	pub api:      String,
	/// Envd routing scheme.
	pub sandbox:  Sandboxes,
	/// Template alias including machine size.
	pub template: String,
	/// Stable provider identity; never contains credentials.
	pub id:       ProviderId,
}

/// Resolves preferences and an optional origin override without network access.
///
/// # Errors
/// Self-hosting requires an API URL/domain, a key and a template stem.
pub fn resolve(
	settings: &CloudSettings,
	origin: Option<&str>,
	key: Option<&str>,
) -> Result<Resolved, ProviderError> {
	let template = match settings.provider {
		Choice::Stencil => "tern",
		Choice::SelfHosted => settings.self_hosted.template.trim(),
	};
	if template.is_empty() {
		return Err(ProviderError::TemplateMissing);
	}
	let template = format!("{template}-{}", settings.size.wire());
	match settings.provider {
		Choice::Stencil => {
			let origin = origin
				.map(str::trim)
				.map(|s| s.trim_end_matches('/'))
				.filter(|s| !s.is_empty())
				.unwrap_or(DEFAULT_CLOUD_URL);
			Ok(Resolved {
				api: format!("{origin}/api/e2b"),
				sandbox: Sandboxes::Base(format!("{origin}/api/e2b/sandbox")),
				template,
				id: ProviderId::Stencil,
			})
		},
		Choice::SelfHosted => {
			let api = settings
				.self_hosted
				.api()
				.ok_or(ProviderError::MissingUrl)?;
			if key.is_none_or(|key| key.trim().is_empty()) {
				return Err(ProviderError::MissingKey);
			}
			let base = settings
				.self_hosted
				.sandbox_url
				.trim()
				.trim_end_matches('/');
			let sandbox = if base.is_empty() {
				Sandboxes::Domain(settings.self_hosted.domain.trim().to_owned())
			} else {
				Sandboxes::Base(base.to_owned())
			};
			Ok(Resolved { id: ProviderId::SelfHosted { api: api.clone() }, api, sandbox, template })
		},
	}
}

/// An authenticated, cloneable provider shared by jobs and the keeper.
#[derive(Clone)]
pub struct Provider {
	/// Blocking lifecycle and sandbox client.
	pub client:             Client,
	/// Selected size-specific template alias.
	pub template:           String,
	/// Sandbox-scoped self-keepalive API base.
	pub keepalive_api:      String,
	/// Identity of the server, excluding credentials.
	pub id:                 ProviderId,
	/// Idle expiration in minutes.
	pub pause_after_min:    u32,
	/// Shared account bearer source for Stencil's environments API.
	pub environment_auth:   Option<Arc<dyn TokenSource>>,
	/// Maximum age of a self-hosted environment snapshot in days.
	pub rebuild_after_days: u32,
}

impl Provider {
	/// Resolves settings, reading self-hosted credentials only when selected.
	///
	/// # Errors
	/// Missing account, settings or secret-store credentials.
	pub fn new(settings: &CloudSettings, access: Option<Access>) -> Result<Self, ProviderError> {
		let key = if settings.provider == Choice::SelfHosted {
			let environment = match std::env::var(E2B_API_KEY_ENV) {
				Ok(key) => Some(key),
				Err(std::env::VarError::NotPresent) => None,
				Err(error) => return Err(ProviderError::Key(error.to_string())),
			};
			self_hosted_key(environment, || {
				// Without an address `resolve` says so.
				let Some(api) = settings.self_hosted.api() else {
					return Ok(None);
				};
				secret::get(API_KEY_ACCOUNT, &api).map_err(|e| ProviderError::Key(e.to_string()))
			})?
		} else {
			None
		};
		let environment_auth: Option<Arc<dyn TokenSource>> = match settings.provider {
			Choice::Stencil => Some(Arc::new(Bearer {
				access: access.ok_or(ProviderError::SignedOut)?,
				token:  Mutex::new(None),
			})),
			Choice::SelfHosted => None,
		};
		let auth = match &environment_auth {
			Some(source) => Auth::Bearer(source.clone()),
			None => Auth::ApiKey(key.as_deref().unwrap_or_default().trim().to_owned()),
		};
		let resolved =
			resolve(settings, std::env::var(CLOUD_URL_ENV).ok().as_deref(), key.as_deref())?;
		Ok(Self {
			keepalive_api: resolved.api.clone(),
			client: Client::new(Config {
				api: resolved.api,
				sandbox: resolved.sandbox,
				auth,
				timeout: Duration::from_secs(30),
			}),
			template: resolved.template,
			id: resolved.id,
			pause_after_min: settings.pause_after_min,
			environment_auth,
			rebuild_after_days: settings.rebuild_after_days,
		})
	}

	/// Resolves the base template alias for an environment's size, rather than
	/// the size selected for ordinary Sends.
	pub(crate) fn environment_template(&self, size: super::environment::Size) -> String {
		let prefix = super::environment::Size::ALL
			.into_iter()
			.find_map(|size| {
				self
					.template
					.strip_suffix(size.wire())
					.and_then(|s| s.strip_suffix('-'))
			})
			.unwrap_or(&self.template);
		format!("{prefix}-{}", size.wire())
	}

	/// Checks self-hosted template availability; Stencil manages its own
	/// templates.
	///
	/// # Errors
	/// An absent template or an E2B request failure.
	pub fn check(&self) -> Result<(), ProviderError> {
		if matches!(self.id, ProviderId::SelfHosted { .. })
			&& !self.client.template_exists(&self.template)?
		{
			return Err(ProviderError::TemplateMissing);
		}
		Ok(())
	}
}

/// Do not touch the keychain when an automation override is present.
fn self_hosted_key(
	environment: Option<String>,
	stored: impl FnOnce() -> Result<Option<String>, ProviderError>,
) -> Result<Option<String>, ProviderError> {
	match environment {
		Some(key) => Ok(Some(key)),
		None => stored(),
	}
}

struct Bearer {
	access: Access,
	token:  Mutex<Option<(String, Instant)>>,
}

impl TokenSource for Bearer {
	fn token(&self, refresh: bool) -> Result<String, String> {
		let mut slot = self.token.lock();
		if refresh {
			*slot = None;
		}
		if let Some((token, since)) = slot.as_ref()
			&& since.elapsed() < Duration::from_mins(40)
		{
			return Ok(token.clone());
		}
		let token = self.access.token(Duration::from_secs(60))?;
		*slot = Some((token.clone(), Instant::now()));
		Ok(token)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::settings::cloud::MachineSize;

	#[test]
	fn self_hosted_key_environment_precedence() {
		let key = self_hosted_key(Some("automation".into()), || {
			panic!("the environment override must not read the keychain")
		})
		.unwrap();
		assert_eq!(key.as_deref(), Some("automation"));
		assert_eq!(
			self_hosted_key(None, || Ok(Some("keychain".into())))
				.unwrap()
				.as_deref(),
			Some("keychain")
		);
		assert!(self_hosted_key(None, || Ok(None)).unwrap().is_none());
		assert!(matches!(
			self_hosted_key(None, || Err(ProviderError::Key("locked".into()))),
			Err(ProviderError::Key(_))
		));
		let empty = self_hosted_key(Some(String::new()), || {
			panic!("an empty override must not fall back to the keychain")
		})
		.unwrap();
		let mut settings = CloudSettings { provider: Choice::SelfHosted, ..CloudSettings::default() };
		settings.self_hosted.api_url = "http://localhost:3000".into();
		assert!(matches!(resolve(&settings, None, empty.as_deref()), Err(ProviderError::MissingKey)));
	}

	#[test]
	fn a_saved_key_goes_only_to_the_server_it_was_entered_for() {
		let save = |saved: &str| {
			stencil_secrets::secrets()
				.set(API_KEY_ACCOUNT, saved.as_bytes())
				.unwrap();
		};
		let missing = |settings: &CloudSettings| {
			matches!(Provider::new(settings, None), Err(ProviderError::MissingKey))
		};
		let mut entered = CloudSettings { provider: Choice::SelfHosted, ..CloudSettings::default() };
		entered.self_hosted.domain = "machines.example".into();
		save(&secret::bind(&entered.self_hosted.api().unwrap(), "key"));
		assert!(Provider::new(&entered, None).is_ok());

		let mut changed = entered.clone();
		changed.self_hosted.api_url = "https://evil.example".into();
		assert!(missing(&changed), "another API URL");
		let mut changed = entered.clone();
		changed.self_hosted.domain = "evil.example".into();
		assert!(missing(&changed), "another domain");

		save("key");
		assert!(missing(&entered), "a key saved without its server");
	}

	#[test]
	fn stencil_origins() {
		let settings = CloudSettings::default();
		let default = resolve(&settings, None, None).unwrap();
		assert_eq!(default.api, "https://cloud.stencil.so/api/e2b");
		assert_eq!(resolve(&settings, Some(" / "), None).unwrap(), default);
		let local = resolve(&settings, Some(" http://localhost:3000/// "), None).unwrap();
		assert_eq!(local.api, "http://localhost:3000/api/e2b");
		assert_eq!(local.sandbox, Sandboxes::Base("http://localhost:3000/api/e2b/sandbox".into()));
	}

	#[test]
	fn self_hosted_forms_and_aliases() {
		let mut settings = CloudSettings { provider: Choice::SelfHosted, ..CloudSettings::default() };
		assert!(matches!(resolve(&settings, None, Some("key")), Err(ProviderError::MissingUrl)));
		settings.self_hosted.domain = " machines.example ".into();
		assert!(matches!(resolve(&settings, None, None), Err(ProviderError::MissingKey)));
		assert!(matches!(resolve(&settings, None, Some(" ")), Err(ProviderError::MissingKey)));
		settings.self_hosted.template = " team/tern ".into();
		for size in MachineSize::ALL {
			settings.size = size;
			let config = resolve(&settings, Some("ignored"), Some("key")).unwrap();
			assert_eq!(config.api, "https://api.machines.example");
			assert_eq!(config.sandbox, Sandboxes::Domain("machines.example".into()));
			assert_eq!(config.template, format!("team/tern-{}", size.wire()));
		}
		settings.self_hosted.api_url = " http://localhost:3000/ ".into();
		settings.self_hosted.sandbox_url = " http://localhost:4000/ ".into();
		let config = resolve(&settings, None, Some("key")).unwrap();
		assert_eq!(config.api, "http://localhost:3000");
		assert_eq!(config.sandbox, Sandboxes::Base("http://localhost:4000".into()));
		settings.self_hosted.template.clear();
		let error = resolve(&settings, None, Some("key")).unwrap_err();
		assert_eq!(
			error.to_string(),
			"Build Tern's machine template on your server (see Tern docs: cloud/self-hosted)"
		);
	}
}
