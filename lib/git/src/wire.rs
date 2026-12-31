//! Serde forms of the foreign types [`crate::worker::Job`] and
//! [`crate::worker::Event`] carry, so the engine can run on another host.

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use stencil_textbuf::{
	Rope,
	encoding::{Encoding, Eol, Meta, UTF_8},
};

use crate::asset::Side;

/// A borrowed [`Rope`] serialized as its text, without copying it.
struct Text<'a>(&'a Rope);

impl Serialize for Text<'_> {
	fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
		s.collect_str(self.0)
	}
}

/// A [`Rope`] as its text.
pub mod rope {
	use super::{Deserialize, Deserializer, Rope, Serializer};

	/// Writes the text.
	pub fn serialize<S: Serializer>(rope: &Rope, s: S) -> Result<S::Ok, S::Error> {
		s.collect_str(rope)
	}

	/// Reads the text.
	pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Rope, D::Error> {
		String::deserialize(d).map(Rope::from)
	}
}

/// An optional [`Rope`] as its text or null.
pub mod rope_opt {
	use super::{Deserialize, Deserializer, Rope, Serialize, Serializer, Text};

	/// Writes the text or null.
	#[expect(clippy::ref_option, reason = "the signature serde's `with` calls")]
	pub fn serialize<S: Serializer>(rope: &Option<Rope>, s: S) -> Result<S::Ok, S::Error> {
		rope.as_ref().map(Text).serialize(s)
	}

	/// Reads the text or null.
	pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Rope>, D::Error> {
		Ok(Option::<String>::deserialize(d)?.map(Rope::from))
	}
}

/// [`Eol`] on the wire.
#[derive(Clone, Copy, Serialize, Deserialize)]
enum EolWire {
	/// [`Eol::Lf`].
	Lf,
	/// [`Eol::CrLf`].
	CrLf,
	/// [`Eol::Cr`].
	Cr,
	/// [`Eol::Mixed`].
	Mixed,
}

impl From<Eol> for EolWire {
	fn from(eol: Eol) -> Self {
		match eol {
			Eol::Lf => Self::Lf,
			Eol::CrLf => Self::CrLf,
			Eol::Cr => Self::Cr,
			Eol::Mixed => Self::Mixed,
		}
	}
}

impl From<EolWire> for Eol {
	fn from(eol: EolWire) -> Self {
		match eol {
			EolWire::Lf => Self::Lf,
			EolWire::CrLf => Self::CrLf,
			EolWire::Cr => Self::Cr,
			EolWire::Mixed => Self::Mixed,
		}
	}
}

/// [`Meta`] on the wire: the encoding by name.
#[derive(Serialize, Deserialize)]
struct MetaWire {
	/// The encoding's name (unknown labels read as UTF-8).
	encoding:      String,
	/// Byte-order mark.
	bom:           bool,
	/// Line-ending style found.
	eol:           EolWire,
	/// What Enter inserts.
	newline:       EolWire,
	/// Ended with a line break.
	final_newline: bool,
}

/// A [`Meta`] with its encoding by name.
pub mod meta {
	use super::{Deserialize, Deserializer, Encoding, Meta, MetaWire, Serialize, Serializer, UTF_8};

	/// Writes the wire form.
	pub fn serialize<S: Serializer>(meta: &Meta, s: S) -> Result<S::Ok, S::Error> {
		MetaWire {
			encoding:      meta.encoding.name().to_owned(),
			bom:           meta.bom,
			eol:           meta.eol.into(),
			newline:       meta.newline.into(),
			final_newline: meta.final_newline,
		}
		.serialize(s)
	}

	/// Reads the wire form.
	pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Meta, D::Error> {
		let wire = MetaWire::deserialize(d)?;
		Ok(Meta {
			encoding:      Encoding::for_label(wire.encoding.as_bytes()).unwrap_or(UTF_8),
			bom:           wire.bom,
			eol:           wire.eol.into(),
			newline:       wire.newline.into(),
			final_newline: wire.final_newline,
		})
	}
}

/// Bytes ([`Side::Media`], [`crate::asset::Blob::Bytes`],
/// [`crate::ops::Op::SaveConflictResolution`]) as base64.
pub mod bytes {
	use serde::de::Error as _;
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::{Deserialize, Deserializer, Serializer};

	/// Writes the bytes in base64.
	pub fn serialize<T: AsRef<[u8]>, S: Serializer>(bytes: &T, s: S) -> Result<S::Ok, S::Error> {
		s.serialize_str(&STANDARD.encode(bytes.as_ref()))
	}

	/// Reads the bytes back.
	pub fn deserialize<'de, T: From<Vec<u8>>, D: Deserializer<'de>>(d: D) -> Result<T, D::Error> {
		let text = String::deserialize(d)?;
		STANDARD.decode(text).map(T::from).map_err(D::Error::custom)
	}
}

/// [`Side`] as hosts send it: this build's forms, and an older host's
/// `Image` (a preview of the picture), read as a media side with its bytes.
#[derive(Deserialize)]
pub enum SideWire {
	/// [`Side::Empty`].
	Empty,
	/// [`Side::Text`].
	Text {
		/// Bytes.
		size: u64,
		/// The LFS object id.
		lfs:  Option<String>,
	},
	/// [`Side::Media`] (an older host's binary side has no bytes).
	Binary {
		/// Bytes.
		size:  u64,
		/// The LFS object id.
		lfs:   Option<String>,
		/// The file.
		#[serde(default, with = "bytes")]
		bytes: Arc<[u8]>,
	},
	/// An older host's image side.
	Image {
		/// Its preview.
		picture: OldPicture,
		/// Bytes.
		size:    u64,
		/// The LFS object id.
		lfs:     Option<String>,
	},
	/// [`Side::TooLarge`].
	TooLarge {
		/// Bytes.
		size: u64,
		/// The LFS object id.
		lfs:  Option<String>,
	},
	/// [`Side::LfsMissing`].
	LfsMissing {
		/// The object id.
		oid:  String,
		/// The size the pointer records.
		size: u64,
	},
}

/// An older host's image preview ([`SideWire::Image`]): only its encoded
/// file is read.
#[derive(Deserialize)]
pub struct OldPicture {
	/// The encoded file.
	#[serde(with = "bytes")]
	bytes: Arc<[u8]>,
}

impl From<SideWire> for Side {
	fn from(wire: SideWire) -> Self {
		match wire {
			SideWire::Empty => Self::Empty,
			SideWire::Text { size, lfs } => Self::Text { size, lfs },
			SideWire::Binary { size, lfs, bytes } => Self::Media { size, lfs, bytes },
			SideWire::Image { picture, size, lfs } => Self::Media { size, lfs, bytes: picture.bytes },
			SideWire::TooLarge { size, lfs } => Self::TooLarge { size, lfs },
			SideWire::LfsMissing { oid, size } => Self::LfsMissing { oid, size },
		}
	}
}

/// Premultiplied pixels ([`crate::avatars::Avatar`]) as their bytes in
/// base64.
pub mod pixels {
	use serde::de::Error as _;
	use stencil_color::PremulRgba8;
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::{Deserialize, Deserializer, Serializer};

	/// Writes the bytes in base64.
	pub fn serialize<S: Serializer>(pixels: &[PremulRgba8], s: S) -> Result<S::Ok, S::Error> {
		s.serialize_str(&STANDARD.encode(bytemuck::cast_slice::<PremulRgba8, u8>(pixels)))
	}

	/// Reads the bytes back (whole pixels only).
	pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<PremulRgba8>, D::Error> {
		let text = String::deserialize(d)?;
		let bytes = STANDARD.decode(text).map_err(D::Error::custom)?;
		if !bytes.len().is_multiple_of(4) {
			return Err(D::Error::custom("pixel bytes are not whole pixels"));
		}
		Ok(bytes
			.as_chunks::<4>()
			.0
			.iter()
			.map(|px| PremulRgba8(*px))
			.collect())
	}
}

#[cfg(test)]
mod tests {
	use std::sync::Arc;

	use stencil_textbuf::{
		Rope,
		encoding::{Eol, Meta, WINDOWS_1252},
	};

	use crate::{
		GitConfig,
		ai_stage::{Unit, UnitKind},
		asset::{Assets, Blob, Side},
		avatars::Avatar,
		model::{
			Change, CommitDetail, DiffDoc, DiffRequest, DiffRow, FileBases, FileChange, FileDoc, Hunk,
			Line, LineSel, Progress, Record, ResetMode, Rev, RowKind, Scope, Snapshot, Update,
			Whitespace,
		},
		ops::{Op, Outcome},
		worker::{Event, Job, Units},
	};

	/// A diff request over a commit range.
	fn request() -> DiffRequest {
		DiffRequest {
			path:       "src/a.rs".into(),
			old_path:   Some("src/b.rs".into()),
			scope:      Scope::Range { oldest: "a".repeat(40), newest: "b".repeat(40) },
			whitespace: Whitespace::IgnoreSpace,
		}
	}

	/// An op with nested data.
	fn op() -> Op {
		Op::StageSelection {
			lines: vec![("a.rs".into(), vec![
				LineSel { old: Some(3), new: None, text: None },
				LineSel { old: None, new: Some(4), text: Some("four".into()) },
			])],
			files: vec!["b.rs".into()],
		}
	}

	/// Serializes and parses `value` back.
	fn round<T>(value: &T) -> T
	where
		T: serde::Serialize + serde::de::DeserializeOwned,
	{
		serde_json::from_str(&serde_json::to_string(value).expect("serialize")).expect("parse")
	}

	#[test]
	fn jobs_round_trip() {
		let jobs = [
			Job::Open,
			Job::Snapshot { limit: 400 },
			Job::Refresh,
			Job::Detail { id: "c".repeat(40), tree: true },
			Job::Range { oldest: "a".into(), newest: "b".into() },
			Job::Batch { ids: vec!["b".into(), "a".into()] },
			Job::Diff(request()),
			Job::Peek(request()),
			Job::File(DiffRequest { scope: Scope::Staged, ..request() }),
			Job::WholeSides(DiffRequest { scope: Scope::Staged, ..request() }),
			Job::FileHistory { path: "x".into() },
			Job::Blame { path: "x".into(), rev: Rev::Commit("a".into()) },
			Job::Patch { scope: Scope::Commit("d".into()), agents: true },
			Job::HeadMessage,
			Job::RepoPrefs,
			Job::Op(op()),
			Job::OpWithAuth {
				op:   Op::Fetch { prune: false },
				auth: crate::ops::AuthInput {
					kind:     crate::ops::AuthPromptKind::GpgPassphrase,
					username: String::new(),
					secret:   String::from("pass"),
				},
			},
			Job::Configure(GitConfig::default()),
			Job::SetVisibility(Box::new(crate::model::RefVisibility {
				exclude_tags: true,
				smart_branches: true,
				pinned_branch: Some("refs/heads/main".into()),
				..crate::model::RefVisibility::default()
			})),
			Job::StageUnits { tracked: vec!["a.rs".into()], untracked: vec!["n.txt".into()] },
			Job::Blob { spec: "HEAD:models/a.glb".into() },
			Job::CommitStats { ids: vec!["a".into(), "b".into()] },
			Job::RebasePlan {
				mode: crate::rebase::RebaseMode::Rebase,
				base: Some("main".into()),
				shas: Vec::new(),
			},
			Job::Op(Op::InteractiveRebase {
				base:          Some("main".into()),
				steps:         vec![crate::rebase::RebasePlanStep::pick("a".repeat(40))],
				auto_stash:    true,
				expected_head: Some("b".repeat(40)),
			}),
			Job::MergeConflict { path: "conflict.rs".into() },
			Job::Op(Op::SaveConflictResolution {
				path:     "conflict.rs".into(),
				content:  b"resolved\n".to_vec(),
				stage:    true,
				expected: crate::merge::ConflictStamp {
					stages:   [Some("1".into()), None, Some("3".into())],
					worktree: Some(u64::MAX),
				},
			}),
			Job::Op(Op::TakeConflictSide {
				path: "conflict.rs".into(),
				side: crate::merge::ConflictSide::Ours,
			}),
			Job::Op(Op::MarkAllResolved),
		];
		for job in jobs {
			assert_eq!(round(&job), job);
		}
		// Older wire payloads omitting `expected_head` deserialize with `None`.
		let legacy = r#"{"InteractiveRebase":{"base":"main","steps":[{"sha":"aaa","operation":"Pick","message":null}],"auto_stash":false}}"#;
		let parsed: Op = serde_json::from_str(legacy).expect("parse legacy InteractiveRebase");
		assert_eq!(parsed, Op::InteractiveRebase {
			base:          Some("main".into()),
			steps:         vec![crate::rebase::RebasePlanStep::pick("aaa")],
			auto_stash:    false,
			expected_head: None,
		});
		// SaveConflictResolution::content must be base64-encoded on the wire.
		let save = Job::Op(Op::SaveConflictResolution {
			path:     "conflict.rs".into(),
			content:  b"resolved\n".to_vec(),
			stage:    true,
			expected: crate::merge::ConflictStamp::default(),
		});
		let json = serde_json::to_value(&save).unwrap();
		assert!(
			json["Op"]["SaveConflictResolution"]["content"].is_string(),
			"expected base64 string for content, got {json}"
		);
	}

	#[test]
	fn events_round_trip() {
		let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";
		let doc = DiffDoc {
			request:     request(),
			old_label:   "old".into(),
			new_label:   "new".into(),
			rows:        vec![DiffRow { kind: RowKind::Hunk, old: None, new: None }, DiffRow {
				kind: RowKind::Changed,
				old:  Some(Line {
					no:    1,
					text:  "a".into(),
					mark:  Some((0, 1)),
					marks: vec![(0, 1)],
					raw:   None,
				}),
				new:  Some(Line {
					no:    1,
					text:  "b".into(),
					mark:  None,
					marks: Vec::new(),
					raw:   None,
				}),
			}],
			hunks:       vec![Hunk {
				row:       0,
				header:    "@@ -1 +1 @@".into(),
				old_start: 1,
				old_lines: 1,
				new_start: 1,
				new_lines: 1,
			}],
			binary:      true,
			adds:        1,
			dels:        1,
			patchable:   false,
			assets:      Some(Box::new(Assets {
				old: Side::Media { size: 26, lfs: None, bytes: Arc::from(&png[..]) },
				new: Side::LfsMissing { oid: "e".into(), size: 9 },
			})),
			mode_change: None,
			submodule:   None,
		};
		let file = FileDoc {
			path:   "w.txt".into(),
			rev:    Rev::Commit("f".into()),
			text:   Rope::from("caf\u{e9}\n"),
			stored: Meta {
				encoding:      WINDOWS_1252,
				bom:           false,
				eol:           Eol::CrLf,
				newline:       Eol::CrLf,
				final_newline: true,
			},
			lossy:  false,
			size:   6,
			binary: false,
			bases:  FileBases { index: Some(Rope::from("cafe\n")), head: None },
		};
		let detail = CommitDetail {
			id:              "a".into(),
			subject:         "s".into(),
			body:            "b".into(),
			author:          "A".into(),
			email:           "a@x".into(),
			time:            1,
			committer:       "C".into(),
			committer_email: "c@x".into(),
			commit_time:     2,
			parents:         vec!["p".into()],
			files:           vec![FileChange {
				path:     "f".into(),
				old_path: None,
				change:   Change::Modified,
				adds:     1,
				dels:     0,
				binary:   false,
				stamp:    0,
			}],
			tree:            Some(vec!["f".into()]),
			conflicts:       Vec::new(),
			signature:       None,
			co_authors:      Vec::new(),
		};
		let events = [
			Event::Snapshot(Box::new(Snapshot { name: "repo".into(), ..Snapshot::default() })),
			Event::Detail(Box::new(detail)),
			Event::DiffStream(Box::new(Update {
				old_offset: 1,
				old_lines:  vec!["a".into()],
				new_offset: 0,
				new_lines:  Vec::new(),
				progress:   Progress { old_lines: 2, old_done: true, ..Progress::default() },
			})),
			Event::Peek(crate::worker::Peeked::Doc(Box::new(doc.clone()))),
			Event::Peek(crate::worker::Peeked::Unsupported),
			Event::Diff(Box::new(doc)),
			Event::File(Box::new(file.clone())),
			Event::WholeSides(Box::new(file)),
			Event::FileHistory {
				path:     "x".into(),
				commits:  Vec::new(),
				changes:  vec![Some(Change::Modified)],
				paths:    vec![("x".into(), Some("old_x".into()))],
				has_more: true,
			},
			Event::Blame { path: "x".into(), rev: Rev::Worktree, blame: Box::default() },
			Event::Done { op: op(), result: Err("nope".into()) },
			Event::Done {
				op:     Op::Stage(vec!["a".into()]),
				result: Ok(Outcome {
					message:   "ok".into(),
					commit:    Some(crate::ops::CommitOutcome {
						id:    "b".into(),
						amend: false,
						push:  Some(true),
					}),
					record:    Some(Record::Head {
						before: "a".into(),
						after:  "b".into(),
						mode:   ResetMode::Hard,
						label:  "reset".into(),
					}),
					unchanged: false,
				}),
			},
			Event::Failed { what: "diff".into(), error: "boom".into() },
			Event::StageUnits(Ok(Units {
				units: vec![Unit {
					path:      "a.rs".into(),
					lines:     Some(vec![LineSel { old: None, new: Some(2), text: None }]),
					untracked: false,
					kind:      UnitKind::Hunk,
					change:    Some("+b".into()),
				}],
				paths: vec!["a.rs".into()],
			})),
			Event::StageUnits(Err("too many".into())),
			Event::Blob {
				spec: ":0:m/a.glb".into(),
				blob: Blob::Bytes { bytes: Arc::from(&b"glTF\0"[..]), lfs: Some("e".into()) },
			},
			Event::Blob { spec: "HEAD:x".into(), blob: Blob::Missing },
			Event::Blob { spec: "HEAD:x".into(), blob: Blob::TooLarge { size: 9 } },
			Event::Blob { spec: "HEAD:x".into(), blob: Blob::LfsMissing { oid: "e".into(), size: 9 } },
			Event::Blob { spec: "HEAD:x".into(), blob: Blob::Failed("boom".into()) },
			Event::CommitStats(vec![("a".into(), crate::graph::CommitStat {
				files:     2,
				additions: 5,
				deletions: 1,
			})]),
			Event::RebasePlan(Ok(vec![crate::rebase::RebaseStep::new("a", "msg")])),
			Event::RebasePlan(Err("nope".into())),
			Event::MergeConflict(Box::new(crate::merge::MergeDoc {
				path:          "conflict.rs".into(),
				operation:     Some(crate::model::OperationKind::Merge),
				left:          crate::merge::SideMeta::default(),
				right:         crate::merge::SideMeta::default(),
				kind:          crate::merge::ConflictKind::Text { hunks: Vec::new() },
				eol:           crate::merge::LineEnding::Lf,
				final_newline: true,
				encoding:      crate::Encoding::Utf8,
				stamp:         crate::merge::ConflictStamp::default(),
				edited:        true,
			})),
		];
		for event in events {
			assert_eq!(round(&event), event);
		}
	}

	#[test]
	fn avatars_round_trip_with_base64_pixels() {
		let avatar = Avatar {
			width:  2,
			height: 1,
			pixels: vec![
				stencil_color::PremulRgba8([1, 2, 3, 4]),
				stencil_color::PremulRgba8([5, 6, 7, 255]),
			],
		};
		let json = serde_json::to_string(&avatar).expect("serialize");
		assert!(json.contains("\"AQIDBAUGB/8=\""), "{json}");
		assert_eq!(round(&avatar), avatar);
	}

	#[test]
	fn media_sides_read_older_hosts_forms() {
		let media = Side::Media { size: 3, lfs: None, bytes: Arc::from(&b"a\0b"[..]) };
		// On the wire as `Binary`, which older windows read (without bytes).
		let json = serde_json::to_string(&media).expect("serialize");
		assert_eq!(json, r#"{"Binary":{"size":3,"lfs":null,"bytes":"YQBi"}}"#);
		// An older host's binary side: its size only.
		let old: Side = serde_json::from_str(r#"{"Binary":{"size":7,"lfs":"e"}}"#).expect("parse");
		assert_eq!(old, Side::Media { size: 7, lfs: Some("e".into()), bytes: Arc::from(&[][..]) });
		// An older host's image side: its picture's bytes.
		let json = r#"{"Image":{"picture":{"width":1,"height":1,"svg":false,"bytes":"YQBi"},"size":3,"lfs":null}}"#;
		assert_eq!(serde_json::from_str::<Side>(json).expect("parse"), media);
	}

	#[test]
	fn legacy_file_history_event_omitting_changes_and_has_more() {
		let json = r#"{"FileHistory":{"path":"src/a.rs","commits":[]}}"#;
		let event: Event = serde_json::from_str(json).expect("parse legacy FileHistory");
		assert_eq!(event, Event::FileHistory {
			path:     "src/a.rs".into(),
			commits:  Vec::new(),
			changes:  Vec::new(),
			paths:    Vec::new(),
			has_more: false,
		});
	}
}
