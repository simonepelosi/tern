//! Comparing Tern releases for remote hosts and plugin manifests.

/// A manifest names a plain release, never a range or pre-release.
#[cfg(native)]
pub(crate) fn is_release(version: &str) -> bool {
	let mut parts = version.split('.');
	let number = |p: &str| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u64>().is_ok();
	(0..3).all(|_| parts.next().is_some_and(number)) && parts.next().is_none()
}

/// Whether `theirs` predates `ours`. Unknown versions return `false`.
///
/// Compare numeric parts (missing parts are 0), a pre-release (`-rc.1`)
/// before its release. Ignore build metadata (`+…`).
pub fn older(theirs: &str, ours: &str) -> bool {
	let (Some((a, a_pre)), Some((b, b_pre))) = (parse(theirs), parse(ours)) else {
		return false;
	};
	let len = a.len().max(b.len());
	let part = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
	for i in 0..len {
		match part(&a, i).cmp(&part(&b, i)) {
			std::cmp::Ordering::Less => return true,
			std::cmp::Ordering::Greater => return false,
			std::cmp::Ordering::Equal => {},
		}
	}
	a_pre && !b_pre
}

/// A version's numeric parts and whether it is a pre-release.
fn parse(version: &str) -> Option<(Vec<u64>, bool)> {
	let version = version.trim();
	let version = version.split('+').next().unwrap_or(version);
	let (core, pre) = match version.split_once('-') {
		Some((core, _)) => (core, true),
		None => (version, false),
	};
	let parts = core
		.split('.')
		.map(|p| p.parse().ok())
		.collect::<Option<Vec<u64>>>()?;
	Some((parts, pre))
}
