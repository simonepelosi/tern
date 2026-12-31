//! The model and thinking level the user last picked with an agent, which its
//! new chats start on: `<state dir>/picks/<agent>.json`, replaced whole on
//! every change. The agent's own settings are never written.

use std::{fs, io, path::Path};

use serde::{Deserialize, Serialize};
use stencil_acp::registry;

use crate::sessions::agent_file;

/// One choice the user made and the agent agreed to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
	/// This model.
	Model(String),
	/// This model, whose id names its thinking level too.
	Leveled(String),
	/// This thinking level.
	Effort(String),
}

/// What an agent's new chats start on; `None` leaves it to the agent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picks {
	/// The model's id.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub model:  Option<String>,
	/// The thinking level's id.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub effort: Option<String>,
}

impl Picks {
	/// Agent `agent`'s under `state_dir`; none when missing or unreadable.
	pub fn load(state_dir: &Path, agent: &str) -> Self {
		let path = agent_file(state_dir, "picks", agent);
		let read =
			fs::read(&path).and_then(|bytes| serde_json::from_slice(&bytes).map_err(io::Error::from));
		read.unwrap_or_else(|error| {
			if error.kind() != io::ErrorKind::NotFound {
				tracing::warn!(%error, path = %path.display(), "the picked model is unreadable");
			}
			Self::default()
		})
	}

	/// Takes `pick`, made in a chat now on thinking level `effort`: a model
	/// brings that level along, a level leaves the model.
	pub fn take(&mut self, pick: Pick, effort: Option<String>) {
		match pick {
			Pick::Model(model) => *self = Self { model: Some(model), effort },
			Pick::Leveled(model) => *self = Self { model: Some(model), effort: None },
			Pick::Effort(effort) => self.effort = Some(effort),
		}
	}

	/// Keeps them as agent `agent`'s under `state_dir`.
	///
	/// # Errors
	/// The folder or the file couldn't be written.
	pub fn save(&self, state_dir: &Path, agent: &str) -> io::Result<()> {
		let bytes = serde_json::to_vec(self)?;
		registry::write_atomic(&agent_file(state_dir, "picks", agent), &bytes)
	}
}
