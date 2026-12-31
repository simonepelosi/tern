//! A pull request's Commits tab: its commits by the day they were
//! committed, on a thin timeline, each a link to the commit on GitHub with
//! its authors, headline (its message's rest behind a disclosure), when and
//! its short hash to copy.

use stencil_hash::HashSet;
use stencil_i18n::tr;
use stencil_ui::{Document, Event, NodeId, ui};
use tern_icons::Icon;

use super::{Tern, parts};
use crate::{
	github::{
		Repo,
		model::{self, CommitAuthor, epoch},
	},
	view::git::{
		avatar::AuthorAvatar,
		fmt,
		peek::{self, HoverCommit},
	},
};

/// How long a copied hash shows its check (ms of app time).
const COPIED_MS: f64 = 1_400.0;

/// The Commits tab's own state.
#[derive(Default)]
pub(super) struct State {
	/// The commits whose message bodies show.
	open: HashSet<String>,
}

/// A commit as its row shows it.
struct Row {
	/// Its full hash.
	oid:      String,
	/// Its seven-character hash.
	short:    String,
	/// Its message's first line.
	headline: String,
	/// The rest of its message.
	body:     String,
	/// Whether its body shows.
	open:     bool,
	/// Who wrote it (`grace`, `grace and linus`).
	who:      String,
	/// `committed 2 hours ago`.
	when:     String,
	/// The date and time, for the tooltip.
	date:     String,
	/// Its page on GitHub.
	url:      String,
	/// Its first two authors' avatars.
	avatars:  Vec<AuthorAvatar>,
	/// Payload for the passive commit hover card.
	hover:    HoverCommit,
}

/// A day's commits.
struct Day {
	/// `Commits on Sep 27, 2026`.
	title: String,
	/// Its commits, oldest first.
	rows:  Vec<Row>,
}

/// Draws pull request `pull`'s Commits tab into `host` for GitHub block
/// `id` (the pull request page calls it for its Commits tab).
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, repo: &Repo, pull: &model::Pull) {
	let open = app
		.stage
		.registered_mut::<super::GitHubView>(id)
		.map_or_default(|v| v.commits.open.clone());
	let days = days(&pull.commits, day)
		.into_iter()
		.map(|(title, commits)| Day {
			title: tr!("github_tabs.commits.on", date = title),
			rows:  commits
				.into_iter()
				.map(|c| row(app, repo, pull.number, c, &open))
				.collect(),
		})
		.collect::<Vec<_>>();
	let empty = days.is_empty();
	ui!(retain &mut app.ui, host =>
		<div class="ghc">
			<div class="ght-empty" class:gone={!empty}>
				<span class="ght-empty-ico" aria-hidden="true"><i:commit/></span>
				<span>{tr!("github_tabs.commits.none")}</span>
			</div>
			for day in days, key = day.title.clone() {
				<section class="ghc-day">
					<h3 class="ghc-day-h">
						<span class="ghc-node" aria-hidden="true"><i:commit/></span>
						<span class="ghc-day-t">{day.title}</span>
					</h3>
					<ol class="ghc-list">
						for row in day.rows, key = row.oid.clone() {
							<li class="ghc-row" data-href={row.url}>
								<span class="ghc-avs" class:pair={row.avatars.len() > 1}>
									for av in row.avatars, key = av.email.clone() {
										<AuthorAvatar props={av}/>
									}
								</span>
								<div class="ghc-main">
									<div class="ghc-line">
										<span class="ghc-head">{row.headline}</span>
										<button class="ghc-more" class:gone={row.body.is_empty()}
											class:on={row.open} type="button"
											aria-expanded={if row.open { "true" } else { "false" }}
											aria-label={tr!("github_tabs.commits.message")}
											title={tr!("github_tabs.commits.message")}
											data-oid={row.oid.clone()}
											on:click={move |doc: &mut Document, ev: &mut Event| {
												if let Some(oid) = data(doc, ev.current, "data-oid") {
													crate::view::defer(doc, move |app| toggle(app, id, oid));
												}
											}}><i:more/></button>
									</div>
									<div class="ghc-meta">
										<span class="ghc-who">{row.who}</span>
										<span title={row.date}>{row.when}</span>
									</div>
									<pre class="ghc-body" class:gone={!row.open}>{row.body}</pre>
								</div>
								<span class="ghc-end">
									<span class="gh-sha"
										on:click={|doc: &mut Document, _: &mut Event| {
											crate::view::defer(doc, |app| {
												peek::close_hover(app);
											});
										}}
										on:pointerenter={{
											let hover = row.hover.clone();
											move |doc: &mut Document, ev: &mut Event| {
												let anchor = ev.current;
												let hover = hover.clone();
												crate::view::defer(doc, move |app| {
													peek::hover_commit(app, anchor, hover);
												});
											}
										}}
										on:pointerleave={|doc: &mut Document, ev: &mut Event| {
											let anchor = ev.current;
											crate::view::defer(doc, move |app| {
												peek::leave_hover(app, anchor);
											});
										}}>{row.short}</span>
									<button class="icon-btn ghc-copy" type="button"
										aria-label={tr!("github_tabs.commits.copy")}
										title={tr!("github_tabs.commits.copy")}
										data-copy={row.oid.clone()}
										on:click={|doc: &mut Document, ev: &mut Event| copied(doc, ev.current)}>
										<i:copy/><i:check/>
										<span class="ghc-copied">{tr!("github_tabs.commits.copied")}</span>
									</button>
								</span>
							</li>
						}
					</ol>
				</section>
			}
		</div>
	);
	peek::close_if_detached_or_under(app, None);
}

/// Shows or hides commit `oid`'s message body in GitHub block `id`.
fn toggle(app: &mut Tern, id: u64, oid: String) {
	if let Some(v) = app.stage.registered_mut::<super::GitHubView>(id) {
		let open = &mut v.commits.open;
		if !open.remove(&oid) {
			open.insert(oid);
		}
	}
	app.render();
}

/// Element `node`'s attribute `name` as text (what a row's button
/// carries for its click: a hash, a path).
pub(super) fn data(doc: &Document, node: NodeId, name: &str) -> Option<String> {
	doc.attr(node, name)
		.and_then(|v| v.text())
		.map(std::borrow::Cow::into_owned)
}

/// Copies what `button` carries in `data-copy` (a hash, a path) and has
/// it say so for a moment: its copy glyph turns a check (the Commits rows'
/// and the Files changed headers' copy buttons).
pub(super) fn copied(doc: &mut Document, button: NodeId) {
	let Some(text) = data(doc, button, "data-copy") else {
		return;
	};
	doc.copy(text);
	doc.add_class(button, "copied");
	doc.after_for(button, COPIED_MS, move |doc| doc.remove_class(button, "copied"));
}

/// Commit `c`'s row in pull request `number` of `repo`.
fn row(app: &Tern, repo: &Repo, number: u64, c: &model::Commit, open: &HashSet<String>) -> Row {
	let names: Vec<&str> = c.authors.iter().map(author_name).collect();
	let who = match names.as_slice() {
		[] => String::new(),
		[one] => (*one).to_owned(),
		[a, b] => tr!("github_tabs.commits.pair", a = *a, b = *b),
		[a, rest @ ..] => tr!("github_tabs.commits.more", a = *a, count = rest.len()),
	};
	let size = if c.authors.len() > 1 { "sm" } else { "" };
	let avatars = c
		.authors
		.iter()
		.take(2)
		.map(|a| avatar(app, a, size))
		.collect();
	let first_author = c.authors.first();
	let hover = HoverCommit {
		sha:       c.oid.clone(),
		subject:   c.message_headline.clone(),
		author:    first_author.map_or_else(|| who.clone(), |a| author_name(a).to_owned()),
		email:     first_author.map_or_default(|a| a.email.clone()),
		time:      epoch(&c.committed_date).unwrap_or(0),
		ago:       Some(parts::ago(&c.committed_date)),
		signature: None,
	};
	Row {
		oid: c.oid.clone(),
		short: c.oid.chars().take(7).collect(),
		headline: c.message_headline.clone(),
		body: c.message_body.trim().to_owned(),
		open: open.contains(&c.oid),
		who,
		when: tr!("github_tabs.commits.committed", when = parts::ago(&c.committed_date)),
		date: parts::date(&c.committed_date),
		url: format!("https://github.com/{repo}/pull/{number}/commits/{}", c.oid),
		avatars,
		hover,
	}
}

/// What an author goes by: their login, else their name.
fn author_name(a: &CommitAuthor) -> &str {
	if a.login.is_empty() {
		&a.name
	} else {
		&a.login
	}
}

/// Author `a`'s avatar: their GitHub picture by login, else their
/// initials (and their email's picture, when the cache finds one).
fn avatar(app: &Tern, a: &CommitAuthor, size: &str) -> AuthorAvatar {
	if !a.login.is_empty() {
		return parts::avatar(app, &a.login, size);
	}
	app.git.avatars.request(&app.session.repos, &a.email);
	AuthorAvatar::default()
		.name(a.name.clone())
		.email(a.email.clone())
		.class(format!("gh-av {size}"))
		.images(app.git.avatars.images())
}

/// The day ISO 8601 time `iso` falls on, in the zone dates show in
/// (`Sep 27, 2026`).
fn day(iso: &str) -> Option<String> {
	let date = fmt::date(epoch(iso)?);
	date.split(" · ").next().map(str::to_owned)
}

/// `commits` by the day they were committed (`day` of their date), in
/// order; a commit whose date does not read joins the day before it.
fn days(
	commits: &[model::Commit],
	day: impl Fn(&str) -> Option<String>,
) -> Vec<(String, Vec<&model::Commit>)> {
	let mut out: Vec<(String, Vec<&model::Commit>)> = Vec::new();
	for c in commits {
		match (out.last_mut(), day(&c.committed_date)) {
			(Some((last, list)), Some(day)) if *last == day => list.push(c),
			(Some((_, list)), None) => list.push(c),
			(_, day) => out.push((day.unwrap_or_default(), vec![c])),
		}
	}
	out
}

#[cfg(test)]
mod tests {
	use super::days;
	use crate::github::model::Commit;

	fn at(oid: &str, date: &str) -> Commit {
		Commit { oid: oid.into(), committed_date: date.into(), ..Commit::default() }
	}

	#[test]
	fn commits_group_by_the_day_they_were_committed() {
		let commits = [
			at("a", "2026-09-26T21:04:18Z"),
			at("b", "2026-09-27T08:02:11Z"),
			at("c", ""),
			at("d", "2026-09-27T11:38:40Z"),
		];
		let days = days(&commits, |iso| iso.get(..10).map(str::to_owned));
		let shape: Vec<(&str, Vec<&str>)> = days
			.iter()
			.map(|(d, cs)| (d.as_str(), cs.iter().map(|c| c.oid.as_str()).collect()))
			.collect();
		assert_eq!(shape, [("2026-09-26", vec!["a"]), ("2026-09-27", vec!["b", "c", "d"])]);
	}
}
