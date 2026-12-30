//! Portable environment definitions and stable identities for git projects.

use std::{
	collections::BTreeMap,
	fmt,
	path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use stencil_encoding::hex;
use stencil_git::{GitConfig, GitError, Repo};

/// A cloud environment's machine size, shared with the cloud preferences.
pub use crate::settings::cloud::MachineSize as Size;

/// The scripts, working directory and non-secret environment for a cloud
/// project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
	/// Absolute machine directory, or a directory relative to its user's home
	/// (`~/…`).
	pub dir:         String,
	/// The machine resources used to build and run the environment.
	#[serde(deserialize_with = "deserialize_size")]
	pub size:        Size,
	/// Required, idempotent setup script, run before an environment is saved.
	pub setup:       String,
	/// Incremental script run after sending a checkout to this environment.
	#[serde(default)]
	pub maintenance: String,
	/// Script used to start the project's services.
	#[serde(default)]
	pub start:       String,
	/// Non-secret variables passed to the project's scripts; keys must be shell
	/// identifiers.
	#[serde(default)]
	pub env:         BTreeMap<String, String>,
	/// Project guidance, limited to 16 KiB of UTF-8.
	#[serde(default)]
	pub notes:       String,
}

// Preferences intentionally tolerate unknown sizes; portable definitions do
// not.
fn deserialize_size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Size, D::Error> {
	let name = String::deserialize(d)?;
	Size::ALL
		.into_iter()
		.find(|size| size.wire() == name)
		.ok_or_else(|| serde::de::Error::unknown_variant(&name, &["small", "default", "large"]))
}

/// Why an environment definition cannot be used on a machine.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DefinitionError {
	/// Setup must contain a command, not just whitespace.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_environment.environment_setup_must_empty"))]
	EmptySetup,
	/// Notes exceed the 16 KiB UTF-8 limit.
	#[error("{}", stencil_i18n::tr!(
		"daemon.cloud_environment.environment_notes_exceed_16_kib_bytes",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	NotesTooLong(usize),
	/// A directory must be absolute or start with the home shorthand `~/`.
	#[error("{}", stencil_i18n::tr!(
		"daemon.cloud_environment.environment_directory_must_absolute_home_relative",
	))]
	InvalidDir,
	/// An environment key is not an ASCII shell identifier.
	#[error("{}", stencil_i18n::tr!(
		"daemon.cloud_environment.environment_variable_key_must_match_za",
		value_1 = format!("{:?}", _0),
	))]
	InvalidEnvKey(String),
}

impl Definition {
	/// Checks script, notes, directory and environment key constraints before
	/// using this definition.
	pub fn validate(&self) -> Result<(), DefinitionError> {
		if self.setup.trim().is_empty() {
			return Err(DefinitionError::EmptySetup);
		}
		if self.notes.len() > 16 * 1024 {
			return Err(DefinitionError::NotesTooLong(self.notes.len()));
		}
		// These are machine (Linux) paths, independent of the laptop's platform.
		if !(self.dir.starts_with('/') || self.dir.starts_with("~/")) {
			return Err(DefinitionError::InvalidDir);
		}
		for key in self.env.keys() {
			let mut bytes = key.bytes();
			let first_valid = bytes
				.next()
				.is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
			if !first_valid || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
				return Err(DefinitionError::InvalidEnvKey(key.clone()));
			}
		}
		Ok(())
	}

	/// Compact UTF-8 JSON with all seven keys present and lexicographically
	/// sorted. Environment keys are sorted too; HTML, slashes and Unicode
	/// separators stay literal.
	pub fn canonical_json(&self) -> String {
		#[derive(Serialize)]
		struct Canonical<'a> {
			dir:         &'a str,
			env:         &'a BTreeMap<String, String>,
			maintenance: &'a str,
			notes:       &'a str,
			setup:       &'a str,
			size:        Size,
			start:       &'a str,
		}
		serde_json::to_string(&Canonical {
			dir:         &self.dir,
			env:         &self.env,
			maintenance: &self.maintenance,
			notes:       &self.notes,
			setup:       &self.setup,
			size:        self.size,
			start:       &self.start,
		})
		.expect("serializing strings and a string map cannot fail")
	}

	/// Lowercase hexadecimal SHA-256 of [`Self::canonical_json`].
	pub fn hash(&self) -> String {
		hex::encode(&Sha256::digest(self.canonical_json().as_bytes()))
	}
}

/// A normalized upstream `host/path`, or `root:<commit>` for a local project.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProjectKey(
	/// The project's portable string identity.
	pub String,
);

impl fmt::Display for ProjectKey {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl ProjectKey {
	/// A network git remote's [`stencil_git::forge::remote_key`]. Local paths
	/// and `file://` remotes have no portable host/path identity.
	pub fn from_remote(remote: &str) -> Option<Self> {
		stencil_git::forge::remote_key(remote).map(Self)
	}

	/// Identifies the checkout containing `root`, selecting its upstream exactly
	/// as cloud does. Without a portable remote, uses the lexicographically
	/// smallest root commit of HEAD.
	pub fn of(root: &Path) -> Result<Self, ProjectKeyError> {
		let repo = Repo::open(root, GitConfig::default())?;
		let branch = match repo.git(&["symbolic-ref", "--quiet", "--short", "HEAD"]) {
			Ok(branch) => Some(branch.trim().to_owned()),
			Err(GitError::Failed { code: Some(1), .. }) => None,
			Err(error) => return Err(error.into()),
		};
		let (remote, _) = crate::cloud::capture::upstream(&repo, branch.as_deref())
			.map_err(ProjectKeyError::Upstream)?;
		if let Some(key) = remote.and_then(|remote| Self::from_remote(&remote.url)) {
			return Ok(key);
		}
		let roots = repo.git(&["rev-list", "--max-parents=0", "HEAD"])?;
		let first = roots
			.lines()
			.map(str::trim)
			.filter(|s| !s.is_empty())
			.min()
			.ok_or(ProjectKeyError::NoRootCommit)?;
		Ok(Self(format!("root:{first}")))
	}
}

/// Why a checkout's project identity could not be determined.
#[derive(Debug, thiserror::Error)]
pub enum ProjectKeyError {
	/// Opening the checkout or running git failed.
	#[error(transparent)]
	Git(#[from] GitError),
	/// Send to cloud's upstream selection failed.
	#[error("{}", stencil_i18n::tr!(
		"daemon.cloud_environment.determine_project_upstream",
		value_1 = stencil_i18n::Arg::display(&_0),
	))]
	Upstream(String),
	/// HEAD has no root commit.
	#[error("{}", stencil_i18n::tr!("daemon.cloud_environment.project_has_no_root_commit"))]
	NoRootCommit,
}

/// The environment installed on a machine (`~/.config/tern/environment.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentFile {
	/// Portable identity of the installed project.
	pub project:         ProjectKey,
	/// Environment definition version.
	pub version:         u64,
	/// Canonical definition's SHA-256.
	pub definition_hash: String,
	/// Commit used to build the environment.
	pub commit:          String,
	/// Installed project directory on the machine.
	pub dir:             String,
	/// Incremental maintenance script.
	pub maintenance:     String,
	/// Service startup script.
	pub start:           String,
	/// Non-secret variables for service startup, including after resume.
	#[serde(default)]
	pub env:             BTreeMap<String, String>,
	/// Whether the sent checkout has been applied after building.
	pub applied:         bool,
}

impl EnvironmentFile {
	/// Resolves the machine's environment file from `$HOME`.
	pub fn path() -> PathBuf {
		PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
			.join(".config/tern/environment.json")
	}
}

#[cfg(test)]
mod tests {
	use std::process::Command;

	use super::*;

	#[derive(Deserialize)]
	struct DefinitionFixture {
		name:       String,
		definition: Definition,
		canonical:  String,
		hash:       String,
	}

	#[test]
	fn definitions_match_shared_fixtures() {
		let fixtures: Vec<DefinitionFixture> =
			serde_json::from_str(include_str!("../../goldens/fixtures/cloud/definitions.json"))
				.unwrap();
		assert!(fixtures.len() >= 6);
		for case in fixtures {
			case.definition.validate().unwrap();
			assert_eq!(case.definition.canonical_json(), case.canonical, "{}", case.name);
			assert_eq!(case.definition.hash(), case.hash, "{}", case.name);
			assert_eq!(case.hash, hex::encode(&Sha256::digest(case.canonical.as_bytes())));
		}
	}

	#[test]
	fn definitions_are_strict_and_apply_only_documented_defaults() {
		let definition: Definition =
			serde_json::from_str(r#"{"dir":"~/pi","size":"default","setup":"true"}"#).unwrap();
		assert_eq!(definition.size, Size::Default);
		assert!(definition.maintenance.is_empty());
		assert!(definition.start.is_empty());
		assert!(definition.env.is_empty());
		assert!(definition.notes.is_empty());
		let value = serde_json::to_value(&definition).unwrap();
		assert_eq!(serde_json::from_value::<Definition>(value.clone()).unwrap(), definition);
		let mut unknown = value.clone();
		unknown["extra"] = serde_json::json!(true);
		assert!(serde_json::from_value::<Definition>(unknown).is_err());
		let mut bad_size = value.clone();
		bad_size["size"] = serde_json::json!("huge");
		assert!(serde_json::from_value::<Definition>(bad_size).is_err());
		for required in ["dir", "size", "setup"] {
			let mut missing = value.clone();
			missing.as_object_mut().unwrap().remove(required);
			assert!(serde_json::from_value::<Definition>(missing).is_err());
		}
	}

	#[test]
	fn validation_checks_setup_utf8_notes_and_machine_paths() {
		let mut definition: Definition =
			serde_json::from_str(r#"{"dir":"~/pi","size":"small","setup":"true"}"#).unwrap();
		for setup in ["", " \n\t"] {
			definition.setup = setup.into();
			assert_eq!(definition.validate(), Err(DefinitionError::EmptySetup));
		}
		definition.setup = "true".into();
		definition.notes = "é".repeat(8192);
		assert!(definition.validate().is_ok());
		definition.notes.push('é');
		assert_eq!(definition.validate(), Err(DefinitionError::NotesTooLong(16386)));
		definition.notes.clear();
		for dir in ["", "~", "pi", "./pi", "../pi", "~other/pi"] {
			definition.dir = dir.into();
			assert_eq!(definition.validate(), Err(DefinitionError::InvalidDir));
		}
		for dir in ["~/pi", "/home/user/pi", "/"] {
			definition.dir = dir.into();
			assert!(definition.validate().is_ok());
		}
	}

	#[test]
	fn validation_requires_ascii_shell_environment_keys() {
		let mut definition: Definition =
			serde_json::from_str(r#"{"dir":"~/pi","size":"default","setup":"true"}"#).unwrap();
		for key in ["", "1NAME", "BAD-NAME", "BAD.NAME", "BAD=NAME", " NAME", "NAME\n", "ÉTAT"] {
			definition.env.clear();
			definition.env.insert(key.into(), "value".into());
			assert_eq!(
				definition.validate(),
				Err(DefinitionError::InvalidEnvKey(key.into())),
				"{key:?}"
			);
		}
		definition.env.clear();
		for key in ["_", "_1", "a", "A", "NODE_ENV", "name123", "a_Z09"] {
			definition
				.env
				.insert(key.into(), "value\nwith arbitrary characters".into());
		}
		assert!(definition.validate().is_ok());
	}

	#[test]
	fn project_keys_match_shared_fixtures() {
		#[derive(Deserialize)]
		struct Fixture {
			remote: String,
			key:    Option<String>,
		}
		let fixtures: Vec<Fixture> =
			serde_json::from_str(include_str!("../../goldens/fixtures/cloud/project-keys.json"))
				.unwrap();
		assert!(fixtures.len() >= 12);
		for case in fixtures {
			assert_eq!(
				ProjectKey::from_remote(&case.remote).map(|key| key.0),
				case.key,
				"{}",
				case.remote
			);
		}
	}

	fn git(root: &Path, args: &[&str]) -> String {
		let output = Command::new("git")
			.arg("-C")
			.arg(root)
			.args([
				"-c",
				"user.name=Tern",
				"-c",
				"user.email=tern@example.invalid",
				"-c",
				"commit.gpgsign=false",
			])
			.args(args)
			.env("GIT_CONFIG_NOSYSTEM", "1")
			.env("GIT_CONFIG_GLOBAL", root.join("no-global-config"))
			.env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
			.env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
			.output()
			.unwrap();
		assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
		String::from_utf8(output.stdout).unwrap().trim().to_owned()
	}

	fn repository() -> tempfile::TempDir {
		let dir = tempfile::tempdir().unwrap();
		git(dir.path(), &["init", "--initial-branch=main"]);
		git(dir.path(), &["commit", "--allow-empty", "-m", "root"]);
		dir
	}

	#[test]
	fn checkout_identity_uses_roots_and_upstream_precedence() {
		let dir = repository();
		let root = dir.path();
		let sha = git(root, &["rev-parse", "HEAD"]);
		assert_eq!(ProjectKey::of(root).unwrap().0, format!("root:{sha}"));
		git(root, &["remote", "add", "origin", "https://GitHub.com/Owner/Repo.git"]);
		assert_eq!(ProjectKey::of(root).unwrap().0, "github.com/owner/repo");
		git(root, &["remote", "add", "upstream", "git@gitlab.com:Group/Project.git"]);
		git(root, &["config", "branch.main.remote", "upstream"]);
		git(root, &["config", "branch.main.merge", "refs/heads/main"]);
		assert_eq!(ProjectKey::of(root).unwrap().0, "gitlab.com/Group/Project");
		git(root, &["config", "branch.main.remote", "."]);
		assert_eq!(ProjectKey::of(root).unwrap().0, "github.com/owner/repo");
		git(root, &["checkout", "--detach"]);
		assert_eq!(ProjectKey::of(root).unwrap().0, "github.com/owner/repo");
		git(root, &["remote", "remove", "origin"]);
		assert_eq!(ProjectKey::of(root).unwrap().0, "gitlab.com/Group/Project");
	}

	#[test]
	fn smallest_root_is_stable_for_unrelated_histories() {
		let dir = repository();
		let root = dir.path();
		let first = git(root, &["rev-parse", "HEAD"]);
		git(root, &["checkout", "--orphan", "other"]);
		git(root, &["commit", "--allow-empty", "-m", "other root"]);
		let second = git(root, &["rev-parse", "HEAD"]);
		git(root, &["merge", "--allow-unrelated-histories", "--no-edit", "main"]);
		assert_eq!(ProjectKey::of(root).unwrap().0, format!("root:{}", first.min(second)));
	}

	#[test]
	fn missing_repository_and_unborn_local_repository_are_errors() {
		let dir = tempfile::tempdir().unwrap();
		assert!(matches!(ProjectKey::of(dir.path()), Err(ProjectKeyError::Git(_))));
		git(dir.path(), &["init", "--initial-branch=main"]);
		assert!(matches!(ProjectKey::of(dir.path()), Err(ProjectKeyError::Git(_))));
	}

	#[test]
	fn machine_environment_file_round_trips() {
		let file = EnvironmentFile {
			project:         ProjectKey("github.com/owner/repo".into()),
			version:         3,
			definition_hash: "a".repeat(64),
			commit:          "b".repeat(40),
			dir:             "/home/user/pi".into(),
			maintenance:     "bun install".into(),
			start:           "bun run dev".into(),
			env:             BTreeMap::new(),
			applied:         false,
		};
		let value = serde_json::to_value(&file).unwrap();
		assert_eq!(value["project"], "github.com/owner/repo");
		assert_eq!(value["applied"], false);
		assert_eq!(serde_json::from_value::<EnvironmentFile>(value.clone()).unwrap(), file);
		let mut legacy = value;
		legacy.as_object_mut().unwrap().remove("env");
		assert!(
			serde_json::from_value::<EnvironmentFile>(legacy)
				.unwrap()
				.env
				.is_empty()
		);
		let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
		assert_eq!(EnvironmentFile::path(), home.join(".config/tern/environment.json"));
	}
}
