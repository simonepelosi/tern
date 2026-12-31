//! omp, the oh-my-pi coding agent's command line, as Tern's own programs
//! run it: the command (Tern's when it manages omp, [`crate::managed`],
//! else the user's), its version and the worktrees it opens tabs in.

pub(crate) mod worktree;

use crate::managed::{OMP, Root};

/// What omp that Tern starts for an agent hears of Tern, its
/// `--append-system-prompt`: it runs inside Tern, which the `tern` command
/// line drives and documents. Carly has a system prompt of her own.
pub const SYSTEM_NOTE: &str =
	"You are running inside Tern, a terminal multiplexer. The `tern` command controls it from your \
	 shell: `tern --help` lists its commands, `tern COMMAND --help` explains one (`tern ls` lists \
	 sessions, tabs and blocks; `tern split BLOCK right -- COMMAND` opens a block beside one; \
	 `tern open FILE` shows a file in a block; `tern review --base main` opens a branch review \
	 against a base in its own tab; `tern run`, `tern send` and `tern capture` type into and read \
	 other blocks). `tern docs search QUERY` searches Tern's documentation and `tern docs PAGE` \
	 prints a page of it.";

/// The version in `omp --version`'s output (`omp/18.8.6`, maybe more
/// after it).
pub fn version_in(out: &[u8]) -> Option<String> {
	String::from_utf8_lossy(out)
		.split_whitespace()
		.find_map(|word| word.strip_prefix("omp/"))
		.filter(|version| crate::managed::plain(version))
		.map(str::to_owned)
}

/// The command that runs omp for Tern's own programs.
///
/// The command starting the omp Tern's own programs run (Carly, git's AI
/// help, cloud hand-offs, the agent list's omp): Tern's once it is installed
/// ([`Root::current`]), as panes run it first ([`crate::managed::pane_path`]),
/// else the user's ([`stencil_login::omp::command`]); `None` when there is
/// neither. Tern's needs no `PATH` entry, which a running Tern on Windows
/// only sees after a restart, nor a link in the user's shells.
pub fn command() -> Option<std::process::Command> {
	match Root::locate(&OMP)
		.map(|root| root.current().to_path_buf())
		.filter(|omp| omp.is_file())
	{
		Some(own) => Some(stencil_login::omp::command_at(&own)),
		None => stencil_login::omp::command(),
	}
}

/// The omp command Carly runs on (desktop windows and the daemon's hosted
/// Carlys alike): `$TERN_CARLY_OMP` (a development build, a test's stand-in),
/// else Tern's or the user's omp ([`command`]).
pub fn carly_command() -> Result<std::process::Command, String> {
	match std::env::var_os("TERN_CARLY_OMP").filter(|p| !p.is_empty()) {
		Some(program) => Ok(stencil_login::omp::command_at(program.as_ref())),
		None => command()
			.ok_or_else(|| stencil_i18n::tr!("cli.omp.omp_not_found_carly_runs_on_omp").into_owned()),
	}
}

/// [`carly_command`] for the Carlys the daemon hosts for other devices'
/// windows (a phone, a browser tab).
///
/// A missing omp is named as this machine's, which the window asking runs
/// nothing of, as git's AI help on a host says it.
#[cfg(hosts)]
pub fn hosted_carly_command() -> Result<std::process::Command, String> {
	carly_command().map_err(|_| {
		stencil_i18n::tr!(
			"cli.omp.omp_not_found_on_carly_runs_on",
			value_1 = stencil_i18n::Arg::display(&(crate::daemon::identity::hostname())),
		)
	})
}
