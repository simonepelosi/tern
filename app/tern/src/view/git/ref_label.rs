//! Shared presentation of git ref labels, ordering and upstream badges.

use std::cmp::Ordering;

use stencil_git::model::{RefKind, RefLabel};
use tern_icons::Icon;

/// Ref groups the `+N` chip's hover popover shows at most (its menu pages
/// through them all).
pub(super) const MAX_REF_GROUPS: usize = 100;

/// Maximum displayed ahead/behind count before clamping to `"99+"`.
pub(super) const UPSTREAM_CAP: u32 = 99;

/// Ref identity needed to choose an icon.
pub(super) struct Identity {
	/// Ref kind.
	pub kind:     RefKind,
	/// Whether the branch is local.
	pub local:    bool,
	/// Whether it is checked out.
	pub head:     bool,
	/// Whether a [`RefKind::Worktree`] is an ovnfs checkout.
	pub checkout: bool,
}

/// Icon for a ref kind, accounting for the checked-out branch.
pub(super) const fn icon(identity: Identity) -> Icon {
	match identity.kind {
		RefKind::Branch if identity.local && identity.head => Icon::Check,
		RefKind::Branch if identity.local => Icon::Branch,
		RefKind::Branch => Icon::Globe,
		RefKind::Tag => Icon::Tag,
		RefKind::Worktree if identity.checkout => CHECKOUT,
		RefKind::Worktree => Icon::Layers,
		RefKind::Head => Icon::Commit,
	}
}

/// The icon of an ovnfs checkout: a copy laid over the folder.
pub(super) const CHECKOUT: Icon = Icon::Cards;

/// Ref group type priority: `worktree > head (local) > remote > tag`.
/// Detached `HEAD` and checked-out `head` take priority above this tier.
pub(super) const fn group_type_priority(label: &RefLabel) -> u8 {
	match label.kind {
		RefKind::Worktree => 3,
		RefKind::Branch if label.local => 2,
		RefKind::Branch => 1,
		RefKind::Tag => 0,
		RefKind::Head => 4,
	}
}

/// How many underlying refs a [`RefLabel`] group represents (local + remotes).
pub(super) fn group_size(label: &RefLabel) -> usize {
	match label.kind {
		RefKind::Branch => usize::from(label.local) + label.remotes.len(),
		RefKind::Tag | RefKind::Worktree | RefKind::Head => 1,
	}
}

/// Whether `label` matches `pinned` (a full ref name like `refs/heads/main`).
pub(super) fn label_is_pinned(label: &RefLabel, pinned: Option<&str>) -> bool {
	let Some(pinned) = pinned else {
		return false;
	};
	match label.kind {
		RefKind::Branch => {
			(label.local
				&& pinned
					.strip_prefix("refs/heads/")
					.is_some_and(|n| n == label.name))
				|| label.remotes.iter().any(|r| {
					pinned
						.strip_prefix("refs/remotes/")
						.and_then(|rest| rest.strip_prefix(r.as_str()))
						.and_then(|rest| rest.strip_prefix('/'))
						.is_some_and(|n| n == label.name)
				})
		},
		RefKind::Tag => pinned
			.strip_prefix("refs/tags/")
			.is_some_and(|n| n == label.name),
		RefKind::Head => pinned == "HEAD",
		RefKind::Worktree => false,
	}
}

/// Allocation-free byte-wise ASCII case-insensitive comparison.
fn cmp_ascii_ignore_case(a: &str, b: &str) -> Ordering {
	for (ab, bb) in a.bytes().zip(b.bytes()) {
		let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
		if ord != Ordering::Equal {
			return ord;
		}
	}
	a.len().cmp(&b.len())
}

/// Strict `RefZone` sort comparator:
/// `HEAD > pinned > worktree > head (local) > remote > tag > groupSize (desc) >
/// alpha`.
pub(super) fn cmp_ref_group(a: &RefLabel, b: &RefLabel, pinned: Option<&str>) -> Ordering {
	let a_head = a.head || a.kind == RefKind::Head;
	let b_head = b.head || b.kind == RefKind::Head;
	b_head
		.cmp(&a_head)
		.then_with(|| label_is_pinned(b, pinned).cmp(&label_is_pinned(a, pinned)))
		.then_with(|| group_type_priority(b).cmp(&group_type_priority(a)))
		.then_with(|| group_size(b).cmp(&group_size(a)))
		.then_with(|| cmp_ascii_ignore_case(&a.name, &b.name))
		.then_with(|| a.name.cmp(&b.name))
}

/// The first `limit` of `refs` in [`cmp_ref_group`] order, without sorting
/// the rest (a commit may carry thousands of tags).
pub(super) fn ordered_groups<'a>(
	refs: &'a [RefLabel],
	pinned: Option<&str>,
	limit: usize,
) -> Vec<&'a RefLabel> {
	let mut groups: Vec<&RefLabel> = refs.iter().collect();
	super::refs::least(&mut groups, limit, |a, b| cmp_ref_group(a, b, pinned));
	groups
}

/// Formats an upstream ahead/behind count, capping values above
/// [`UPSTREAM_CAP`] at `"99+"`.
pub(super) fn cap_count(count: u32) -> String {
	if count > UPSTREAM_CAP {
		String::from("99+")
	} else {
		count.to_string()
	}
}

/// Context-specific spelling and classes for a ref label.
#[derive(Clone, Copy)]
pub(super) enum Style {
	/// Peek card styling and full names.
	Peek,
	/// Inspector styling and names.
	Inspector,
}

/// Computes `(base_class, kind_class, text, icon)` for a ref label.
pub(super) fn describe(
	label: &RefLabel,
	style: Style,
) -> (&'static str, &'static str, String, Icon) {
	match style {
		Style::Peek => {
			let class = match label.kind {
				RefKind::Branch if label.local => "br",
				RefKind::Branch => "rm",
				RefKind::Tag => "tg",
				RefKind::Worktree => "wt",
				RefKind::Head => "hd",
			};
			let text = match (label.kind, label.local, label.remotes.as_slice()) {
				(RefKind::Branch, false, [remote, ..]) => format!("{remote}/{}", label.name),
				(RefKind::Branch, true, remotes) if !remotes.is_empty() => {
					format!("{} · {}", label.name, remotes.join(", "))
				},
				(RefKind::Head, ..) => String::from("HEAD"),
				_ => label.name.clone(),
			};
			let icon = icon(Identity {
				kind:     label.kind,
				local:    label.local,
				head:     label.head,
				checkout: label.checkout,
			});
			("kpk-ref", class, text, icon)
		},
		Style::Inspector => {
			let class = match label.kind {
				RefKind::Branch if label.head => "head",
				RefKind::Branch if label.local => "branch",
				RefKind::Branch => "remote",
				RefKind::Tag => "tag",
				RefKind::Worktree => "worktree",
				RefKind::Head => "head",
			};
			let text = match (label.kind, label.local, label.remotes.as_slice()) {
				(RefKind::Branch, true, [_, ..]) => {
					format!("{} · {}", label.name, label.remotes.join(", "))
				},
				_ => label.name.clone(),
			};
			// The inspector marks any head branch, including a remote, with a
			// check.
			let icon = icon(Identity {
				kind:     label.kind,
				local:    label.local || label.head,
				head:     label.head,
				checkout: label.checkout,
			});
			("ki-ref", class, text, icon)
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn label(kind: RefKind, name: &str, local: bool, remotes: &[&str], head: bool) -> RefLabel {
		RefLabel {
			kind,
			name: name.to_owned(),
			local,
			remotes: remotes.iter().map(|r| (*r).to_owned()).collect(),
			head,
			checkout: false,
		}
	}

	#[test]
	fn ordered_groups_applies_strict_priority_size_and_alpha() {
		let refs = [
			label(RefKind::Tag, "v2", false, &[], false),
			label(RefKind::Tag, "v1", false, &[], false),
			label(RefKind::Branch, "z-remote", false, &["origin"], false),
			label(RefKind::Branch, "a-remote-multi", false, &["origin", "upstream"], false),
			label(RefKind::Branch, "beta", true, &[], false),
			label(RefKind::Branch, "alpha", true, &[], false),
			label(RefKind::Branch, "synced", true, &["origin"], false),
			label(RefKind::Worktree, "wt-b", false, &[], false),
			label(RefKind::Worktree, "wt-a", false, &[], false),
			label(RefKind::Branch, "main", true, &["origin"], true),
		];
		let names: Vec<&str> = ordered_groups(&refs, None, usize::MAX)
			.into_iter()
			.map(|r| r.name.as_str())
			.collect();
		assert_eq!(names, [
			"main",           // HEAD
			"wt-a",           // worktree alpha
			"wt-b",           // worktree alpha
			"synced",         // head (local) groupSize 2
			"alpha",          // head (local) groupSize 1 alpha
			"beta",           // head (local) groupSize 1 alpha
			"a-remote-multi", // remote groupSize 2
			"z-remote",       // remote groupSize 1
			"v1",             // tag alpha
			"v2",             // tag alpha
		]);
	}

	#[test]
	fn ordered_groups_keeps_the_first_of_the_whole_order() {
		let refs: Vec<RefLabel> = (0..150)
			.rev()
			.map(|i| label(RefKind::Tag, &format!("t{i:03}"), false, &[], false))
			.collect();
		let groups = ordered_groups(&refs, None, 100);
		assert_eq!(groups.len(), 100);
		assert_eq!(groups[0].name, "t000");
		assert_eq!(groups[99].name, "t099");
	}

	#[test]
	fn cap_count_clamps_above_99() {
		assert_eq!(cap_count(0), "0");
		assert_eq!(cap_count(99), "99");
		assert_eq!(cap_count(100), "99+");
		assert_eq!(cap_count(999), "99+");
	}

	#[test]
	fn ascii_case_insensitive_order_matches_lowercase_and_breaks_ties() {
		let refs = [
			label(RefKind::Branch, "beta", true, &[], false),
			label(RefKind::Branch, "alpha", true, &[], false),
			label(RefKind::Branch, "Alpha", true, &[], false),
			label(RefKind::Branch, "A", true, &[], false),
		];
		let names: Vec<&str> = ordered_groups(&refs, None, usize::MAX)
			.into_iter()
			.map(|r| r.name.as_str())
			.collect();
		assert_eq!(names, ["A", "Alpha", "alpha", "beta"]);
	}
}
