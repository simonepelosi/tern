//! Headless world commands for GitHub blocks (`view::world`): answer from
//! fixture files, open a page, move along, and wait for the answers.

use stencil_harness::{CommandError, Settle};
use stencil_window::grammar::Grammar;

use super::Tern;
use crate::{
	github::{Source, Target},
	session::file::Where,
	view::{fixture::Fixture, services::Capability},
};

/// App time a page gets after its answers landed (ms).
const SETTLED_MS: f64 = 300.0;

/// World commands for GitHub blocks.
#[derive(Clone, Debug, PartialEq, Eq, Grammar)]
pub enum Script {
	/// Answers GitHub queries from the fixture files under `dir`
	/// (`<dir>/<owner>/<name>/<file>`, each what `gh` printed for one call).
	#[op("github fixtures {dir}")]
	Fixtures(Fixture),
	/// Opens github.com page `url` in a GitHub block in a new tab.
	#[op("github open {url}")]
	Open(String),
	/// Shows github.com page `url` in the focused GitHub block, as a click
	/// on its link would.
	#[op("github go {url}")]
	Go(String),
	/// Waits until every GitHub answer asked for landed, a remote pane's
	/// repository included.
	#[op("github wait")]
	Wait,
}

impl Script {
	/// Runs it.
	pub fn run(&self, app: &mut Tern) -> Result<Settle<Tern>, CommandError> {
		let settle = Settle::Until { done: settled, then: SETTLED_MS };
		match self {
			Self::Fixtures(dir) => {
				let wake = app.service_wake(Capability::GitHub);
				app.github
					.start(Source::Fixtures(dir.path().to_owned()), wake);
				app.render();
				Ok(settle)
			},
			Self::Open(url) => {
				let target = parse(url)?;
				app.session.open_github(target, Where::Tab);
				app.render();
				Ok(settle)
			},
			Self::Go(url) => {
				let id = app
					.session
					.focused()
					.filter(|p| p.is_github())
					.map(|p| p.id)
					.ok_or_else(|| CommandError::Failed(String::from("no focused GitHub block")))?;
				super::navigate(app, id, parse(url)?);
				Ok(settle)
			},
			Self::Wait => Ok(settle),
		}
	}
}

/// The page `url` names.
fn parse(url: &str) -> Result<Target, CommandError> {
	Target::parse(url).ok_or_else(|| CommandError::Failed(format!("`{url}` is no GitHub page")))
}

/// Whether every GitHub answer asked for landed.
fn settled(app: &Tern) -> bool {
	app.github_finding.is_none() && !app.github.busy()
}
