//! Send to cloud's preferences (Settings › Hosts › Cloud).
//!
//! Who runs the machine (Stencil Cloud or a self-hosted E2B-compatible API,
//! whose key lives in the secret store under [`API_KEY_ACCOUNT`], never here),
//! its size, how long it idles before pausing, which sign-ins travel, which
//! git-ignored files go along with the checkout, and when self-hosted
//! environment snapshots rebuild.

use serde::{Deserialize, Deserializer, Serialize};
use stencil_settings::settings;

/// Secret-store account (`stencil_secrets::secrets()`) holding the
/// self-hosted E2B API key, tied to [`SelfHosted::api`]
/// ([`super::secret`]).
pub const API_KEY_ACCOUNT: &str = "e2b-api-key";

/// The fewest idle minutes before a machine pauses.
pub const PAUSE_MIN: u32 = 5;
/// The most idle minutes before a machine pauses.
pub const PAUSE_MAX: u32 = 120;

/// The ignored files that travel unless the user says otherwise: `.env`
/// files anywhere in the checkout.
pub const DEFAULT_INCLUDE: [&str; 2] = ["**/.env", "**/.env.*"];

/// A cloud machine's size (boat.dev's sandbox types).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MachineSize {
	/// 2 vCPU, 4 GB.
	Small,
	/// 4 vCPU, 8 GB.
	#[default]
	Default,
	/// 8 vCPU, 16 GB.
	Large,
}

impl MachineSize {
	/// Every size, smallest first.
	pub const ALL: [Self; 3] = [Self::Small, Self::Default, Self::Large];

	/// Its name on the wire (cloud.stencil.so's `size`) and in
	/// `settings.json`.
	pub const fn wire(self) -> &'static str {
		match self {
			Self::Small => "small",
			Self::Default => "default",
			Self::Large => "large",
		}
	}

	/// Its vCPUs.
	pub const fn vcpus(self) -> u16 {
		match self {
			Self::Small => 2,
			Self::Default => 4,
			Self::Large => 8,
		}
	}

	/// Its memory, in MiB.
	pub const fn memory_mib(self) -> u32 {
		match self {
			Self::Small => 4 * 1024,
			Self::Default => 8 * 1024,
			Self::Large => 16 * 1024,
		}
	}

	/// What the machine has, as the Hosts page shows it.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Small => "2 vCPU · 4 GB",
			Self::Default => "4 vCPU · 8 GB",
			Self::Large => "8 vCPU · 16 GB",
		}
	}

	/// The display label in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Small => stencil_i18n::tr!("core.settings_machine_size.2_vcpu_4_gb"),
			Self::Default => stencil_i18n::tr!("core.settings_machine_size.4_vcpu_8_gb"),
			Self::Large => stencil_i18n::tr!("core.settings_machine_size.8_vcpu_16_gb"),
		}
	}
}

impl<'de> Deserialize<'de> for MachineSize {
	/// The size's name; an unknown one loads the default rather than
	/// failing the whole settings file.
	fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		let name = String::deserialize(d)?;
		Ok(Self::ALL
			.into_iter()
			.find(|s| s.wire() == name)
			.unwrap_or_default())
	}
}

/// Who runs the cloud machines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
	/// Stencil Cloud (cloud.stencil.so), signed in with the Stencil account.
	#[default]
	Stencil,
	/// A self-hosted E2B-compatible API ([`SelfHosted`]).
	SelfHosted,
}

impl Provider {
	/// Every provider, in the order the Hosts page offers them.
	pub const ALL: [Self; 2] = [Self::Stencil, Self::SelfHosted];

	/// Its name in `settings.json`.
	pub const fn wire(self) -> &'static str {
		match self {
			Self::Stencil => "stencil",
			Self::SelfHosted => "self_hosted",
		}
	}

	/// Its name on the Hosts page.
	pub const fn label(self) -> &'static str {
		match self {
			Self::Stencil => "Stencil Cloud",
			Self::SelfHosted => "Self-hosted",
		}
	}

	/// The display text in the active locale.
	pub fn localized_label(self) -> std::borrow::Cow<'static, str> {
		match self {
			Self::Stencil => stencil_i18n::tr!("core.settings_provider_label.stencil_cloud"),
			Self::SelfHosted => stencil_i18n::tr!("core.settings_provider_label.self_hosted"),
		}
	}
}

impl<'de> Deserialize<'de> for Provider {
	/// The provider's name; an unknown one loads Stencil Cloud rather than
	/// failing the whole settings file.
	fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
		let name = String::deserialize(d)?;
		Ok(Self::ALL
			.into_iter()
			.find(|p| p.wire() == name)
			.unwrap_or_default())
	}
}

/// Where a self-hosted E2B-compatible API lives. Its key is not here but in
/// the secret store under [`API_KEY_ACCOUNT`].
#[settings]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SelfHosted {
	/// The E2B domain (`e2b.example.com`): the API at `api.<domain>`, the
	/// sandboxes under it.
	pub domain:      String,
	/// The API's URL when it is not `https://api.<domain>`; empty for that.
	pub api_url:     String,
	/// The sandboxes' envd URL when it is not under the domain; empty for
	/// that.
	pub sandbox_url: String,
	/// The machine template's alias stem (vmon teams write
	/// `<team>/tern`).
	pub template:    String = String::from("tern"),
}

impl SelfHosted {
	/// `api_url` when set, else `https://api.<domain>`, without a trailing
	/// slash; `None` when neither is set.
	pub fn api(&self) -> Option<String> {
		let url = self.api_url.trim().trim_end_matches('/');
		if !url.is_empty() {
			return Some(url.to_owned());
		}
		let domain = self.domain.trim();
		(!domain.is_empty()).then(|| format!("https://api.{domain}"))
	}

	/// Whether any configured URL is plain `http://`.
	pub fn insecure(&self) -> bool {
		[&self.api_url, &self.sandbox_url].into_iter().any(|u| {
			u.trim()
				.get(..7)
				.is_some_and(|s| s.eq_ignore_ascii_case("http://"))
		})
	}
}

/// Send to cloud's preferences.
#[settings]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CloudSettings {
	/// Who runs the machines.
	pub provider:           Provider,
	/// The self-hosted API, used when [`CloudSettings::provider`] is
	/// [`Provider::SelfHosted`].
	#[section]
	pub self_hosted:        SelfHosted,
	/// The machine size a Send asks for.
	pub size:               MachineSize,
	/// Idle minutes before a machine pauses, [`PAUSE_MIN`]..=[`PAUSE_MAX`]
	/// (clamped on load).
	#[serde(deserialize_with = "pause_minutes")]
	pub pause_after_min:    u32 = 15,
	/// Whether the model sign-ins (omp's provider tokens) go to the
	/// machine.
	pub send_sign_ins:      bool,
	/// Whether the GitHub sign-in (the `gh` token, else git's credential
	/// helper's) goes to the machine so clone, push and `gh` work there.
	pub github:             bool = true,
	/// Globs of git-ignored files that travel with the checkout.
	pub include:            Vec<String> = DEFAULT_INCLUDE.iter().map(|g| String::from(*g)).collect(),
	/// Days after which a self-hosted environment snapshot rebuilds after a
	/// Send.
	pub rebuild_after_days: u32 = 7,
}

/// Reads [`CloudSettings::pause_after_min`], clamped to
/// [`PAUSE_MIN`]..=[`PAUSE_MAX`].
fn pause_minutes<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
	Ok(u32::deserialize(d)?.clamp(PAUSE_MIN, PAUSE_MAX))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn unknown_size_loads_the_default() {
		let settings: CloudSettings = serde_json::from_str(r#"{"size":"huge"}"#).unwrap();
		assert_eq!(settings.size, MachineSize::Default);
		let settings: CloudSettings = serde_json::from_str(r#"{"size":"large"}"#).unwrap();
		assert_eq!(settings.size, MachineSize::Large);
	}

	#[test]
	fn defaults() {
		let settings = CloudSettings::default();
		assert_eq!(settings.provider, Provider::Stencil);
		assert_eq!(settings.self_hosted.template, "tern");
		assert!(settings.self_hosted.domain.is_empty());
		assert_eq!(settings.pause_after_min, 15);
		assert!(!settings.send_sign_ins);
		assert!(settings.github);
		assert_eq!(settings.include, DEFAULT_INCLUDE);
		assert_eq!(settings.rebuild_after_days, 7);
		assert_eq!(serde_json::from_str::<CloudSettings>("{}").unwrap(), settings);
	}

	#[test]
	fn round_trips_every_field() {
		let settings = CloudSettings {
			provider:           Provider::SelfHosted,
			self_hosted:        SelfHosted {
				domain:      "e2b.example.com".into(),
				api_url:     "http://10.0.0.2:3000".into(),
				sandbox_url: "https://sb.example.com".into(),
				template:    "acme/tern".into(),
			},
			size:               MachineSize::Large,
			pause_after_min:    30,
			send_sign_ins:      true,
			github:             false,
			include:            vec!["secrets/*".into()],
			rebuild_after_days: 3,
		};
		let json = serde_json::to_string(&settings).unwrap();
		assert!(json.contains(r#""provider":"self_hosted""#), "{json}");
		assert_eq!(serde_json::from_str::<CloudSettings>(&json).unwrap(), settings);
	}

	#[test]
	fn unknown_and_missing_fields_load_defaults() {
		let settings: CloudSettings = serde_json::from_str(
			r#"{"provider":"aws","self_hosted":{"domain":"x.dev"},"future":1,"github":false}"#,
		)
		.unwrap();
		assert_eq!(settings.provider, Provider::Stencil);
		assert_eq!(settings.self_hosted.domain, "x.dev");
		assert_eq!(settings.self_hosted.template, "tern");
		assert!(!settings.github);
		assert_eq!(settings.pause_after_min, 15);
		assert_eq!(settings.rebuild_after_days, 7);
	}

	#[test]
	fn pause_is_clamped_on_load() {
		for (raw, want) in [(0, 5), (4, 5), (5, 5), (60, 60), (120, 120), (121, 120), (9999, 120)] {
			let settings: CloudSettings =
				serde_json::from_str(&format!(r#"{{"pause_after_min":{raw}}}"#)).unwrap();
			assert_eq!(settings.pause_after_min, want, "{raw}");
		}
	}

	#[test]
	fn api_prefers_the_url_then_the_domain() {
		let mut hosted = SelfHosted::default();
		assert_eq!(hosted.api(), None);
		hosted.domain = "e2b.example.com".into();
		assert_eq!(hosted.api().as_deref(), Some("https://api.e2b.example.com"));
		hosted.api_url = "https://e2b.internal:8443".into();
		assert_eq!(hosted.api().as_deref(), Some("https://e2b.internal:8443"));
		hosted.domain.clear();
		assert_eq!(hosted.api().as_deref(), Some("https://e2b.internal:8443"));
		hosted.api_url = "  ".into();
		assert_eq!(hosted.api(), None);
	}

	#[test]
	fn insecure_when_any_url_is_plain_http() {
		let mut hosted = SelfHosted { domain: "e2b.example.com".into(), ..SelfHosted::default() };
		assert!(!hosted.insecure());
		hosted.api_url = "https://api.example.com".into();
		assert!(!hosted.insecure());
		hosted.sandbox_url = "HTTP://10.0.0.2".into();
		assert!(hosted.insecure());
		hosted.sandbox_url.clear();
		hosted.api_url = "http://localhost:3000".into();
		assert!(hosted.insecure());
		hosted.api_url = "httpx://nope".into();
		assert!(!hosted.insecure());
	}

	#[test]
	fn size_round_trips_by_wire_name() {
		for size in MachineSize::ALL {
			let json = serde_json::to_string(&size).unwrap();
			assert_eq!(json, format!("\"{}\"", size.wire()));
			assert_eq!(serde_json::from_str::<MachineSize>(&json).unwrap(), size);
		}
	}

	#[test]
	fn provider_round_trips_by_wire_name() {
		for provider in Provider::ALL {
			let json = serde_json::to_string(&provider).unwrap();
			assert_eq!(json, format!("\"{}\"", provider.wire()));
			assert_eq!(serde_json::from_str::<Provider>(&json).unwrap(), provider);
		}
	}
}
