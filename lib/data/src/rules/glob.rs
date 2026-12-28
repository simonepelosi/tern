//! Gitignore-style wildcard matching (git's `wildmatch` with
//! `WM_PATHNAME`), for the static lint.

/// Match a whole path in O(pattern × path) time and O(path) space.
/// `*` and `?` stop at `/`; a whole-part `**` spans folders.
pub(super) fn matches(pat: &[u8], mut path: &[u8]) -> bool {
	let mut p = 0;
	let mut classes = true;
	// Until the first branching wildcard, the only position is the start of
	// `path`.
	let mut reachable = Vec::new();
	while let Some(&byte) = pat.get(p) {
		let start = p;
		p += 1;
		let matched = match byte {
			b'\\' if p < pat.len() => {
				let literal = pat[p];
				p += 1;
				advance(&mut path, &mut reachable, |c| c == literal)
			},
			b'?' => advance(&mut path, &mut reachable, |c| c != b'/'),
			b'*' => {
				while pat.get(p) == Some(&b'*') {
					p += 1;
				}
				let whole = p - start == 2
					&& (start == 0 || pat[start - 1] == b'/')
					&& (p == pat.len() || pat[p] == b'/');
				if p == pat.len() {
					if whole {
						return true;
					}
					if reachable.is_empty() {
						return !path.contains(&b'/');
					}
				}
				if reachable.is_empty() {
					reachable.resize(path.len() + 1, false);
					reachable[0] = true;
				}
				let mut seen = reachable[0];
				if whole {
					// `**/` may stop immediately or just after any later slash.
					p += 1;
					for (&c, ok) in path.iter().zip(&mut reachable[1..]) {
						let after_slash = seen && c == b'/';
						seen |= *ok;
						*ok |= after_slash;
					}
				} else {
					for (&c, ok) in path.iter().zip(&mut reachable[1..]) {
						*ok |= seen && c != b'/';
						seen = *ok;
					}
				}
				continue;
			},
			b'[' if classes => {
				if let Some((set, next)) = class(pat, p) {
					p = next;
					advance(&mut path, &mut reachable, |c| set[usize::from(c)])
				} else {
					// No unescaped closing bracket remains for any later class.
					classes = false;
					advance(&mut path, &mut reachable, |c| c == b'[')
				}
			},
			literal => advance(&mut path, &mut reachable, |c| c == literal),
		};
		if !matched {
			return false;
		}
	}
	reachable.last().copied().unwrap_or(path.is_empty())
}

fn advance(path: &mut &[u8], reachable: &mut [bool], hit: impl Fn(u8) -> bool) -> bool {
	if reachable.is_empty() {
		return path.split_off_first().is_some_and(|&c| hit(c));
	}
	let mut any = false;
	for (i, &c) in path.iter().enumerate().rev() {
		let ok = reachable[i] && hit(c);
		reachable[i + 1] = ok;
		any |= ok;
	}
	reachable[0] = false;
	any
}

/// The class starting after `[`, and the offset after `]` if terminated.
fn class(pat: &[u8], mut p: usize) -> Option<([bool; 256], usize)> {
	let negated = matches!(pat.get(p), Some(b'!' | b'^'));
	if negated {
		p += 1;
	}
	let mut set = [negated; 256];
	let mut first = true;
	loop {
		let mut lo = *pat.get(p)?;
		if lo == b']' && !first {
			break;
		}
		first = false;
		if lo == b'\\' {
			p += 1;
			lo = *pat.get(p)?;
		}
		p += 1;
		let mut hi = lo;
		if pat.get(p) == Some(&b'-') && pat.get(p + 1).is_some_and(|&b| b != b']') {
			hi = pat[p + 1];
			if hi == b'\\' {
				hi = *pat.get(p + 2)?;
				p += 1;
			}
			p += 2;
		}
		if let Some(range) = set.get_mut(usize::from(lo)..=usize::from(hi)) {
			range.fill(!negated);
		}
	}
	set[usize::from(b'/')] = false;
	Some((set, p + 1))
}
