//! Going to a pane or tab by its id.
//!
//! Programs name panes and tabs by the ids their daemon gave them: a pane
//! reads its own from `$TERN_PANE`, `tern ls` lists them all, and Copy pane
//! ID and Copy tab ID put them on the clipboard. Such an id leads back to
//! what it names ([`Place`]) from the palette (typed or pasted whole, on any
//! host), from terminal output ([`ids`], found by [`super::termlinks`] on the
//! pane's own host) and from `tern://pane/<id>` and `tern://tab/<id>` links
//! ([`Link`]), printed by a program or opened by the system.

use std::{iter, ops::Range};

use stencil_i18n::tr;
use stencil_kit::ToastLevel;

use super::Tern;
use crate::session::{
	Pane, Session,
	hosts::{self, HostId, LOCAL},
};

/// The least number read as an id in terminal output.
///
/// A daemon hands each connection its own block of 2^32 ids, so only a new
/// daemon's very first window has smaller ones: numbers as ordinary as `7`,
/// which output holds everywhere.
const LEAST: u64 = 1 << 32;

/// A pane or tab this window holds, by its (host-tagged) session id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
	/// A pane, in a tab or parked.
	Pane(u64),
	/// A tab.
	Tab(u64),
}

impl Place {
	/// What this window holds under `id`, as host `host`'s daemon numbers it.
	pub fn live(session: &Session, host: HostId, id: u64) -> Option<Self> {
		if hosts::native(id) != id {
			return None;
		}
		let id = hosts::tagged(host, id);
		if session.pane(id).is_some() {
			Some(Self::Pane(id))
		} else {
			session.tab_by_id(id).map(|tab| Self::Tab(tab.id))
		}
	}

	/// What `text`, an id and nothing else, names on each host.
	pub fn named(session: &Session, text: &str) -> impl Iterator<Item = Self> {
		let id = text
			.bytes()
			.all(|b| b.is_ascii_digit())
			.then(|| text.parse().ok())
			.flatten();
		id.into_iter().flat_map(move |id| {
			session
				.hosts()
				.iter()
				.filter_map(move |host| Self::live(session, host.id, id))
		})
	}

	/// What the window calls it.
	pub fn title(self, session: &Session) -> String {
		match self {
			Self::Pane(id) => session.pane(id).map_or_default(Pane::label),
			Self::Tab(id) => session
				.tab_by_id(id)
				.map_or_default(|tab| session.tab_title(tab)),
		}
	}

	/// The session it is in; a parked pane's is the one it is parked in.
	pub fn space(self, session: &Session) -> Option<u64> {
		match self {
			Self::Pane(id) => session.pane_space(id),
			Self::Tab(id) => session.tab_by_id(id).map(|tab| tab.space),
		}
	}

	/// Shows and focuses it, switching session and tab; a tab keeps the
	/// focus it had.
	pub fn go(self, app: &mut Tern) {
		match self {
			Self::Pane(id) => {
				app.session.focus(id);
				app.render();
			},
			Self::Tab(id) => {
				if let Some(index) = app.session.tab_index(id) {
					super::tabbar::select(app, index);
				}
			},
		}
	}
}

/// What a [`Link`] names, by its daemon's id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
	/// `tern://pane/<id>`.
	Pane(u64),
	/// `tern://tab/<id>`.
	Tab(u64),
}

impl Target {
	/// The daemon's id.
	pub const fn id(self) -> u64 {
		match self {
			Self::Pane(id) | Self::Tab(id) => id,
		}
	}

	/// The pane or tab this window holds for it on host `host`; `None` also
	/// when the id is the other kind's.
	pub fn live(self, session: &Session, host: HostId) -> Option<Place> {
		Place::live(session, host, self.id()).filter(|place| {
			matches!((self, place), (Self::Pane(_), Place::Pane(_)) | (Self::Tab(_), Place::Tab(_)))
		})
	}
}

/// A link to a pane or tab: `tern://pane/<id>[?host=<name>]`, or `tab`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
	/// What it leads to.
	pub target: Target,
	/// The host whose daemon numbered it, by name; `None`: the host of the
	/// pane that printed the link, else this machine.
	pub host:   Option<String>,
}

impl Link {
	/// Reads a link; `None` for anything but a well-formed one (unknown query
	/// fields are skipped).
	pub fn parse(url: &str) -> Option<Self> {
		let parsed = url::Url::parse(url.trim()).ok()?;
		if parsed.scheme() != "tern" {
			return None;
		}
		let id = parsed
			.path()
			.strip_prefix('/')?
			.parse()
			.ok()
			.filter(|&id| hosts::native(id) == id)?;
		// Only a web scheme's host reads back in lower case.
		let target = match parsed.host_str()?.to_ascii_lowercase().as_str() {
			"pane" => Target::Pane(id),
			"tab" => Target::Tab(id),
			_ => return None,
		};
		let host = parsed
			.query_pairs()
			.find(|(key, _)| key == "host")
			.map(|(_, name)| name.trim().to_owned())
			.filter(|name| !name.is_empty());
		Some(Self { target, host })
	}
}

/// Whether `url` is meant as a [`Link`], whatever is wrong with it.
pub fn is_link(url: &str) -> bool {
	["tern://pane", "tern://tab"].iter().any(|prefix| {
		let url = url.trim();
		url.get(..prefix.len())
			.is_some_and(|head| head.eq_ignore_ascii_case(prefix))
			&& matches!(url.as_bytes().get(prefix.len()), None | Some(b'/' | b'?'))
	})
}

/// Follows link `url` clicked in pane `pane`, whose host numbered the id
/// unless the link names another; `false` for any other link.
pub fn follow(app: &mut Tern, pane: u64, url: &str) -> bool {
	if !is_link(url) {
		return false;
	}
	let Some(mut link) = Link::parse(url) else {
		malformed(app, url);
		return true;
	};
	let host = hosts::host_of(pane);
	// Its host is known here; names, which `open` goes by, can repeat.
	if link.host.is_none()
		&& let Some(place) = link.target.live(&app.session, host)
	{
		place.go(app);
		return true;
	}
	if link.host.is_none() && host != LOCAL {
		link.host = app.session.host(host).map(|h| h.name.clone());
	}
	open(app, link);
	true
}

/// Goes to what `link` names, or says why it can't. A desktop window also
/// looks for it in this machine's other windows ([`super::session_link`]).
#[cfg(desktop)]
pub fn open(app: &mut Tern, link: Link) {
	super::session_link::open_place(app, link);
}

/// Goes to what `link` names, or says why it can't.
#[cfg(not(desktop))]
pub fn open(app: &mut Tern, link: Link) {
	let host = match &link.host {
		None => Some(LOCAL),
		Some(name) => app
			.session
			.hosts()
			.iter()
			.find(|h| h.name == *name)
			.map(|h| h.id),
	};
	match host.and_then(|host| link.target.live(&app.session, host)) {
		Some(place) => place.go(app),
		None => gone(app, link.target),
	}
}

/// Says that `url` is not a link Tern can follow.
pub(super) fn malformed(app: &mut Tern, url: &str) {
	tracing::warn!(url, "not a pane or tab link Tern takes");
	stencil_kit::toast_level(
		&mut app.ui,
		ToastLevel::Error,
		&tr!("stage.session_link.tern_can_t_open_this_link"),
		&tr!("stage.jump.not_a_link_to_a_pane_or_tab"),
	);
}

/// Says that nothing open has `target`'s id.
pub(super) fn gone(app: &mut Tern, target: Target) {
	let title = match target {
		Target::Pane(_) => tr!("stage.jump.no_open_pane_has_this_id"),
		Target::Tab(_) => tr!("stage.jump.no_open_tab_has_this_id"),
	};
	stencil_kit::toast_level(&mut app.ui, ToastLevel::Error, &title, &target.id().to_string());
}

/// The numbers in `chars` that may be ids, and where they are: whole ones of
/// [`LEAST`] or more, not part of a word, a path, a decimal or a UUID.
pub fn ids(chars: &[char]) -> impl Iterator<Item = (Range<usize>, u64)> {
	let mut at = 0;
	iter::from_fn(move || {
		loop {
			let start = at + chars[at..].iter().position(char::is_ascii_digit)?;
			let digits = digits_at(chars, start);
			at = digits.end;
			if let Some(id) = id_of(chars, &digits) {
				return Some((digits, id));
			}
		}
	})
}

/// The one of [`ids`] that character `i` of `chars` is in.
pub fn id_at(chars: &[char], i: usize) -> Option<(Range<usize>, u64)> {
	if !chars.get(i)?.is_ascii_digit() {
		return None;
	}
	let digits = digits_at(chars, i);
	let id = id_of(chars, &digits)?;
	Some((digits, id))
}

/// The run of digits around the digit at `i`.
fn digits_at(chars: &[char], i: usize) -> Range<usize> {
	let start = chars[..i]
		.iter()
		.rposition(|c| !c.is_ascii_digit())
		.map_or(0, |before| before + 1);
	let end = chars[i..]
		.iter()
		.position(|c| !c.is_ascii_digit())
		.map_or(chars.len(), |n| i + n);
	start..end
}

/// The id the run `digits` writes, if it may be one ([`ids`]).
fn id_of(chars: &[char], digits: &Range<usize>) -> Option<u64> {
	let joins = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '/' | '\\' | '@');
	let before = chars[..digits.start].last();
	if chars[digits.start] == '0' || before.is_some_and(|&c| c == '.' || joins(c)) {
		return None;
	}
	match chars[digits.end..] {
		[c, ..] if joins(c) => return None,
		// `….log` and `…:12` go on; a sentence's own mark ends the number.
		['.' | ':', c, ..] if c.is_ascii_alphanumeric() => return None,
		_ => {},
	}
	chars[digits.clone()]
		.iter()
		.try_fold(0u64, |id, c| id.checked_mul(10)?.checked_add(u64::from(c.to_digit(10)?)))
		.filter(|&id| id >= LEAST && hosts::native(id) == id)
}

#[cfg(test)]
mod tests {
	use std::env;

	use super::*;
	use crate::settings::Settings;

	/// The numbers in `text` read as ids.
	fn read(text: &str) -> Vec<u64> {
		let chars: Vec<char> = text.chars().collect();
		let found: Vec<_> = ids(&chars).collect();
		for i in 0..chars.len() {
			let here = found.iter().find(|(span, _)| span.contains(&i)).cloned();
			assert_eq!(id_at(&chars, i), here, "{text:?} at {i}");
		}
		found.into_iter().map(|(_, id)| id).collect()
	}

	#[test]
	fn ids_are_read_as_agents_and_tern_ls_write_them() {
		const ID: u64 = 189_682_935_660_565;
		for text in [
			"189682935660565",
			"Tab 1 middle (189682935660565), adding keep-screen-on…",
			"see 189682935660565.",
			"\"id\":189682935660565,",
			"TERN_PANE=189682935660565",
			"pane 189682935660565: running",
			"面板189682935660565です",
		] {
			assert_eq!(read(text), [ID], "{text:?}");
		}
		assert_eq!(read("189682935660565 189128884879505"), [ID, 189_128_884_879_505]);
	}

	#[test]
	fn numbers_that_belong_to_something_else_are_no_ids() {
		for text in [
			"7 of 1234567890",
			"0189682935660565",
			"0.189682935660565",
			"189682935660565.log",
			"189682935660565:12",
			"/tmp/189682935660565",
			"run-189682935660565",
			"a189682935660565",
			"550e8400-e29b-41d4-a716-446655440000",
			// Past what a daemon hands out, and past what a `u64` holds.
			"99999999999999999",
			"99999999999999999999999999",
		] {
			assert_eq!(read(text), Vec::<u64>::new(), "{text:?}");
		}
	}

	#[test]
	fn links_name_a_pane_or_tab_and_maybe_its_host() {
		let link = |target, host: Option<&str>| Some(Link { target, host: host.map(str::to_owned) });
		assert_eq!(Link::parse("tern://pane/42"), link(Target::Pane(42), None));
		assert_eq!(Link::parse(" TERN://Tab/42 "), link(Target::Tab(42), None));
		assert_eq!(
			Link::parse("tern://pane/42?host=dev%20box&x=1"),
			link(Target::Pane(42), Some("dev box"))
		);
		assert_eq!(Link::parse("tern://pane/42?host="), link(Target::Pane(42), None));
		// Meant as one, but none: Tern says so instead of asking the system.
		for bad in
			["tern://pane", "tern://pane/", "tern://tab/x", "tern://pane/42/7", "tern://tab/-1"]
		{
			assert!(is_link(bad) && Link::parse(bad).is_none(), "{bad}");
		}
		let tagged = format!("tern://pane/{}", hosts::tagged(1, 42));
		assert_eq!(Link::parse(&tagged), None, "a window's own numbering is no daemon's");
		for other in ["tern://panes/42", "tern://omp?v=1&pane=42", "https://pane/42"] {
			assert!(!is_link(other) && Link::parse(other).is_none(), "{other}");
		}
	}

	#[test]
	fn following_a_link_switches_session_tab_and_pane() {
		let mut app = Tern::new(Session::new(Settings::default(), env::temp_dir(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		let home = app.session.focus_id().expect("a pane");
		let first = app.session.tab().expect("a tab").id;
		app.session.new_space(Some(String::from("away")));
		let away = app.session.focus_id().expect("the new session's pane");
		let space = app.session.space;

		assert!(follow(&mut app, away, &format!("tern://tab/{first}")));
		assert_eq!(app.session.focus_id(), Some(home), "the tab, in its session");
		assert!(follow(&mut app, home, &format!("tern://pane/{away}")));
		assert_eq!((app.session.space, app.session.focus_id()), (space, Some(away)));

		// A tab's id in a pane link, and one nothing has, go nowhere.
		for url in [format!("tern://pane/{first}"), String::from("tern://tab/99999")] {
			assert!(follow(&mut app, away, &url), "{url} is still Tern's");
			assert_eq!(app.session.focus_id(), Some(away), "{url}");
		}
		assert!(!follow(&mut app, away, "https://example.com"));
	}
}
