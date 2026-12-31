//! The agents Tern knows: its built-ins and the user's own.

use std::{ffi::OsStr, path::PathBuf};

use crate::{
	Dirs,
	ext::Cut,
	install,
	install::Installed,
	launch, news,
	registry::{self, Registry},
};

/// One agent Tern can open a chat with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
	/// Stable id: the hello app name and, for built-ins, the CLI's name.
	pub id:         String,
	/// What the UI calls it ("Claude Code").
	pub name:       String,
	/// The CLI a user types for it (`claude`), for built-ins.
	pub cli:        Option<String>,
	/// Where its ACP entry point was found on `PATH`.
	pub cli_path:   Option<PathBuf>,
	/// How it starts speaking ACP.
	pub launch:     Launch,
	/// Where Tern learned of it.
	pub source:     Source,
	/// The adapter version Tern runs, when it has one.
	pub version:    Option<String>,
	/// Its mark.
	pub icon:       AgentIcon,
	/// What Tern installed for it, if anything.
	pub installed:  Option<Installed>,
	/// Whether it can start now (its CLI, runner or install is there).
	pub available:  bool,
	/// Whether typing its CLI in a Tern shell opens Tern's chat.
	pub typed:      bool,
	/// Whether the agent can use Tern's file and terminal tools ("host
	/// tools"). False for an agent that always reads, edits and runs
	/// commands itself (`pi-acp` never calls ACP `fs/*` or `terminal/*`):
	/// Settings › Agents then omits the switch that would do nothing.
	pub host_tools: bool,
}

/// How an agent is started so that it speaks ACP on stdio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
	/// The CLI speaks ACP itself, given `args`.
	Native {
		/// Arguments that switch it to ACP (`--acp`).
		args: Vec<String>,
	},
	/// An npm adapter Tern installs, run by node (or bun).
	Npm {
		/// The npm package.
		package: String,
		/// The version installed.
		version: String,
		/// The variable that tells the adapter where the user's CLI is.
		cli_env: &'static str,
	},
	/// The user's own command (Settings › Agents › Custom agents).
	Command {
		/// The program: a name on `PATH` or an absolute path.
		program: String,
		/// Its arguments.
		args:    Vec<String>,
		/// Environment added on top of the process's.
		env:     Vec<(String, String)>,
	},
}

/// Where Tern learned of an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
	/// Tern's own table.
	BuiltIn,
	/// The user's `settings.json`.
	Custom,
}

/// An agent's mark.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentIcon {
	/// A `stencil-icons` icon, by name (`app-claude`).
	Named(&'static str),
	/// An SVG file (the registry's icon, cached).
	Svg(PathBuf),
	/// None.
	None,
}

/// One of Tern's own agents, as the [`BUILTINS`] table lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Builtin {
	/// Its id: the hello app name and the CLI a user types.
	pub id:         &'static str,
	/// What the UI calls it.
	pub name:       &'static str,
	/// How it starts speaking ACP.
	pub launch:     BuiltinLaunch,
	/// Its id in the ACP registry (the source of its adapter's version and,
	/// without a named icon, its icon).
	pub registry:   &'static str,
	/// Where its own release notes are published.
	pub news:       news::Source,
	/// Its `stencil-icons` icon, if it has one.
	pub icon:       Option<&'static str>,
	/// The ACP entry point's binary name when it differs from the CLI a user
	/// types: Mistral Vibe's `vibe` is its TUI, and the `vibe-acp` installed
	/// beside it speaks ACP.
	pub acp_bin:    Option<&'static str>,
	/// Whether the agent can use Tern's file and terminal tools
	/// ([`Agent::host_tools`]).
	pub host_tools: bool,
}

/// How a built-in starts speaking ACP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinLaunch {
	/// The CLI speaks ACP itself, given these arguments.
	Native(&'static [&'static str]),
	/// An npm adapter Tern installs.
	Npm {
		/// The npm package.
		package: &'static str,
		/// The version used while the registry isn't loaded.
		pin:     &'static str,
		/// The variable that tells the adapter where the user's CLI is.
		cli_env: &'static str,
	},
}

const CLAUDE_ADAPTER: &str = "@agentclientprotocol/claude-agent-acp";
/// Codex's adapter package, which is also its `agentInfo.name`.
pub(crate) const CODEX_ADAPTER: &str = "@agentclientprotocol/codex-acp";
const PI_ADAPTER: &str = "pi-acp";

impl Launch {
	/// How this adapter's `session/fork` cuts at a message (AIR's extension);
	/// `None` for a launch that doesn't tell ([`ext::cut`](crate::ext::cut)).
	pub fn cut(&self) -> Option<Cut> {
		match self {
			Self::Npm { package, .. } if package == CLAUDE_ADAPTER => Some(Cut::Message),
			Self::Npm { package, .. } if package == CODEX_ADAPTER => Some(Cut::Turn),
			_ => None,
		}
	}
}

/// Tern's own agents. Typing any of their CLIs in a Tern shell opens Tern's
/// chat unless the user switches that off.
pub const BUILTINS: &[Builtin] = &[
	Builtin {
		id:         "claude",
		name:       "Claude Code",
		launch:     BuiltinLaunch::Npm {
			package: CLAUDE_ADAPTER,
			pin:     "0.118.1",
			cli_env: "CLAUDE_CODE_EXECUTABLE",
		},
		registry:   "claude-acp",
		news:       news::Source::Changelog(
			"https://raw.githubusercontent.com/anthropics/claude-code/main/CHANGELOG.md",
		),
		icon:       Some("app-claude"),
		acp_bin:    None,
		host_tools: true,
	},
	Builtin {
		id:         "codex",
		name:       "Codex",
		launch:     BuiltinLaunch::Npm {
			package: CODEX_ADAPTER,
			pin:     "2.13.0",
			cli_env: "CODEX_PATH",
		},
		registry:   "codex-acp",
		news:       news::Source::Releases { repo: "openai/codex", prefix: "rust-v" },
		icon:       Some("app-codex"),
		acp_bin:    None,
		host_tools: true,
	},
	Builtin {
		id:         "copilot",
		name:       "GitHub Copilot",
		launch:     BuiltinLaunch::Native(&["--acp"]),
		registry:   "github-copilot-cli",
		news:       news::Source::Releases { repo: "github/copilot-cli", prefix: "v" },
		icon:       None,
		acp_bin:    None,
		host_tools: true,
	},
	Builtin {
		id:         "agy",
		name:       "Antigravity",
		launch:     BuiltinLaunch::Native(&["acp"]),
		registry:   "antigravity-acp",
		news:       news::Source::Changelog(
			"https://raw.githubusercontent.com/google-antigravity/antigravity-cli/main/CHANGELOG.md",
		),
		icon:       None,
		acp_bin:    None,
		host_tools: true,
	},
	Builtin {
		id:         "vibe",
		name:       "Mistral Vibe",
		launch:     BuiltinLaunch::Native(&[]),
		registry:   "mistral-vibe",
		news:       news::Source::Changelog(
			"https://raw.githubusercontent.com/mistralai/mistral-vibe/main/CHANGELOG.md",
		),
		icon:       None,
		acp_bin:    Some("vibe-acp"),
		host_tools: true,
	},
	Builtin {
		id:         "opencode",
		name:       "OpenCode",
		launch:     BuiltinLaunch::Native(&["acp"]),
		registry:   "opencode",
		news:       news::Source::Releases { repo: "anomalyco/opencode", prefix: "v" },
		icon:       Some("provider-opencode"),
		acp_bin:    None,
		host_tools: true,
	},
	Builtin {
		id:         "pi",
		name:       "Pi",
		launch:     BuiltinLaunch::Npm {
			package: PI_ADAPTER,
			pin:     "0.0.36",
			cli_env: "PI_ACP_PI_COMMAND",
		},
		registry:   "pi-acp",
		news:       news::Source::Changelog(
			"https://raw.githubusercontent.com/earendil-works/pi/main/packages/coding-agent/CHANGELOG.md",
		),
		icon:       None,
		acp_bin:    None,
		host_tools: false,
	},
];

impl Agent {
	/// Where its release notes are published; `None` for the user's own.
	pub fn news(&self) -> Option<news::Source> {
		BUILTINS
			.iter()
			.find(|builtin| self.source == Source::BuiltIn && builtin.id == self.id)
			.map(|builtin| builtin.news)
	}
}

impl Builtin {
	/// This built-in as found under `inputs`; `runner` is whether node or bun
	/// is on `PATH`.
	fn agent(&self, inputs: &Inputs<'_>, runner: bool) -> Agent {
		let entry = inputs
			.registry
			.and_then(|registry| registry.get(self.registry));
		// The ACP entry point's binary: `acp_bin` when the CLI a user types
		// isn't itself the ACP server (Mistral Vibe's `vibe` is its TUI).
		let bin = self.acp_bin.unwrap_or(self.id);
		let cli_path = stencil_os::path::which(bin, inputs.path, None);
		let (launch, version, installed, available) = match self.launch {
			BuiltinLaunch::Native(args) => (
				Launch::Native { args: args.iter().map(|&arg| arg.to_owned()).collect() },
				None,
				None,
				cli_path.is_some(),
			),
			BuiltinLaunch::Npm { package, pin, cli_env } => {
				let version = entry
					.and_then(|entry| entry.distribution.npx.as_ref())
					.and_then(|npx| match split_version(&npx.package) {
						(name, version) if name == package => version,
						_ => None,
					})
					.unwrap_or(pin)
					.to_owned();
				let launch =
					Launch::Npm { package: package.to_owned(), version: version.clone(), cli_env };
				(
					launch,
					Some(version),
					install::installed(self.id, inputs.dirs),
					cli_path.is_some() && runner,
				)
			},
		};
		Agent {
			id: self.id.to_owned(),
			name: self.name.to_owned(),
			cli: Some(self.id.to_owned()),
			cli_path,
			launch,
			source: Source::BuiltIn,
			version,
			icon: self
				.icon
				.map_or_else(|| registry_icon(inputs.dirs, self.registry), AgentIcon::Named),
			installed,
			available,
			typed: true,
			host_tools: self.host_tools,
		}
	}
}

/// What [`detect`] looks at.
#[derive(Clone, Copy, Debug)]
pub struct Inputs<'a> {
	/// The `PATH` agents will run under.
	pub path:     &'a OsStr,
	/// Where agents are installed and the registry is cached.
	pub dirs:     &'a Dirs,
	/// The registry, when one is cached: the built-ins' adapter versions and
	/// icons.
	pub registry: Option<&'a Registry>,
	/// The user's agents.
	pub custom:   &'a [Custom],
}

/// Every agent Tern knows under `inputs`: built-ins, then the user's.
pub fn detect(inputs: &Inputs<'_>) -> Vec<Agent> {
	let runner = ["node", "bun"]
		.iter()
		.any(|runner| stencil_os::path::which(runner, inputs.path, None).is_some());
	BUILTINS
		.iter()
		.map(|builtin| builtin.agent(inputs, runner))
		.chain(
			inputs
				.custom
				.iter()
				.map(|custom| custom_agent(custom, inputs.path)),
		)
		.collect()
}

/// The user's agent `custom`; available when its program resolves on `path`.
fn custom_agent(custom: &Custom, path: &OsStr) -> Agent {
	Agent {
		id:         custom.id.clone(),
		name:       custom.name.clone(),
		cli:        None,
		cli_path:   None,
		launch:     Launch::Command {
			program: custom.command.clone(),
			args:    custom.args.clone(),
			env:     custom.env.clone(),
		},
		source:     Source::Custom,
		version:    None,
		icon:       AgentIcon::None,
		installed:  None,
		available:  launch::resolve(&custom.command, path).is_some(),
		typed:      false,
		host_tools: true,
	}
}

/// The registry's cached icon for `id`, when there is one.
fn registry_icon(dirs: &Dirs, id: &str) -> AgentIcon {
	let path = registry::icon_path(dirs, id);
	if path.is_file() {
		AgentIcon::Svg(path)
	} else {
		AgentIcon::None
	}
}

/// An npm spec split into package and version: `@scope/name@1.2.3` →
/// (`@scope/name`, `1.2.3`).
fn split_version(spec: &str) -> (&str, Option<&str>) {
	match spec.rfind('@') {
		Some(at) if at > 0 => (&spec[..at], Some(&spec[at + 1..]).filter(|v| !v.is_empty())),
		_ => (spec, None),
	}
}

/// A custom agent as settings describe it (app/tern converts its settings
/// struct into this).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Custom {
	/// Its id.
	pub id:      String,
	/// Its name.
	pub name:    String,
	/// The program.
	pub command: String,
	/// Its arguments.
	pub args:    Vec<String>,
	/// Environment added on top of the process's.
	pub env:     Vec<(String, String)>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn builtin_adapters_follow_the_registry_version() {
		let root = tempfile::tempdir().unwrap();
		let dirs = Dirs { agents: root.path().join("agents"), cache: root.path().join("cache") };
		let registry: Registry = serde_json::from_str(
			r#"{"version": "1.0.0", "agents": [{
				"id": "claude-acp", "name": "Claude Agent", "version": "0.99.0",
				"distribution": {"npx": {"package": "@agentclientprotocol/claude-agent-acp@0.99.0"}}
			}]}"#,
		)
		.unwrap();
		let agents = detect(&Inputs {
			path:     OsStr::new(""),
			dirs:     &dirs,
			registry: Some(&registry),
			custom:   &[],
		});
		let claude = agents.iter().find(|agent| agent.id == "claude").unwrap();
		assert_eq!(claude.version.as_deref(), Some("0.99.0"));
		assert!(matches!(&claude.launch, Launch::Npm { version, .. } if version == "0.99.0"));
		assert_eq!(claude.launch.cut(), Some(Cut::Message));
		let cut = |id: &str| agents.iter().find(|a| a.id == id).unwrap().launch.cut();
		assert_eq!(cut("codex"), Some(Cut::Turn));
		assert_eq!(cut("agy"), None);
	}

	#[test]
	fn vibe_launches_its_acp_entry_point() {
		let root = tempfile::tempdir().unwrap();
		let bin = root.path().join("bin");
		std::fs::create_dir(&bin).unwrap();
		let dirs = Dirs { agents: root.path().join("agents"), cache: root.path().join("cache") };
		let exec = |name: &str| {
			let file = bin.join(if cfg!(windows) {
				format!("{name}.exe")
			} else {
				name.to_owned()
			});
			std::fs::write(&file, "#!/bin/sh\n").unwrap();
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt as _;
				std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
			}
			file
		};
		let vibe = || {
			detect(&Inputs {
				path:     bin.as_os_str(),
				dirs:     &dirs,
				registry: None,
				custom:   &[],
			})
			.into_iter()
			.find(|agent| agent.id == "vibe")
			.unwrap()
		};
		// The TUI alone doesn't make ACP available.
		exec("vibe");
		let agent = vibe();
		assert!(!agent.available);
		assert_eq!(agent.cli_path, None);
		// With `vibe-acp` beside it, that entry point launches, with no
		// arguments.
		let acp = exec("vibe-acp");
		let agent = vibe();
		assert!(agent.available);
		let spec = crate::launch::spec(&agent, &dirs, bin.as_os_str()).unwrap();
		assert_eq!(spec.program, acp);
		assert!(spec.args.is_empty());
	}

	#[test]
	fn pi_uses_its_registry_adapter_and_needs_a_runner() {
		let root = tempfile::tempdir().unwrap();
		let bin = root.path().join("bin");
		std::fs::create_dir(&bin).unwrap();
		let dirs = Dirs { agents: root.path().join("agents"), cache: root.path().join("cache") };
		let registry: Registry = serde_json::from_str(
			r#"{"version": "1.0.0", "agents": [{
				"id": "pi-acp", "name": "pi ACP", "version": "0.0.99",
				"distribution": {"npx": {"package": "pi-acp@0.0.99"}}
			}]}"#,
		)
		.unwrap();
		let exec = |name: &str, ext: &str| {
			let file = bin.join(format!("{name}{ext}"));
			std::fs::write(&file, "#!/bin/sh\n").unwrap();
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt as _;
				std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
			}
		};
		let pi = |registry: Option<&Registry>| {
			detect(&Inputs { path: bin.as_os_str(), dirs: &dirs, registry, custom: &[] })
				.into_iter()
				.find(|agent| agent.id == "pi")
				.unwrap()
		};
		let cli_ext = if cfg!(windows) { ".cmd" } else { "" };
		let runner_ext = if cfg!(windows) { ".exe" } else { "" };
		// `pi` alone, with no runner (node or bun), can't start the adapter.
		exec("pi", cli_ext);
		let agent = pi(Some(&registry));
		assert!(!agent.available);
		assert!(agent.cli_path.is_some());
		assert_eq!(agent.version.as_deref(), Some("0.0.99"));
		assert!(matches!(
			&agent.launch,
			Launch::Npm { package, version, cli_env }
				if package == PI_ADAPTER && version == "0.0.99" && *cli_env == "PI_ACP_PI_COMMAND"
		));
		assert!(agent.launch.cut().is_none());
		assert!(!agent.host_tools);
		// The pin answers without a registry, and a runner makes it available.
		exec("node", runner_ext);
		let agent = pi(None);
		assert!(agent.available);
		assert_eq!(agent.version.as_deref(), Some("0.0.36"));
		assert!(matches!(&agent.launch, Launch::Npm { version, .. } if version == "0.0.36"));
	}
}
