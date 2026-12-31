//! A pull request's or issue's conversation, as GitHub shows it: the
//! description as its first post, then the timeline (`Query::Timeline`):
//! comments and reviews as posts (a review with its inline threads from
//! `Query::ReviewComments`), commits as one block per push, and every
//! other event (labels, assignees, review requests, renames, closes,
//! merges, force-pushes, cross-references, …) as a compact line on the
//! timeline's guide.
//!
//! While the timeline loads, the page's own comments and reviews stand in
//! for it, so the conversation is never empty; when it fails, `gh`'s
//! message shows inline with Try again.

use std::{borrow::Cow, sync::Arc};

use stencil_hash::HashMap;
use stencil_i18n::tr;
use stencil_ui::{Document, Event as UiEvent, NodeId, ui};
use tern_icons::Icon;

use super::{
	Tern,
	parts::{self, Prose, ProseProps},
};
use crate::{
	github::{
		Answer, Data, Fail, Query, Repo,
		model::{self, Comment, Commit, Event, Reactions, Review, ReviewComment, epoch},
	},
	view::{
		git::{
			avatar::AuthorAvatar,
			peek::{self, HoverCommit},
		},
		notebook::output::Images,
	},
};

/// The description a conversation opens with, drawn as its first post.
pub(super) struct Opening<'a> {
	/// Who opened it.
	pub author:      &'a str,
	/// Their role in the repository (`MEMBER`).
	pub association: &'a str,
	/// When.
	pub at:          &'a str,
	/// The Markdown.
	pub body:        &'a str,
	/// Its reactions.
	pub reactions:   Reactions,
	/// Its page.
	pub url:         &'a str,
}

/// What a conversation is about: [`sync`]'s input from the pull request
/// and issue pages.
pub(super) struct Conversation<'a> {
	/// The repository.
	pub repo:     &'a Repo,
	/// The number.
	pub number:   u64,
	/// A pull request (its timeline has reviews, threads and commits).
	pub pull:     bool,
	/// The description.
	pub opening:  Opening<'a>,
	/// The page's own comments, shown while the timeline loads.
	pub comments: &'a [Comment],
	/// A pull request's own reviews, shown while the timeline loads.
	pub reviews:  &'a [Review],
	/// A pull request's commits, whose GitHub logins name a push's author.
	pub commits:  &'a [Commit],
	/// A pull request's base branch (merges name it).
	pub base:     &'a str,
	/// A pull request's head branch (force-pushes name it).
	pub head:     &'a str,
}

/// A thread of review comments on a diff line: its first comment and the
/// answers, oldest first.
pub(super) struct Thread<'a> {
	/// The comment that started it.
	pub root:    &'a ReviewComment,
	/// The answers.
	pub replies: Vec<&'a ReviewComment>,
}

/// The review comments `comments` as threads, in the order their first
/// comments came: each answer joins the thread its chain of
/// `in_reply_to_id` leads to (an answer to a comment GitHub no longer
/// lists starts its own).
pub(super) fn threads<'a>(comments: &'a [ReviewComment]) -> Vec<Thread<'a>> {
	let by_id: HashMap<u64, &'a ReviewComment> = comments.iter().map(|c| (c.id, c)).collect();
	let root_of = |mut c: &'a ReviewComment| -> u64 {
		for _ in 0..comments.len() {
			match c.in_reply_to_id.and_then(|p| by_id.get(&p)) {
				Some(&parent) => c = parent,
				None => break,
			}
		}
		c.id
	};
	let mut out: Vec<Thread<'_>> = Vec::new();
	let mut index: HashMap<u64, usize> = HashMap::default();
	for c in comments {
		if root_of(c) == c.id {
			index.insert(c.id, out.len());
			out.push(Thread { root: c, replies: Vec::new() });
		}
	}
	for c in comments {
		let root = root_of(c);
		if root != c.id
			&& let Some(&at) = index.get(&root)
		{
			out[at].replies.push(c);
		}
	}
	for thread in &mut out {
		thread
			.replies
			.sort_by(|a, b| a.created_at.cmp(&b.created_at));
	}
	out
}

/// One entry of a conversation's timeline as it is drawn.
pub(super) enum Entry<'a> {
	/// A comment.
	Comment(&'a Event),
	/// A review, its threads, and the verdict it had when dismissed.
	Review(&'a Event, Vec<Thread<'a>>, Option<&'a str>),
	/// Commits pushed together.
	Commits(Vec<&'a Event>),
	/// Labels one person added or removed at once.
	Labels(Vec<&'a Event>),
	/// Any other event.
	Event(&'a Event),
}

/// Events no line is drawn for.
const QUIET: [&str; 6] = [
	"subscribed",
	"unsubscribed",
	"mentioned",
	"comment_deleted",
	"automatic_base_change_succeeded",
	"automatic_base_change_failed",
];

/// How far apart (s) label changes by one person still read as one.
const TOGETHER: i64 = 60;

/// `events` as the entries drawn: each review with its `threads` (by
/// `pull_request_review_id`), consecutive commits as one push, one
/// person's label changes within a minute as one line; quiet events and
/// reviews with nothing to show (an answer in a thread makes an empty
/// review) left out.
pub(super) fn entries<'a>(events: &'a [Event], threads: Vec<Thread<'a>>) -> Vec<Entry<'a>> {
	let mut by_review: HashMap<u64, Vec<Thread<'a>>> = HashMap::default();
	for thread in threads {
		by_review
			.entry(thread.root.pull_request_review_id.unwrap_or_default())
			.or_default()
			.push(thread);
	}
	let mut dismissals = events
		.iter()
		.filter(|e| e.event == "review_dismissed")
		.filter_map(|e| e.dismissed_review.as_ref())
		.map(|d| d.state.as_str());
	let mut out: Vec<Entry<'a>> = Vec::new();
	for e in events.iter().filter(|e| !QUIET.contains(&e.event.as_str())) {
		match e.event.as_str() {
			"commented" => out.push(Entry::Comment(e)),
			"reviewed" => {
				let threads = e
					.id
					.and_then(|id| by_review.remove(&id))
					.unwrap_or_default();
				let state = e.state.as_deref().unwrap_or_default();
				let body = e.body.as_deref().unwrap_or_default().trim();
				let dismissed = (state == "dismissed").then(|| dismissals.next()).flatten();
				if state == "commented" && body.is_empty() && threads.is_empty() {
					continue;
				}
				out.push(Entry::Review(e, threads, dismissed));
			},
			"committed" => match out.last_mut() {
				Some(Entry::Commits(push)) => push.push(e),
				_ => out.push(Entry::Commits(vec![e])),
			},
			"labeled" | "unlabeled" => match out.last_mut() {
				Some(Entry::Labels(group)) if together(group[0], e) => group.push(e),
				_ => out.push(Entry::Labels(vec![e])),
			},
			_ => out.push(Entry::Event(e)),
		}
	}
	out
}

/// Whether label change `b` came from the same person as `a` within
/// [`TOGETHER`].
fn together(a: &Event, b: &Event) -> bool {
	let at = |e: &Event| e.when().and_then(epoch);
	a.who() == b.who() && matches!((at(a), at(b)), (Some(x), Some(y)) if (y - x).abs() <= TOGETHER)
}

/// The last `keep` lines of diff hunk `hunk` under a header that numbers
/// them as the whole hunk does (`@@ -a,b +c,d @@`); the hunk as it is when
/// its header does not read.
pub(super) fn hunk_tail(hunk: &str, keep: usize) -> String {
	let mut lines = hunk.lines();
	let Some((mut old, mut new)) = lines.next().and_then(hunk_start) else {
		return hunk.to_owned();
	};
	let body: Vec<&str> = lines.collect();
	let skip = body.len().saturating_sub(keep);
	let step = |old: &mut u32, new: &mut u32, line: &str| match line.as_bytes().first() {
		Some(b'-') => *old += 1,
		Some(b'+') => *new += 1,
		Some(b'\\') => {},
		_ => {
			*old += 1;
			*new += 1;
		},
	};
	for line in &body[..skip] {
		step(&mut old, &mut new, line);
	}
	let (mut olds, mut news) = (0, 0);
	for line in &body[skip..] {
		step(&mut olds, &mut news, line);
	}
	format!("@@ -{old},{olds} +{new},{news} @@\n{}", body[skip..].join("\n"))
}

/// Where a hunk header (`@@ -80,6 +80,14 @@ fn x`) starts: its old and
/// new first lines.
fn hunk_start(head: &str) -> Option<(u32, u32)> {
	let rest = head.strip_prefix("@@ -")?;
	let (old, rest) = rest.split_once(' ')?;
	let new = rest.strip_prefix('+')?.split(' ').next()?;
	let first = |s: &str| s.split(',').next()?.parse().ok();
	Some((first(old)?, first(new)?))
}

/// How many diff lines a thread shows above its comments.
const HUNK_LINES: usize = 4;

/// A role GitHub marks beside an author (`Member`); empty for none.
fn role(association: &str) -> Cow<'static, str> {
	match association.to_ascii_uppercase().as_str() {
		"OWNER" => tr!("github_pull.role.owner"),
		"MEMBER" => tr!("github_pull.role.member"),
		"COLLABORATOR" => tr!("github_pull.role.collaborator"),
		"CONTRIBUTOR" => tr!("github_pull.role.contributor"),
		"FIRST_TIME_CONTRIBUTOR" => tr!("github_pull.role.first_time_contributor"),
		"FIRST_TIMER" => tr!("github_pull.role.first_timer"),
		_ => Cow::Borrowed(""),
	}
}

/// A post: the description, a comment, a review or a thread's comment.
struct Post<'a> {
	/// The author's disc.
	avatar:    AuthorAvatar,
	/// The author.
	login:     String,
	/// Their role chip; empty for none.
	role:      Cow<'static, str>,
	/// A review's verdict glyph and tone.
	verdict:   Option<(Icon, &'static str)>,
	/// What they did (`commented`, `approved these changes`).
	verb:      Cow<'static, str>,
	/// The verb is struck (a dismissed review).
	struck:    bool,
	/// When (ISO 8601).
	at:        String,
	/// It was edited since.
	edited:    bool,
	/// The Markdown.
	body:      &'a str,
	/// Its reactions.
	reactions: Reactions,
	/// Its permalink.
	url:       String,
}

/// A thread as drawn: where it sits, its diff and its comments.
struct Note<'a> {
	/// `path:line`.
	place:    String,
	/// The lines it was on are gone.
	outdated: bool,
	/// The diff's last lines as a fenced Markdown block.
	diff:     String,
	/// Its comments.
	posts:    Vec<Post<'a>>,
}

/// A piece of a compact line.
enum Bit {
	/// Plain words.
	Text(Cow<'static, str>),
	/// Someone's login.
	Who(String),
	/// A label chip: its name and color.
	Label(String, Option<String>),
	/// A link: its text and address.
	Link(String, String),
	/// Struck words (a title before a rename).
	Struck(String),
	/// A name set in the strong ink (a branch, a milestone, a title).
	Strong(String),
	/// A short commit hash linking to the commit.
	Sha(String, String),
}

/// A compact timeline line: a glyph on the guide, a small avatar, words.
struct Line {
	/// The glyph and its tone class.
	glyph:  (Icon, &'static str),
	/// The actor's disc.
	avatar: Option<AuthorAvatar>,
	/// The words.
	bits:   Vec<Bit>,
	/// When (ISO 8601).
	at:     String,
}

/// A commit row of a push.
struct CommitRow {
	/// Its first line.
	headline: String,
	/// Its short hash.
	short:    String,
	/// Its page.
	url:      String,
	/// Payload for the passive commit hover card.
	hover:    HoverCommit,
}

/// One drawn row of the conversation.
enum Kind<'a> {
	/// A post.
	Post(Post<'a>),
	/// A review: its post and threads.
	Review(Post<'a>, Vec<Note<'a>>),
	/// A compact line.
	Line(Line),
	/// A push: its line and commits.
	Push(Line, Vec<CommitRow>),
}

/// A drawn row and its key.
struct Row<'a> {
	/// Stable across answers.
	key:  String,
	/// What it shows.
	kind: Kind<'a>,
}

/// What drawing needs besides the rows.
struct Draw<'a> {
	/// The repository references resolve in.
	repo:   &'a Repo,
	/// The block, for pictures.
	block:  u64,
	/// The window's picture cache.
	images: &'a Images,
}

/// Draws conversation `cx` of GitHub block `id` into `host`: asks its
/// timeline (and a pull request's review comments) and shows them, the
/// page's own comments while they load, or why they did not come.
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, cx: &Conversation<'_>) {
	let now = app.ui.now;
	let tq = Query::Timeline(cx.repo.clone(), cx.number);
	let rq = Query::ReviewComments(cx.repo.clone(), cx.number);
	app.github.want(&tq, now, super::FRESH_PAGE);
	if cx.pull {
		app.github.want(&rq, now, super::FRESH_PAGE);
	}
	let slot = app.github.slot(&tq).cloned().unwrap_or_default();
	let timeline: Option<Arc<Data>> = slot.data.clone();
	let events = timeline.as_deref().and_then(<Vec<Event>>::of);
	let notes: Option<Arc<Data>> = cx
		.pull
		.then(|| app.github.slot(&rq).and_then(|s| s.data.clone()))
		.flatten();
	let review_comments = notes.as_deref().and_then(<Vec<ReviewComment>>::of);
	let mut rows = vec![opening(app, cx)];
	match events {
		Some(events) => {
			let threads = threads(review_comments.map_or(&[][..], Vec::as_slice));
			for entry in entries(events, threads) {
				rows.extend(row(app, cx, entry));
			}
		},
		None => rows.extend(fallback(app, cx)),
	}
	let loading = events.is_none() && slot.fail.is_none();
	let fail = slot.fail.as_ref().filter(|_| events.is_none()).map(why);
	let images = app.notebooks.images.clone();
	let draw = Draw { repo: cx.repo, block: id, images: &images };
	ui!(retain &mut app.ui, host =>
		<div class="gh-tl">
			for row in &rows, key = row.key.clone() {
				<div class="gh-tl-row">{|doc, parent| draw_row(doc, parent, row, &draw)}</div>
			}
			if loading {
				<div class="gh-tl-skel" aria-busy="true">
					for w in ["62%", "48%"], key = w {
						<div class="gh-skel-row">
							<span class="gh-skel-dot"/>
							<span class="gh-skel-bar" style:--w={w}/>
						</div>
					}
				</div>
			}
			if let Some(why) = &fail {
				<div class="gh-tl-row">{|doc, parent| trouble(doc, parent, &tr!("github_pull.timeline_failed"), why, &tq)}</div>
			}
		</div>
	);
	peek::close_if_detached_or_under(app, None);
}

/// What `gh` said when `fail` happened (its own words for a refusal).
pub(super) fn why(fail: &Fail) -> String {
	match fail {
		Fail::Gh(why) => why.trim().to_owned(),
		other => super::failure(other).0.into_owned(),
	}
}

/// An inline failure of secondary query `q` under `parent`: what did not
/// load, `gh`'s message in mono, and Try again (asks `q` again).
pub(super) fn trouble(
	doc: &mut Document,
	parent: NodeId,
	what: &str,
	why: &str,
	q: &Query,
) -> NodeId {
	let q = q.clone();
	ui!(retain doc, parent =>
		<div class="gh-trouble" role="alert">
			<div class="gh-trouble-t"><i:warn/><span>{what.to_owned()}</span></div>
			<pre class="gh-trouble-err">{why.to_owned()}</pre>
			<button class="btn sm" type="button"
				on:click={move |doc: &mut Document, _: &mut UiEvent| {
					let q = q.clone();
					crate::view::defer(doc, move |app| {
						app.github.reload(&q);
						app.render();
					});
				}}>{tr!("github_pull.try_again")}</button>
		</div>
	)
}

/// The description as the conversation's first post.
fn opening<'a>(app: &Tern, cx: &Conversation<'a>) -> Row<'a> {
	let o = &cx.opening;
	Row {
		key:  String::from("opening"),
		kind: Kind::Post(Post {
			avatar:    parts::avatar(app, o.author, "lg"),
			login:     o.author.to_owned(),
			role:      role(o.association),
			verdict:   None,
			verb:      tr!("github_pull.commented"),
			struck:    false,
			at:        o.at.to_owned(),
			edited:    false,
			body:      o.body,
			reactions: o.reactions.clone(),
			url:       o.url.to_owned(),
		}),
	}
}

/// The page's own comments and reviews, oldest first, while the timeline
/// loads.
fn fallback<'a>(app: &Tern, cx: &Conversation<'a>) -> Vec<Row<'a>> {
	let mut rows: Vec<(String, Row<'a>)> = Vec::new();
	for c in cx.comments {
		let login = c.author.as_ref().map_or("ghost", model::Actor::shown);
		rows.push((c.created_at.clone(), Row {
			key:  format!("c{}", c.id),
			kind: Kind::Post(Post {
				avatar:    parts::avatar(app, login, "lg"),
				login:     login.to_owned(),
				role:      role(&c.author_association),
				verdict:   None,
				verb:      tr!("github_pull.commented"),
				struck:    false,
				at:        c.created_at.clone(),
				edited:    c.includes_created_edit,
				body:      &c.body,
				reactions: model::reactions(&c.reaction_groups),
				url:       c.url.clone(),
			}),
		}));
	}
	for r in cx.reviews {
		let state = r.state.to_ascii_lowercase();
		if state == "pending" || (state == "commented" && r.body.trim().is_empty()) {
			continue;
		}
		let login = r.author.as_ref().map_or("ghost", model::Actor::shown);
		let at = r.submitted_at.clone().unwrap_or_default();
		let (glyph, verb, struck) = verdict(&state, None);
		rows.push((at.clone(), Row {
			key:  format!("r{}", r.id),
			kind: Kind::Review(
				Post {
					avatar: parts::avatar(app, login, "lg"),
					login: login.to_owned(),
					role: role(&r.author_association),
					verdict: Some(glyph),
					verb,
					struck,
					at,
					edited: false,
					body: &r.body,
					reactions: model::reactions(&r.reaction_groups),
					url: String::new(),
				},
				Vec::new(),
			),
		}));
	}
	rows.sort_by(|a, b| a.0.cmp(&b.0));
	rows.into_iter().map(|(_, row)| row).collect()
}

/// A review's verdict: its glyph and tone, its words, and whether they
/// are struck (dismissed; `before` is the verdict it had).
fn verdict(state: &str, before: Option<&str>) -> ((Icon, &'static str), Cow<'static, str>, bool) {
	match state {
		"approved" => ((Icon::Check, "ok"), tr!("github_pull.verdict.approved"), false),
		"changes_requested" => {
			((Icon::Diff, "bad"), tr!("github_pull.verdict.changes_requested"), false)
		},
		"dismissed" => {
			let (glyph, words, _) = verdict(before.unwrap_or("commented"), None);
			((glyph.0, "off"), words, true)
		},
		_ => ((Icon::Eye, ""), tr!("github_pull.verdict.reviewed"), false),
	}
}

/// The rows of timeline entry `entry`; none for an event no line is
/// drawn for.
fn row<'a>(app: &Tern, cx: &Conversation<'a>, entry: Entry<'a>) -> Option<Row<'a>> {
	Some(match entry {
		Entry::Comment(e) => {
			Row { key: format!("c{}", e.id.unwrap_or_default()), kind: Kind::Post(comment(app, e)) }
		},
		Entry::Review(e, threads, before) => {
			let state = e.state.as_deref().unwrap_or_default();
			let (glyph, verb, struck) = verdict(state, before);
			let key = format!("r{}", e.id.unwrap_or_default());
			let body = e.body.as_deref().unwrap_or_default();
			if body.trim().is_empty() && threads.is_empty() {
				let who = e.who();
				return Some(Row {
					key,
					kind: Kind::Line(Line {
						glyph,
						avatar: Some(parts::avatar(app, &who, "sm")),
						bits: vec![
							Bit::Who(who),
							if struck {
								Bit::Struck(verb.into_owned())
							} else {
								Bit::Text(verb)
							},
						],
						at: e.when().unwrap_or_default().to_owned(),
					}),
				});
			}
			let mut post = comment(app, e);
			post.verdict = Some(glyph);
			post.verb = verb;
			post.struck = struck;
			post.edited = false;
			let notes = threads.into_iter().map(|t| note(app, &t)).collect();
			Row { key, kind: Kind::Review(post, notes) }
		},
		Entry::Commits(push) => {
			let first = push[0];
			let login = push
				.iter()
				.find_map(|e| commit_login(cx.commits, e))
				.map_or_else(|| first.who(), str::to_owned);
			let count = push.len();
			let rows = push
				.iter()
				.map(|e| {
					let sha = e.sha.clone().unwrap_or_default();
					let headline = e
						.message
						.as_deref()
						.unwrap_or_default()
						.lines()
						.next()
						.unwrap_or_default()
						.to_owned();
					let who = commit_login(cx.commits, e).map_or_else(|| login.clone(), str::to_owned);
					let when = e.when().unwrap_or_default();
					let hover = HoverCommit {
						sha:       sha.clone(),
						subject:   headline.clone(),
						author:    who,
						email:     String::new(),
						time:      epoch(when).unwrap_or(0),
						ago:       (!when.is_empty()).then(|| parts::ago(when)),
						signature: None,
					};
					CommitRow {
						headline,
						short: sha.chars().take(7).collect(),
						url: format!("https://github.com/{}/commit/{sha}", cx.repo),
						hover,
					}
				})
				.collect();
			Row {
				key:  format!("k{}", first.sha.as_deref().unwrap_or_default()),
				kind: Kind::Push(
					Line {
						glyph:  (Icon::Commit, ""),
						avatar: Some(parts::avatar(app, &login, "sm")),
						bits:   vec![
							Bit::Who(login),
							Bit::Text(tr!("github_pull.ev.added_commits", count = count).into()),
						],
						at:     push
							.last()
							.and_then(|e| e.when())
							.unwrap_or_default()
							.to_owned(),
					},
					rows,
				),
			}
		},
		Entry::Labels(group) => {
			let first = group[0];
			let who = first.who();
			let chip = |e: &&Event| {
				let label = e.label.clone().unwrap_or_default();
				let color = parts::label_color(&label);
				Bit::Label(label.name, color)
			};
			let added: Vec<Bit> = group
				.iter()
				.filter(|e| e.event == "labeled")
				.map(chip)
				.collect();
			let removed: Vec<Bit> = group
				.iter()
				.filter(|e| e.event == "unlabeled")
				.map(chip)
				.collect();
			let mut bits = vec![Bit::Who(who.clone())];
			if !added.is_empty() {
				bits.push(Bit::Text(tr!("github_pull.ev.added")));
				bits.extend(added);
			}
			if !removed.is_empty() {
				bits.push(Bit::Text(if bits.len() > 1 {
					tr!("github_pull.ev.and_removed")
				} else {
					tr!("github_pull.ev.removed")
				}));
				bits.extend(removed);
			}
			Row {
				key:  format!("l{}", first.id.unwrap_or_default()),
				kind: Kind::Line(Line {
					glyph: (Icon::Tag, ""),
					avatar: Some(parts::avatar(app, &who, "sm")),
					bits,
					at: group
						.last()
						.and_then(|e| e.when())
						.unwrap_or_default()
						.to_owned(),
				}),
			}
		},
		Entry::Event(e) => Row { key: event_key(e), kind: Kind::Line(event_line(app, cx, e)?) },
	})
}

/// Event `e`'s row key: its id, else what happened when and, for a
/// cross-reference (which never has an id), the page of the issue that
/// mentioned this one, so two mentions in one second stay apart.
fn event_key(e: &Event) -> String {
	if let Some(id) = e.id {
		return format!("e{id}");
	}
	let source = e
		.source
		.as_ref()
		.and_then(|s| s.issue.as_ref())
		.map_or_default(|i| i.html_url.as_str());
	format!("x{}{}{source}", e.event, e.when().unwrap_or_default())
}

/// The GitHub login of commit event `e`'s author, from the pull request's
/// commits.
fn commit_login<'a>(commits: &'a [Commit], e: &Event) -> Option<&'a str> {
	let sha = e.sha.as_deref()?;
	commits
		.iter()
		.find(|c| c.oid == sha)?
		.authors
		.iter()
		.map(|a| a.login.as_str())
		.find(|l| !l.is_empty())
}

/// Comment (or review) event `e` as a post.
fn comment<'a>(app: &Tern, e: &'a Event) -> Post<'a> {
	let who = e.who();
	let at = e.when().unwrap_or_default().to_owned();
	let edited = e
		.updated_at
		.as_deref()
		.zip(e.created_at.as_deref())
		.is_some_and(|(u, c)| {
			epoch(u)
				.zip(epoch(c))
				.is_some_and(|(u, c)| u - c > TOGETHER)
		});
	Post {
		avatar: parts::avatar(app, &who, "lg"),
		role: role(e.author_association.as_deref().unwrap_or_default()),
		login: who,
		verdict: None,
		verb: tr!("github_pull.commented"),
		struck: false,
		at,
		edited,
		body: e.body.as_deref().unwrap_or_default(),
		reactions: e.reactions.map_or_default(|r| r.list()),
		url: e.html_url.clone().unwrap_or_default(),
	}
}

/// Thread `t` as drawn.
fn note<'a>(app: &Tern, t: &Thread<'a>) -> Note<'a> {
	let post = |c: &'a ReviewComment| {
		let login = c.user.as_ref().map_or("ghost", model::Actor::shown);
		Post {
			avatar:    parts::avatar(app, login, "sm"),
			login:     login.to_owned(),
			role:      role(&c.author_association),
			verdict:   None,
			verb:      Cow::Borrowed(""),
			struck:    false,
			at:        c.created_at.clone(),
			edited:    false,
			body:      &c.body,
			reactions: c.reactions.map_or_default(|r| r.list()),
			url:       c.html_url.clone(),
		}
	};
	let hunk = &t.root.diff_hunk;
	Note {
		place:    t.root.place(),
		outdated: t.root.outdated(),
		diff:     if hunk.is_empty() {
			String::new()
		} else {
			parts::diff_fence(&t.root.path, &hunk_tail(hunk, HUNK_LINES))
		},
		posts:    std::iter::once(t.root)
			.chain(t.replies.iter().copied())
			.map(post)
			.collect(),
	}
}

/// Event `e` as a compact line; `None` for one no line is drawn for.
fn event_line(app: &Tern, cx: &Conversation<'_>, e: &Event) -> Option<Line> {
	let who = e.who();
	let person = |a: Option<&model::Actor>| a.map_or_else(String::new, |a| a.shown().to_owned());
	let sha = |s: Option<&str>| {
		let s = s.unwrap_or_default();
		Bit::Sha(s.chars().take(7).collect(), format!("https://github.com/{}/commit/{s}", cx.repo))
	};
	let t = Bit::Text;
	let (glyph, rest): ((Icon, &'static str), Vec<Bit>) = match e.event.as_str() {
		"assigned" | "unassigned" => {
			let them = person(e.assignee.as_ref());
			let on = e.event == "assigned";
			let words = if them == who {
				vec![t(if on {
					tr!("github_pull.ev.self_assigned")
				} else {
					tr!("github_pull.ev.self_unassigned")
				})]
			} else {
				vec![
					t(if on {
						tr!("github_pull.ev.assigned")
					} else {
						tr!("github_pull.ev.unassigned")
					}),
					Bit::Who(them),
				]
			};
			((Icon::User, ""), words)
		},
		"review_requested" | "review_request_removed" => {
			let them = e
				.requested_reviewer
				.as_ref()
				.map(|a| a.shown().to_owned())
				.or_else(|| e.requested_team.as_ref().map(|t| t.name.clone()))
				.unwrap_or_default();
			let words = if e.event == "review_requested" {
				tr!("github_pull.ev.requested_review")
			} else {
				tr!("github_pull.ev.removed_review_request")
			};
			((Icon::Eye, ""), vec![t(words), Bit::Who(them)])
		},
		"renamed" => {
			let rename = e.rename.clone().unwrap_or_default();
			((Icon::FilesPen, ""), vec![
				t(tr!("github_pull.ev.renamed")),
				Bit::Struck(rename.from),
				Bit::Strong(rename.to),
			])
		},
		"closed" => {
			let reason = e.state_reason.as_deref().unwrap_or_default();
			if cx.pull {
				((Icon::PullRequestClosed, "closed"), vec![t(tr!("github_pull.ev.closed"))])
			} else if reason == "not_planned" {
				((Icon::IssueSkip, "skip"), vec![t(tr!("github_pull.ev.closed_not_planned"))])
			} else {
				((Icon::IssueClosed, "done"), vec![t(tr!("github_pull.ev.closed_completed"))])
			}
		},
		"reopened" => {
			let icon = if cx.pull {
				Icon::PullRequest
			} else {
				Icon::Issue
			};
			((icon, "open"), vec![t(tr!("github_pull.ev.reopened"))])
		},
		"merged" => ((Icon::Merge, "merged"), vec![
			t(tr!("github_pull.ev.merged")),
			sha(e.commit_id.as_deref()),
			t(tr!("github_pull.ev.into")),
			Bit::Strong(cx.base.to_owned()),
		]),
		"head_ref_force_pushed" => ((Icon::Push, ""), vec![
			t(tr!("github_pull.ev.force_pushed")),
			Bit::Strong(cx.head.to_owned()),
			t(tr!("github_pull.ev.branch_to")),
			sha(e.commit_id.as_deref()),
		]),
		"head_ref_deleted" => ((Icon::Branch, ""), vec![
			t(tr!("github_pull.ev.deleted_branch")),
			Bit::Strong(cx.head.to_owned()),
		]),
		"head_ref_restored" => ((Icon::Branch, ""), vec![
			t(tr!("github_pull.ev.restored_branch")),
			Bit::Strong(cx.head.to_owned()),
		]),
		"base_ref_changed" => ((Icon::Branch, ""), vec![t(tr!("github_pull.ev.base_changed"))]),
		"ready_for_review" => ((Icon::Eye, ""), vec![t(tr!("github_pull.ev.ready"))]),
		"convert_to_draft" => ((Icon::PullRequestDraft, ""), vec![t(tr!("github_pull.ev.drafted"))]),
		"milestoned" | "demilestoned" => {
			let title = e.milestone.as_ref().map_or_default(|m| m.title.clone());
			let words = if e.event == "milestoned" {
				tr!("github_pull.ev.milestoned")
			} else {
				tr!("github_pull.ev.demilestoned")
			};
			((Icon::Milestone, ""), vec![t(words), Bit::Strong(title)])
		},
		"cross-referenced" => {
			let source = e.source.as_ref()?.issue.as_ref()?;
			let slug = source
				.repository
				.as_ref()
				.map_or_default(|r| r.full_name.as_str());
			let number = if slug.is_empty() || slug == cx.repo.to_string() {
				format!("#{}", source.number)
			} else {
				format!("{slug}#{}", source.number)
			};
			let closed = source.state == "closed";
			let glyph = match (source.pull_request.is_some(), closed) {
				(true, false) => (Icon::PullRequest, "open"),
				(true, true) => (Icon::PullRequestClosed, "closed"),
				(false, false) => (Icon::Issue, "open"),
				(false, true) => (Icon::IssueClosed, "done"),
			};
			(glyph, vec![
				t(tr!("github_pull.ev.mentioned_in")),
				Bit::Link(format!("{number} {}", source.title), source.html_url.clone()),
			])
		},
		"referenced" => ((Icon::Commit, ""), vec![
			t(tr!("github_pull.ev.referenced")),
			sha(e.commit_id.as_deref()),
		]),
		"locked" => {
			let reason = e.lock_reason.as_deref().unwrap_or_default();
			let words = if reason.is_empty() {
				tr!("github_pull.ev.locked").into_owned()
			} else {
				tr!("github_pull.ev.locked_as", reason = reason.replace('-', " "))
			};
			((Icon::Lock, ""), vec![t(words.into())])
		},
		"unlocked" => ((Icon::Unlock, ""), vec![t(tr!("github_pull.ev.unlocked"))]),
		"pinned" => ((Icon::Pin, ""), vec![t(tr!("github_pull.ev.pinned"))]),
		"unpinned" => ((Icon::Pin, ""), vec![t(tr!("github_pull.ev.unpinned"))]),
		"connected" => ((Icon::Link, ""), vec![t(tr!("github_pull.ev.connected"))]),
		"disconnected" => ((Icon::Link, ""), vec![t(tr!("github_pull.ev.disconnected"))]),
		"review_dismissed" => {
			let why = e
				.dismissed_review
				.as_ref()
				.and_then(|d| d.dismissal_message.clone())
				.unwrap_or_default();
			let mut bits = vec![t(tr!("github_pull.ev.dismissed_review"))];
			if !why.is_empty() {
				bits.push(Bit::Strong(why));
			}
			((Icon::X, ""), bits)
		},
		"auto_merge_enabled" | "auto_squash_enabled" | "auto_rebase_enabled" => {
			((Icon::Merge, ""), vec![t(tr!("github_pull.ev.auto_merge_on"))])
		},
		"auto_merge_disabled" => ((Icon::Merge, ""), vec![t(tr!("github_pull.ev.auto_merge_off"))]),
		"marked_as_duplicate" => ((Icon::IssueSkip, ""), vec![t(tr!("github_pull.ev.duplicate"))]),
		_ => return None,
	};
	let mut bits = vec![Bit::Who(who.clone())];
	bits.extend(rest);
	Some(Line {
		glyph,
		avatar: (!who.is_empty()).then(|| parts::avatar(app, &who, "sm")),
		bits,
		at: e.when().unwrap_or_default().to_owned(),
	})
}

/// Draws `row` under `parent`.
fn draw_row(doc: &mut Document, parent: NodeId, row: &Row<'_>, draw: &Draw<'_>) -> NodeId {
	match &row.kind {
		Kind::Post(post) => draw_post(doc, parent, post, &[], draw),
		Kind::Review(post, notes) => draw_post(doc, parent, post, notes, draw),
		Kind::Line(line) => draw_line(doc, parent, line, &[]),
		Kind::Push(line, commits) => draw_line(doc, parent, line, commits),
	}
}

/// A post (`notes`: a review's threads) as a card beside its author's
/// disc on the guide.
fn draw_post(
	doc: &mut Document,
	parent: NodeId,
	post: &Post<'_>,
	notes: &[Note<'_>],
	draw: &Draw<'_>,
) -> NodeId {
	let empty = post.body.trim().is_empty();
	ui!(retain doc, parent =>
		<div class="gh-tl-item">
			<span class="gh-tl-gut"><AuthorAvatar props={post.avatar.clone()}/></span>
			<article class="gh-post">
				<header class="gh-post-head">{|doc, parent| post_head(doc, parent, post)}</header>
				if !empty {
					<div class="gh-post-body">
						<Prose props={ProseProps { source: post.body, repo: draw.repo, block: draw.block, images: draw.images }}/>
					</div>
				}
				if empty && notes.is_empty() {
					<div class="gh-post-none">{tr!("github_pull.no_description")}</div>
				}
				if !post.reactions.is_empty() {
					<div class="gh-reacts">{|doc, parent| reactions(doc, parent, &post.reactions)}</div>
				}
				for (i, n) in notes.iter().enumerate(), key = i {
					<section class="gh-thread">{|doc, parent| draw_note(doc, parent, n, draw)}</section>
				}
			</article>
		</div>
	)
}

/// A post's header: who, the verdict, what they did, when, `edited`, and
/// their role.
fn post_head(doc: &mut Document, parent: NodeId, post: &Post<'_>) -> NodeId {
	let (icon, tone) = post.verdict.unwrap_or((Icon::Eye, ""));
	ui!(retain doc, parent =>
		<div class="gh-post-line">
			<span class="gh-post-who">{post.login.clone()}</span>
			if post.verdict.is_some() {
				<span class={format!("gh-tone gh-post-verdict {tone}")} aria-hidden="true"><i:{icon}/></span>
			}
			<span class="gh-post-verb" class:struck={post.struck}>{post.verb.clone()}</span>
			<span class="gh-post-at" title={parts::date(&post.at)} data-href={(!post.url.is_empty()).then(|| post.url.clone())}>
				{parts::ago(&post.at)}</span>
			if post.edited {
				<span class="gh-post-edited">{tr!("github_pull.edited")}</span>
			}
			<span class="gh-post-sp"/>
			if !post.role.is_empty() {
				<span class="gh-role">{post.role.clone()}</span>
			}
		</div>
	)
}

/// Reaction chips: each emoji and how many chose it.
fn reactions(doc: &mut Document, parent: NodeId, list: &Reactions) -> NodeId {
	ui!(retain doc, parent =>
		<div class="gh-reacts-in">
			for (kind, n) in list.iter(), key = kind.emoji() {
				<span class="gh-react">
					<span class="gh-react-e">{kind.emoji()}</span>
					<span class="gh-react-n gh-num">{*n}</span>
				</span>
			}
		</div>
	)
}

/// A review thread: where it sits, the diff's last lines, its comments.
fn draw_note(doc: &mut Document, parent: NodeId, note: &Note<'_>, draw: &Draw<'_>) -> NodeId {
	ui!(retain doc, parent =>
		<div class="gh-th">
			<div class="gh-th-head">
				<i:file-code/>
				<span class="gh-th-place" title={note.place.clone()}>{note.place.clone()}</span>
				if note.outdated {
					<span class="gh-th-old">{tr!("github_pull.outdated")}</span>
				}
			</div>
			if !note.diff.is_empty() {
				<div class="gh-th-diff">
					<Prose props={ProseProps { source: &note.diff, repo: draw.repo, block: draw.block, images: draw.images }}/>
				</div>
			}
			for (i, post) in note.posts.iter().enumerate(), key = i {
				<div class="gh-th-c">{|doc, parent| draw_reply(doc, parent, post, draw)}</div>
			}
		</div>
	)
}

/// A comment of a thread: a small disc, who, when, the body.
fn draw_reply(doc: &mut Document, parent: NodeId, post: &Post<'_>, draw: &Draw<'_>) -> NodeId {
	ui!(retain doc, parent =>
		<div class="gh-reply">
			<div class="gh-reply-head">
				<AuthorAvatar props={post.avatar.clone()}/>
				{|doc, parent| post_head(doc, parent, post)}
			</div>
			<div class="gh-reply-body">
				<Prose props={ProseProps { source: post.body, repo: draw.repo, block: draw.block, images: draw.images }}/>
			</div>
			if !post.reactions.is_empty() {
				<div class="gh-reacts">{|doc, parent| reactions(doc, parent, &post.reactions)}</div>
			}
		</div>
	)
}

/// A compact line (`commits`: a push's commit rows under it).
fn draw_line(doc: &mut Document, parent: NodeId, line: &Line, commits: &[CommitRow]) -> NodeId {
	let (icon, tone) = line.glyph;
	ui!(retain doc, parent =>
		<div class="gh-tl-item gh-tl-ev">
			<span class="gh-tl-gut"><span class={format!("gh-tone gh-tl-glyph {tone}")}><i:{icon}/></span></span>
			<div class="gh-ev">
				<div class="gh-ev-line">
					if let Some(av) = &line.avatar {
						<AuthorAvatar props={av.clone()}/>
					}
					<span class="gh-ev-words">{|doc, parent| bits(doc, parent, &line.bits)}</span>
					<span class="gh-ev-at" title={parts::date(&line.at)}>{parts::ago(&line.at)}</span>
				</div>
				if !commits.is_empty() {
					<div class="gh-push">
						for c in commits, key = c.short.clone() {
							<div class="gh-push-row">
								<i:commit/>
								<span class="gh-push-msg" title={c.headline.clone()}>{c.headline.clone()}</span>
								<span class="gh-sha" data-href={c.url.clone()}
									on:click={|doc: &mut Document, _: &mut UiEvent| {
										crate::view::defer(doc, |app| {
											peek::close_hover(app);
										});
									}}
									on:pointerenter={{
										let hover = c.hover.clone();
										move |doc: &mut Document, ev: &mut UiEvent| {
											let anchor = ev.current;
											let hover = hover.clone();
											crate::view::defer(doc, move |app| {
												peek::hover_commit(app, anchor, hover);
											});
										}
									}}
									on:pointerleave={|doc: &mut Document, ev: &mut UiEvent| {
										let anchor = ev.current;
										crate::view::defer(doc, move |app| {
											peek::leave_hover(app, anchor);
										});
									}}>{c.short.clone()}</span>
							</div>
						}
					</div>
				}
			</div>
		</div>
	)
}

/// A line's words.
fn bits(doc: &mut Document, parent: NodeId, bits: &[Bit]) -> NodeId {
	ui!(retain doc, parent =>
		<span class="gh-bits">
			for (i, bit) in bits.iter().enumerate(), key = i {
				<span class="gh-bw">
				match bit {
					Bit::Text(text) => { <span class="gh-bit">{text.clone()}</span> },
					Bit::Who(login) => { <span class="gh-bit who">{login.clone()}</span> },
					Bit::Strong(text) => { <span class="gh-bit strong">{text.clone()}</span> },
					Bit::Struck(text) => { <span class="gh-bit struck">{text.clone()}</span> },
					Bit::Label(name, color) => {
						<span class="gh-label" style:--tc={color.as_deref()}>{name.clone()}</span>
					},
					Bit::Link(text, href) => {
						<span class="gh-bit link" data-href={href.clone()}>{text.clone()}</span>
					},
					Bit::Sha(short, href) => {
						<span class="gh-sha" data-href={href.clone()}>{short.clone()}</span>
					},
				}
				</span>
			}
		</span>
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn rc(id: u64, review: u64, reply: Option<u64>, at: &str) -> ReviewComment {
		ReviewComment {
			id,
			pull_request_review_id: Some(review),
			in_reply_to_id: reply,
			created_at: at.to_owned(),
			..ReviewComment::default()
		}
	}

	fn ev(kind: &str, who: &str, at: &str) -> Event {
		Event {
			event: kind.to_owned(),
			actor: Some(model::Actor { login: who.to_owned(), ..model::Actor::default() }),
			created_at: Some(at.to_owned()),
			..Event::default()
		}
	}

	#[test]
	fn answers_join_the_thread_their_chain_starts() {
		let comments = [
			rc(1, 10, None, "2026-01-01T00:00:00Z"),
			rc(2, 10, None, "2026-01-01T00:00:01Z"),
			rc(4, 30, Some(3), "2026-01-01T00:00:04Z"),
			rc(3, 20, Some(1), "2026-01-01T00:00:03Z"),
			rc(5, 20, Some(99), "2026-01-01T00:00:05Z"),
		];
		let found: Vec<(u64, Vec<u64>)> = threads(&comments)
			.iter()
			.map(|t| (t.root.id, t.replies.iter().map(|r| r.id).collect()))
			.collect();
		assert_eq!(found, [(1, vec![3, 4]), (2, vec![]), (5, vec![])]);
	}

	#[test]
	fn entries_group_pushes_and_label_changes_and_drop_empty_reviews() {
		let mut review = ev("reviewed", "linus", "2026-01-01T00:05:00Z");
		review.id = Some(10);
		review.state = Some("commented".into());
		let mut empty = ev("reviewed", "grace", "2026-01-01T00:06:00Z");
		empty.id = Some(30);
		empty.state = Some("commented".into());
		let events = [
			ev("committed", "", "2026-01-01T00:00:00Z"),
			ev("committed", "", "2026-01-01T00:00:01Z"),
			ev("labeled", "ada", "2026-01-01T00:01:00Z"),
			ev("subscribed", "ada", "2026-01-01T00:01:01Z"),
			ev("unlabeled", "ada", "2026-01-01T00:01:30Z"),
			ev("labeled", "mira", "2026-01-01T00:01:31Z"),
			ev("labeled", "mira", "2026-01-01T00:09:00Z"),
			review,
			empty,
			ev("head_ref_force_pushed", "grace", "2026-01-01T00:07:00Z"),
			ev("committed", "", "2026-01-01T00:08:00Z"),
		];
		let comments =
			[rc(1, 10, None, "2026-01-01T00:05:00Z"), rc(2, 30, Some(1), "2026-01-01T00:06:00Z")];
		let shape: Vec<String> = entries(&events, threads(&comments))
			.iter()
			.map(|e| match e {
				Entry::Comment(_) => String::from("comment"),
				Entry::Review(_, threads, _) => format!("review/{}", threads.len()),
				Entry::Commits(push) => format!("push/{}", push.len()),
				Entry::Labels(group) => format!("labels/{}", group.len()),
				Entry::Event(e) => e.event.clone(),
			})
			.collect();
		assert_eq!(shape, [
			"push/2",
			"labels/2",
			"labels/1",
			"labels/1",
			"review/1",
			"head_ref_force_pushed",
			"push/1"
		]);
	}

	#[test]
	fn mentions_in_the_same_second_key_apart() {
		let mention = |url: &str| Event {
			source: Some(model::EventSource {
				issue: Some(model::SourceIssue { html_url: url.to_owned(), ..Default::default() }),
			}),
			..ev("cross-referenced", "ada", "2026-12-21T14:03:00Z")
		};
		let a = mention("https://github.com/o/r/pull/13874");
		let b = mention("https://github.com/o/r/pull/13875");
		assert_ne!(event_key(&a), event_key(&b));
		let with_id = Event { id: Some(7), ..a.clone() };
		assert_eq!(event_key(&with_id), "e7");
	}

	#[test]
	fn a_hunk_tail_keeps_the_hunks_line_numbers() {
		let hunk = "@@ -80,6 +80,8 @@ impl Manifest {\n a\n-b\n+c\n+d\n e\n+f";
		assert_eq!(hunk_tail(hunk, 3), "@@ -82,1 +82,3 @@\n+d\n e\n+f");
		assert_eq!(hunk_tail(hunk, 10), "@@ -80,3 +80,5 @@\n a\n-b\n+c\n+d\n e\n+f");
		assert_eq!(hunk_tail("no header\n+x", 1), "no header\n+x");
	}
}
