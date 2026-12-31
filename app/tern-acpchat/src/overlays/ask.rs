//! The question sheet (← Hermes `prompts.tsx` clarify) for form-mode
//! `elicitation/create` (one field per property of the requested schema)
//! and Cursor's `cursor/ask_question` (one choice block per question).
//! Strings and numbers are typed, enums and booleans are radio rows,
//! arrays of enums are checkboxes. A click or tap on a row picks it (a
//! checkbox flips), as Space does to the highlighted row, so the sheet
//! answers without keys (a phone's). Each field is checked against its
//! schema as it's answered, its problem shown under it; Submit is refused
//! while any field has one. Submit accepts, Decline (Skip) declines, Esc
//! cancels.
//!
//! Fields Codex marks secret (`_meta.codex.isSecret`) show bullets, never
//! their text. Enter moves to the next field, or submits on the last; it
//! passes by omp's Other answer to a question it just picked an answer to
//! (`<key>__other`), so one Enter answers a one-question omp ask.
//!
//! A heading that already asks the first question (Codex's async questions)
//! stands in for that field's title, so the question reads once.

use std::{
	collections::{BTreeMap, BTreeSet},
	sync::LazyLock,
};

use serde_json::Value;
use stencil_acp::{acp, ext::cursor};
use tern_sdk::{Key, Node, ui};

use crate::{
	composer::{Composer, KeyResult},
	history::History,
	msg::Msg,
	overlay::{
		Action, Button, Choice, Effect, Overlay, Step, actions_row, digit, item_key, moved, msg,
		option_list,
	},
};

/// The question sheet's key.
pub const KEY: &str = "ask";

/// Suffix of omp's free-text "Other" property: `<key>__other` answers choice
/// `<key>` in the user's own words.
const OTHER_SUFFIX: &str = "__other";

/// One choice of a choice field.
struct Opt {
	/// What the answer carries (the enum value, Cursor's option id).
	value:  String,
	/// What the row shows.
	label:  String,
	/// The option's description, shown under its label.
	detail: Option<String>,
}

impl Opt {
	/// The choice of an untitled enum value.
	fn plain(value: &str) -> Self {
		Self { value: value.to_owned(), label: value.to_owned(), detail: None }
	}

	/// The choice of a titled enum option.
	fn titled(option: &acp::EnumOption) -> Self {
		Self {
			value:  option.value.clone(),
			label:  option.title.clone(),
			detail: option.description.clone().filter(|d| !d.trim().is_empty()),
		}
	}
}

/// What a typed string must satisfy.
#[derive(Default)]
struct TextRules {
	/// The fewest characters.
	min_length: Option<u32>,
	/// The most characters.
	max_length: Option<u32>,
	/// The pattern it must contain a match of (JSON Schema's unanchored
	/// ECMA semantics), with its source for the message.
	pattern:    Option<(Pattern, String)>,
	/// Its format.
	format:     Option<acp::StringFormat>,
}

/// A string field's compiled `pattern`: Rust's `regex` when it takes the
/// pattern, else Oniguruma for what `regex` refuses (lookaround,
/// backreferences).
enum Pattern {
	/// Compiled by `regex`.
	Rust(regex::Regex),
	/// Compiled by Oniguruma in [`ECMA`] syntax.
	Onig(onig::Regex),
}

/// Oniguruma's syntax for JSON Schema's ECMA-262 patterns. Oniguruma has no
/// ECMAScript flavor; Java's is the closest built-in one (ECMA's escapes
/// including `\uHHHH`, lookahead and lookbehind, backreferences, `^`/`$`
/// at the string's ends rather than Ruby's line anchors), with ES2018's
/// named groups `(?<name>…)` and `\k<name>` added. It lives in a static
/// because a compiled `onig::Regex` keeps pointing at its syntax.
static ECMA: LazyLock<onig::Syntax> = LazyLock::new(|| {
	let mut syntax = *onig::Syntax::java();
	syntax.enable_operators(
		onig::SyntaxOperator::SYNTAX_OPERATOR_QMARK_LT_NAMED_GROUP
			| onig::SyntaxOperator::SYNTAX_OPERATOR_ESC_K_NAMED_BACKREF,
	);
	syntax
});

impl Pattern {
	/// `source` compiled by `regex`, else by Oniguruma; both engines' errors
	/// when neither takes it.
	fn new(source: &str) -> Result<Self, (regex::Error, onig::Error)> {
		regex::Regex::new(source)
			.map(Self::Rust)
			.or_else(|by_regex| {
				onig::Regex::with_options(source, onig::RegexOptions::REGEX_OPTION_NONE, &ECMA)
					.map(Self::Onig)
					.map_err(|by_onig| (by_regex, by_onig))
			})
	}

	/// Whether `text` contains a match (JSON Schema searches, unanchored).
	fn found(&self, text: &str) -> bool {
		match self {
			Self::Rust(re) => re.is_match(text),
			Self::Onig(re) => re.find(text).is_some(),
		}
	}
}

/// How a field is answered.
enum Kind {
	/// Typed text.
	Text(TextRules),
	/// A typed number.
	Number {
		/// The smallest value.
		min: Option<f64>,
		/// The largest value.
		max: Option<f64>,
	},
	/// A typed whole number.
	Integer {
		/// The smallest value.
		min: Option<i64>,
		/// The largest value.
		max: Option<i64>,
	},
	/// One of these.
	One(Vec<Opt>),
	/// Any of these.
	Many {
		/// The choices.
		options: Vec<Opt>,
		/// The fewest picks.
		min:     Option<u64>,
		/// The most picks.
		max:     Option<u64>,
	},
	/// Yes or no.
	Bool,
}

/// `_meta.codex` of a property schema: `{isSecret?, isOther?, questionId?,
/// role?}`.
fn codex(meta: Option<&acp::Meta>) -> Option<&serde_json::Map<String, Value>> {
	meta?.get("codex")?.as_object()
}

/// One property of the form.
struct Field {
	/// The property name.
	name:      String,
	/// What the sheet calls it.
	label:     String,
	/// Its description.
	note:      Option<String>,
	/// Whether an answer is required.
	required:  bool,
	/// How it's answered.
	kind:      Kind,
	/// Typed text is shown as bullets.
	secret:    bool,
	/// The question a note field belongs to: a Codex `user_note` or an
	/// [`OTHER_SUFFIX`] answer.
	companion: Option<String>,
	/// The note is the user's own answer instead of a picked one (omp's
	/// Other), so Enter on its answered question passes it by.
	other:     bool,
	/// The typed answer.
	text:      Composer,
	/// The highlighted row of a choice field.
	selected:  usize,
	/// The chosen row of a radio field.
	chosen:    Option<usize>,
	/// The checked rows of a checkbox field.
	picked:    BTreeSet<usize>,
	/// The user answered it, so its problems show.
	touched:   bool,
}

impl Field {
	/// A field of `kind` for property `name`.
	fn of(name: &str, label: Option<String>, note: Option<String>, kind: Kind) -> Self {
		Self {
			name: name.to_owned(),
			label: label
				.filter(|t| !t.trim().is_empty())
				.unwrap_or_else(|| name.to_owned()),
			note,
			required: false,
			kind,
			secret: false,
			companion: None,
			other: false,
			text: Composer::new(History::default()),
			selected: 0,
			chosen: None,
			picked: BTreeSet::new(),
			touched: false,
		}
	}

	/// The field for property `name`.
	fn new(name: &str, schema: &acp::ElicitationPropertySchema, required: bool) -> Self {
		let mut field = match schema {
			acp::ElicitationPropertySchema::String(s) => {
				let options: Option<Vec<Opt>> = s
					.one_of
					.as_ref()
					.map(|o| o.iter().map(Opt::titled).collect())
					.or_else(|| {
						s.enum_values
							.as_ref()
							.map(|v| v.iter().map(|e| Opt::plain(e)).collect())
					});
				let mut field = if let Some(options) = options {
					let chosen = s
						.default
						.as_ref()
						.and_then(|d| options.iter().position(|o| o.value == *d));
					let mut field =
						Self::of(name, s.title.clone(), s.description.clone(), Kind::One(options));
					field.chosen = chosen;
					field
				} else {
					let pattern = s.pattern.as_ref().and_then(|p| match Pattern::new(p) {
						Ok(re) => Some((re, p.clone())),
						Err((by_regex, by_onig)) => {
							tracing::debug!(field = name, pattern = %p, regex = %by_regex, onig = %by_onig, "ignoring an elicitation pattern neither regex engine takes");
							None
						},
					});
					let rules = TextRules {
						min_length: s.min_length,
						max_length: s.max_length,
						pattern,
						format: s.format,
					};
					let mut field =
						Self::of(name, s.title.clone(), s.description.clone(), Kind::Text(rules));
					if let Some(default) = &s.default {
						field.text.set(default.clone(), None);
					}
					field
				};
				if let Some(codex) = codex(s.meta.as_ref()) {
					field.secret = codex.get("isSecret").and_then(Value::as_bool) == Some(true);
					if codex.get("role").and_then(Value::as_str) == Some("user_note") {
						field.companion = codex
							.get("questionId")
							.and_then(Value::as_str)
							.map(str::to_owned);
					}
				}
				field
			},
			acp::ElicitationPropertySchema::Number(n) => {
				let kind = Kind::Number { min: n.minimum, max: n.maximum };
				let mut field = Self::of(name, n.title.clone(), n.description.clone(), kind);
				if let Some(default) = n.default {
					field.text.set(default.to_string(), None);
				}
				field.secret = secret(n.meta.as_ref());
				field
			},
			acp::ElicitationPropertySchema::Integer(n) => {
				let kind = Kind::Integer { min: n.minimum, max: n.maximum };
				let mut field = Self::of(name, n.title.clone(), n.description.clone(), kind);
				if let Some(default) = n.default {
					field.text.set(default.to_string(), None);
				}
				field.secret = secret(n.meta.as_ref());
				field
			},
			acp::ElicitationPropertySchema::Boolean(b) => {
				let mut field = Self::of(name, b.title.clone(), b.description.clone(), Kind::Bool);
				field.chosen = b.default.map(|d| usize::from(!d));
				field
			},
			acp::ElicitationPropertySchema::Array(a) => {
				let options: Vec<Opt> = match &a.items {
					acp::MultiSelectItems::String(s) => s.values.iter().map(|v| Opt::plain(v)).collect(),
					acp::MultiSelectItems::Titled(t) => t.options.iter().map(Opt::titled).collect(),
					_ => Vec::new(),
				};
				let picked = a
					.default
					.iter()
					.flatten()
					.filter_map(|d| options.iter().position(|o| o.value == *d))
					.collect();
				let kind = Kind::Many { options, min: a.min_items, max: a.max_items };
				let mut field = Self::of(name, a.title.clone(), a.description.clone(), kind);
				field.picked = picked;
				field
			},
			_ => Self::of(name, None, None, Kind::Text(TextRules::default())),
		};
		field.required = required;
		field.selected = field.chosen.unwrap_or(0);
		field
	}

	/// Whether the field is typed into.
	const fn typed(&self) -> bool {
		matches!(self.kind, Kind::Text(_) | Kind::Number { .. } | Kind::Integer { .. })
	}

	/// The rows of a choice field: `(label, detail)`.
	fn rows(&self) -> Vec<(std::borrow::Cow<'_, str>, Option<&str>)> {
		match &self.kind {
			Kind::One(o) | Kind::Many { options: o, .. } => o
				.iter()
				.map(|o| (std::borrow::Cow::Borrowed(o.label.as_str()), o.detail.as_deref()))
				.collect(),
			Kind::Bool => vec![
				(stencil_i18n::tr!("overlays_ask.yes"), None),
				(stencil_i18n::tr!("overlays_ask.no"), None),
			],
			Kind::Text(_) | Kind::Number { .. } | Kind::Integer { .. } => Vec::new(),
		}
	}

	/// The number of rows of a choice field.
	const fn count(&self) -> usize {
		match &self.kind {
			Kind::One(o) | Kind::Many { options: o, .. } => o.len(),
			Kind::Bool => 2,
			Kind::Text(_) | Kind::Number { .. } | Kind::Integer { .. } => 0,
		}
	}

	/// Activates row `i`: a radio row is chosen, a checkbox toggles.
	fn activate(&mut self, i: usize) {
		if i >= self.count() {
			return;
		}
		self.selected = i;
		self.touched = true;
		if matches!(self.kind, Kind::Many { .. }) {
			if !self.picked.remove(&i) {
				self.picked.insert(i);
			}
		} else {
			self.chosen = Some(i);
		}
	}

	/// The values of the chosen or checked rows.
	fn choices(&self) -> Vec<String> {
		match &self.kind {
			Kind::One(options) => self
				.chosen
				.and_then(|i| options.get(i))
				.map(|o| o.value.clone())
				.into_iter()
				.collect(),
			Kind::Many { options, .. } => self
				.picked
				.iter()
				.filter_map(|&i| options.get(i))
				.map(|o| o.value.clone())
				.collect(),
			_ => Vec::new(),
		}
	}

	/// The answer, `Ok(None)` when unanswered, or what's wrong with it.
	fn value(&self) -> Result<Option<acp::ElicitationContentValue>, String> {
		let label = &self.label;
		let text = self.text.text.trim();
		let value = match &self.kind {
			Kind::Text(_) | Kind::Number { .. } | Kind::Integer { .. } if text.is_empty() => None,
			Kind::Text(rules) => {
				rules.check(label, text)?;
				Some(acp::ElicitationContentValue::String(text.to_owned()))
			},
			Kind::Number { min, max } => {
				let n = text
					.parse::<f64>()
					.ok()
					.filter(|n| n.is_finite())
					.ok_or_else(|| stencil_i18n::tr!("overlays_ask.must_be_a_number", label = label))?;
				bounds(label, n, *min, *max)?;
				Some(acp::ElicitationContentValue::Number(n))
			},
			Kind::Integer { min, max } => {
				let n = integer(text).ok_or_else(|| {
					stencil_i18n::tr!("overlays_ask.must_be_a_whole_number", label = label)
				})?;
				bounds(label, n, *min, *max)?;
				Some(acp::ElicitationContentValue::Integer(n))
			},
			Kind::One(_) => self
				.choices()
				.pop()
				.map(acp::ElicitationContentValue::String),
			Kind::Bool => self
				.chosen
				.map(|i| acp::ElicitationContentValue::Boolean(i == 0)),
			Kind::Many { min, max, .. } => {
				let picked = self.choices();
				if picked.is_empty() {
					None
				} else {
					let count = picked.len() as u64;
					if let Some(min) = *min
						&& count < min
					{
						return Err(stencil_i18n::tr!(
							"overlays_ask.pick_at_least_for",
							min = min,
							label = label
						));
					}
					if let Some(max) = *max
						&& count > max
					{
						return Err(stencil_i18n::tr!(
							"overlays_ask.pick_at_most_for",
							max = max,
							label = label
						));
					}
					Some(acp::ElicitationContentValue::StringArray(picked))
				}
			},
		};
		if value.is_none() && self.required {
			return Err(stencil_i18n::tr!("overlays_ask.needs_an_answer", label = label));
		}
		Ok(value)
	}

	/// What's wrong with the answer, when anything is.
	fn problem(&self) -> Option<String> {
		self.value().err()
	}

	/// The text the field shows: bullets for a secret (one per UTF-16 unit,
	/// so Tern's native edit offsets still match the real text).
	fn shown(&self) -> String {
		if self.secret {
			"•".repeat(self.text.text.encode_utf16().count())
		} else {
			self.text.text.clone()
		}
	}

	/// The typed field's placeholder.
	fn placeholder(&self) -> String {
		match &self.kind {
			_ if self.secret => stencil_i18n::tr!("overlays_ask.type_the_secret").into_owned(),
			Kind::Number { .. } | Kind::Integer { .. } => {
				stencil_i18n::tr!("overlays_ask.type_a_number").into_owned()
			},
			Kind::Text(rules) => match rules.format {
				Some(acp::StringFormat::Email) => "name@example.com".to_owned(),
				Some(acp::StringFormat::Uri) => "https://…".to_owned(),
				Some(acp::StringFormat::Date) => "YYYY-MM-DD".to_owned(),
				Some(acp::StringFormat::DateTime) => "YYYY-MM-DDTHH:MM:SSZ".to_owned(),
				_ => stencil_i18n::tr!("overlays_ask.type_your_answer").into_owned(),
			},
			_ => stencil_i18n::tr!("overlays_ask.type_your_answer").into_owned(),
		}
	}
}

/// Whether `_meta.codex.isSecret` is set.
fn secret(meta: Option<&acp::Meta>) -> bool {
	codex(meta)
		.and_then(|c| c.get("isSecret"))
		.and_then(Value::as_bool)
		== Some(true)
}

/// A whole number: an integer literal, or a number without a fraction
/// (`3.0`), as JSON Schema's `integer` accepts.
fn integer(text: &str) -> Option<i64> {
	text.parse::<i64>().ok().or_else(|| {
		let n = text.parse::<f64>().ok()?;
		// Exactly representable whole numbers only.
		(n.is_finite() && n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0).then_some(n as i64)
	})
}

/// `n` against `min..=max`.
fn bounds<T: PartialOrd + std::fmt::Display>(
	label: &str,
	n: T,
	min: Option<T>,
	max: Option<T>,
) -> Result<(), String> {
	if let Some(min) = min
		&& n < min
	{
		return Err(stencil_i18n::tr!(
			"overlays_ask.must_be_at_least",
			label = label,
			min = min.to_string()
		));
	}
	if let Some(max) = max
		&& n > max
	{
		return Err(stencil_i18n::tr!(
			"overlays_ask.must_be_at_most",
			label = label,
			max = max.to_string()
		));
	}
	Ok(())
}

impl TextRules {
	/// What's wrong with `text`, a non-empty answer.
	fn check(&self, label: &str, text: &str) -> Result<(), String> {
		let chars = text.chars().count();
		if let Some(min) = self.min_length
			&& chars < min as usize
		{
			return Err(stencil_i18n::tr!(
				"overlays_ask.needs_at_least_characters",
				label = label,
				min = min
			));
		}
		if let Some(max) = self.max_length
			&& chars > max as usize
		{
			return Err(stencil_i18n::tr!(
				"overlays_ask.takes_at_most_characters",
				label = label,
				max = max
			));
		}
		if let Some((re, source)) = &self.pattern
			&& !re.found(text)
		{
			return Err(stencil_i18n::tr!(
				"overlays_ask.must_match",
				label = label,
				source = source.as_str()
			));
		}
		let fits = match self.format {
			Some(acp::StringFormat::Email) => email(text),
			Some(acp::StringFormat::Uri) => uri(text),
			Some(acp::StringFormat::Date) => date(text),
			Some(acp::StringFormat::DateTime) => text.parse::<jiff::Timestamp>().is_ok(),
			_ => true,
		};
		if !fits {
			let what = match self.format {
				Some(acp::StringFormat::Email) => {
					stencil_i18n::tr!("overlays_ask.an_email_address").into_owned()
				},
				Some(acp::StringFormat::Uri) => {
					stencil_i18n::tr!("overlays_ask.a_uri_scheme").into_owned()
				},
				Some(acp::StringFormat::Date) => {
					stencil_i18n::tr!("overlays_ask.a_date_yyyy_mm_dd").into_owned()
				},
				_ => {
					stencil_i18n::tr!("overlays_ask.a_date_and_time_with_an_offset_yyyy_mm_ddthh_mm_ssz")
						.into_owned()
				},
			};
			return Err(stencil_i18n::tr!(
				"overlays_ask.must_be",
				label = label,
				what = what.as_str()
			));
		}
		Ok(())
	}
}

/// `local@domain.tld`, no spaces: the shape a mail address has.
fn email(text: &str) -> bool {
	let Some((local, domain)) = text.rsplit_once('@') else {
		return false;
	};
	!text.contains(char::is_whitespace)
		&& !local.is_empty()
		&& domain.contains('.')
		&& !domain.starts_with('.')
		&& !domain.ends_with('.')
		&& !domain.contains("..")
}

/// An absolute URI: an RFC 3986 scheme, `:`, then something, no spaces.
fn uri(text: &str) -> bool {
	let Some((scheme, rest)) = text.split_once(':') else {
		return false;
	};
	let mut chars = scheme.chars();
	chars.next().is_some_and(|c| c.is_ascii_alphabetic())
		&& chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
		&& !rest.is_empty()
		&& !text.contains(char::is_whitespace)
}

/// A full-date (`YYYY-MM-DD`) that exists on the calendar.
fn date(text: &str) -> bool {
	text.len() == 10 && text.parse::<jiff::civil::Date>().is_ok()
}

/// Who asked, so the answer goes back in their shape.
enum Reply {
	/// `elicitation/create`.
	Elicitation,
	/// `cursor/ask_question`.
	Cursor,
}

/// One question request on screen.
pub struct Ask {
	/// The JSON-RPC id to answer.
	id:        Value,
	/// Who asked.
	reply:     Reply,
	/// What the agent asks.
	message:   String,
	/// The form's fields.
	fields:    Vec<Field>,
	/// The field holding the keys.
	at:        usize,
	/// A submit was tried: every field's problem shows.
	submitted: bool,
}

impl Ask {
	/// The sheet for form request `id`.
	pub fn new(id: Value, message: String, form: &acp::ElicitationFormMode) -> Self {
		let schema = &form.requested_schema;
		let required: BTreeSet<&str> = schema
			.required
			.iter()
			.flatten()
			.map(String::as_str)
			.collect();
		let mut fields: Vec<Field> = schema
			.properties
			.iter()
			.map(|(name, prop)| Field::new(name, prop, required.contains(name.as_str())))
			.collect();
		for i in 0..fields.len() {
			let field = &fields[i];
			if field.companion.is_none()
				&& field.typed()
				&& let Some(question) = field.name.strip_suffix(OTHER_SUFFIX)
				&& let Some(parent) = fields.iter().find(|f| f.name == question && !f.typed())
			{
				// omp repeats the question in its generated hint. Keep any
				// instructions the agent supplied instead.
				let repeated = field
					.note
					.as_deref()
					.and_then(|note| note.strip_prefix("Optional free-form answer to: "))
					== Some(parent.label.as_str());
				let question = question.to_owned();
				let field = &mut fields[i];
				field.companion = Some(question);
				field.other = true;
				if repeated {
					field.note = None;
				}
			}
		}
		let (notes, mut fields): (Vec<Field>, Vec<Field>) =
			fields.into_iter().partition(|f| f.companion.is_some());
		// A note field (a Codex note, an Other answer) follows its question.
		for note in notes {
			let at = fields
				.iter()
				.position(|f| note.companion.as_ref() == Some(&f.name))
				.map_or(fields.len(), |i| i + 1);
			fields.insert(at, note);
		}
		let message = if message.trim().is_empty() {
			schema.title.clone().unwrap_or_else(|| {
				stencil_i18n::tr!("overlays_ask.the_agent_has_a_question").into_owned()
			})
		} else {
			message
		};
		Self { id, reply: Reply::Elicitation, message, fields, at: 0, submitted: false }
	}

	/// The sheet for Cursor's `cursor/ask_question` `id`: one choice block
	/// per question (checkboxes when it allows several), answered with
	/// [`cursor::AskOutcome`].
	pub fn cursor(id: Value, request: cursor::AskQuestion) -> Self {
		let fields = request
			.questions
			.into_iter()
			.map(|q| {
				let options = q
					.options
					.into_iter()
					.map(|c| Opt { value: c.id, label: c.label, detail: None })
					.collect();
				let kind = if q.allow_multiple {
					Kind::Many { options, min: None, max: None }
				} else {
					Kind::One(options)
				};
				Field::of(&q.id, Some(q.prompt), None, kind)
			})
			.collect();
		let message = request
			.title
			.filter(|t| !t.trim().is_empty())
			.unwrap_or_else(|| {
				stencil_i18n::tr!("overlays_ask.the_agent_has_a_question").into_owned()
			});
		Self { id, reply: Reply::Cursor, message, fields, at: 0, submitted: false }
	}

	/// The answer when the user turns the question down (Decline, Skip).
	fn decline(&self) -> Step {
		match self.reply {
			Reply::Elicitation => self.elicitation(acp::ElicitationAction::Decline),
			Reply::Cursor => self.cursor_reply(&cursor::AskOutcome::Skipped(None)),
		}
	}

	/// The answer when the user dismisses the sheet (Esc).
	fn cancel(&self) -> Step {
		match self.reply {
			Reply::Elicitation => self.elicitation(acp::ElicitationAction::Cancel),
			Reply::Cursor => self.cursor_reply(&cursor::AskOutcome::Cancelled),
		}
	}

	/// The elicitation answer `action`.
	fn elicitation(&self, action: acp::ElicitationAction) -> Step {
		Step::Finish(Effect::Elicitation {
			id:       self.id.clone(),
			response: acp::CreateElicitationResponse::new(action),
		})
	}

	/// The Cursor answer `outcome`.
	fn cursor_reply(&self, outcome: &cursor::AskOutcome) -> Step {
		Step::Finish(Effect::Respond { id: self.id.clone(), result: outcome.to_result() })
	}

	/// Submit: every field answered as its schema asks, or the sheet stays
	/// on the first field with a problem.
	fn submit(&mut self) -> Step {
		self.submitted = true;
		if let Some(i) = self.fields.iter().position(|f| f.problem().is_some()) {
			self.at = i;
			return Step::Stay;
		}
		match self.reply {
			Reply::Elicitation => {
				let content: BTreeMap<String, acp::ElicitationContentValue> = self
					.fields
					.iter()
					.filter_map(|f| Some((f.name.clone(), f.value().ok()??)))
					.collect();
				self.elicitation(acp::ElicitationAction::Accept(
					acp::ElicitationAcceptAction::new().content(content),
				))
			},
			Reply::Cursor => {
				let answers = self
					.fields
					.iter()
					.map(|f| cursor::Answer { question_id: f.name.clone(), option_ids: f.choices() })
					.filter(|a| !a.option_ids.is_empty())
					.collect();
				self.cursor_reply(&cursor::AskOutcome::Answered(answers))
			},
		}
	}

	/// Enter: the next field, or submit on the last one. A question's Other
	/// answer is passed by, as the pick answers it.
	fn advance(&mut self) -> Step {
		if let Some(field) = self.fields.get_mut(self.at)
			&& !field.typed()
			&& !matches!(field.kind, Kind::Many { .. })
			&& field.chosen.is_none()
		{
			let selected = field.selected;
			field.activate(selected);
		}
		let name = &self.fields[self.at].name;
		let next = (self.at + 1..self.fields.len()).find(|&i| {
			let f = &self.fields[i];
			!(f.other && f.companion.as_ref() == Some(name))
		});
		if let Some(next) = next {
			self.at = next;
			Step::Stay
		} else {
			self.submit()
		}
	}

	/// The field node `f<i>` an event's node id names.
	fn field_of(id: &str) -> Option<usize> {
		id.split('.')
			.find_map(|seg| seg.strip_prefix('f').and_then(|n| n.parse().ok()))
	}

	/// Whether the heading already asks the first field's question: it is that
	/// field's title, or the title and the count of the other questions, as
	/// codex-acp words a batch (`Which environment? (+1 more)`).
	fn heading_asks_first(&self) -> bool {
		let Some(rest) = self
			.fields
			.first()
			.and_then(|first| self.message.trim().strip_prefix(first.label.trim()))
		else {
			return false;
		};
		rest.is_empty()
			|| rest
				.strip_circumfix(" (+", " more)")
				.and_then(|count| count.parse::<usize>().ok())
				.is_some_and(|more| {
					let questions = self.fields.iter().filter(|f| f.companion.is_none()).count();
					more + 1 == questions
				})
	}

	/// The node of field `i`; a companion answer stays with its question.
	fn field_node(&self, id: &str, i: usize, field: &Field) -> Node<Msg> {
		let key = format!("f{i}");
		let (role, label) = if field.other {
			("omp.ask.other", "omp.ask.label")
		} else {
			("omp.ask.field", "omp.ask.heading")
		};
		let mut col = ui::col().role(role).gap("sm").key(key.as_str());
		if i > 0 || !self.heading_asks_first() {
			let mut head = vec![ui::span(field.label.as_str())];
			if field.required {
				head.push(ui::span(" *").style("dim"));
			}
			col = col.child(ui::text(head).key("label").role(label).wrap("word"));
		}
		if let Some(note) = &field.note {
			col = col.child(
				ui::text(ui::span(note.as_str()).style("muted"))
					.key("note")
					.role("omp.ask.note")
					.wrap("word"),
			);
		}
		col = if field.typed() {
			let input = ui::input()
				.key("input")
				.role("omp.ask.input")
				.variant(ui::InputVariant::Field)
				.text(field.shown())
				.cursor(field.text.cursor)
				.placeholder(field.placeholder())
				.on_edit(|e| msg(KEY, Action::Edit(e.clone())))
				.on_undo(msg(KEY, Action::Undo))
				.on_focus(msg(KEY, Action::Focus(key)));
			col.child(input)
		} else {
			let many = matches!(field.kind, Kind::Many { .. });
			let choices: Vec<Choice> = field
				.rows()
				.into_iter()
				.enumerate()
				.map(|(r, (label, detail))| {
					let recommended = label
						.strip_prefix("(Recommended) ")
						.filter(|text| !text.trim().is_empty());
					let mut choice = Choice::new(r.to_string(), recommended.unwrap_or(&label));
					choice.recommended = recommended.is_some();
					choice.detail = detail.map(str::to_owned);
					if many {
						choice.role = "omp.ask.check";
						choice.checked = field.picked.contains(&r);
					} else {
						choice.checked = field.chosen == Some(r);
					}
					choice
				})
				.collect();
			let selected = if i == self.at { self.focus(id) } else { None };
			col.child(option_list(KEY, &choices, selected))
		};
		if (self.submitted || field.touched)
			&& let Some(problem) = field.problem()
		{
			col = col.child(
				ui::text(problem)
					.key("error")
					.role("omp.ask.error")
					.tone("error")
					.wrap("word"),
			);
		}
		col.into()
	}

	/// The field a choice row's item id names, its row highlighted and the
	/// field taking the keys.
	fn row(&mut self, item: &str) -> Option<(&mut Field, usize)> {
		let i = Self::field_of(item)?;
		let r = item_key(item).parse().ok()?;
		let field = self.fields.get_mut(i)?;
		self.at = i;
		field.selected = r;
		Some((field, r))
	}
}

impl Overlay for Ask {
	fn key(&self) -> &str {
		KEY
	}

	fn docked(&self) -> bool {
		true
	}

	fn focus(&self, id: &str) -> Option<String> {
		let field = self.fields.get(self.at)?;
		let at = self.at;
		if field.typed() {
			Some(format!("{id}.body.f{at}.input"))
		} else {
			// Focus reveals this row even when the whole form, not the list,
			// scrolls.
			(field.selected < field.count())
				.then(|| format!("{id}.body.f{at}.options.{}", field.selected))
		}
	}

	fn node(&self, id: &str) -> Node<Msg> {
		let body = ui::col()
			.role("omp.ask.form")
			.key("body")
			.child(
				ui::md(self.message.as_str())
					.key("question")
					.role("omp.ask.question"),
			)
			.children(
				self
					.fields
					.iter()
					.enumerate()
					.map(|(i, f)| self.field_node(id, i, f)),
			);
		let hint = if self.fields.len() > 1 {
			stencil_i18n::tr!("overlays_ask.enter_tab_next_field").into_owned()
		} else {
			"enter".to_owned()
		};
		let (decline, decline_label) = match self.reply {
			Reply::Elicitation => ("decline", stencil_i18n::tr!("overlays_ask.decline").into_owned()),
			Reply::Cursor => ("skip", stencil_i18n::tr!("overlays_ask.skip").into_owned()),
		};
		ui::col()
			.key(KEY)
			.role("omp.overlay.ask")
			.child(body)
			.child(actions_row(KEY, &[
				Button {
					act:     decline,
					label:   &decline_label,
					keys:    &["ctrl+d"],
					hint:    "ctrl+d",
					primary: false,
				},
				Button {
					act:     "cancel",
					label:   &stencil_i18n::tr!("overlays_ask.cancel"),
					keys:    &["escape"],
					hint:    "escape",
					primary: false,
				},
				Button {
					act:     "submit",
					label:   &stencil_i18n::tr!("overlays_ask.submit"),
					keys:    &["enter"],
					hint:    &hint,
					primary: true,
				},
			]))
			.into()
	}

	fn key_press(&mut self, key: &Key) -> Step {
		let count = self.fields.len();
		if key.is("escape") {
			return self.cancel();
		}
		if key.is("ctrl+d") {
			return self.decline();
		}
		if count == 0 {
			return if key.is("enter") {
				self.submit()
			} else {
				Step::Stay
			};
		}
		if key.is("tab") {
			self.at = (self.at + 1) % count;
			return Step::Stay;
		}
		if key.is("shift+tab") {
			self.at = (self.at + count - 1) % count;
			return Step::Stay;
		}
		let field = &mut self.fields[self.at];
		if field.typed() {
			if key.is("up") || key.is("down") {
				self.at = if key.is("up") {
					(self.at + count - 1) % count
				} else {
					(self.at + 1) % count
				};
				return Step::Stay;
			}
			return match field.text.key(key) {
				KeyResult::Submit => self.advance(),
				KeyResult::Handled => {
					field.touched = true;
					Step::Stay
				},
				KeyResult::Ignored => Step::Stay,
			};
		}
		let rows = field.count();
		if let Some(to) = moved(key, field.selected, rows) {
			field.selected = to;
		} else if let Some(r) = digit(key, rows) {
			field.activate(r);
		} else if key.is("space") {
			let selected = field.selected;
			field.activate(selected);
		} else if key.is("enter") {
			return self.advance();
		}
		Step::Stay
	}

	fn paste(&mut self, text: &str) -> bool {
		let Some(field) = self.fields.get_mut(self.at).filter(|f| f.typed()) else {
			return false;
		};
		let at = field.text.cursor;
		field.text.splice(at, at, text);
		field.touched = true;
		true
	}

	fn action(&mut self, action: Action) -> Step {
		match action {
			Action::Act(act) => match act.as_str() {
				"submit" => self.submit(),
				"decline" | "skip" => self.decline(),
				"cancel" => self.cancel(),
				_ => Step::Stay,
			},
			Action::Edit(edit) => {
				if let Some(i) = Self::field_of(&edit.id)
					&& let Some(field) = self.fields.get_mut(i)
				{
					self.at = i;
					field.text.edit(&edit);
					field.touched = true;
				}
				Step::Stay
			},
			Action::Undo => {
				if let Some(field) = self.fields.get_mut(self.at) {
					field.text.undo();
				}
				Step::Stay
			},
			Action::Focus(key) => {
				// A focus event can still name a field from the previous Ask.
				if let Some(i) = Self::field_of(&key)
					&& i < self.fields.len()
				{
					self.at = i;
				}
				Step::Stay
			},
			Action::Select(item) => {
				if let Some((field, r)) = self.row(&item) {
					field.activate(r);
				}
				Step::Stay
			},
			// The double click's two clicks picked the row already (a
			// checkbox flipped and back, as anywhere else).
			Action::Activate(item) => {
				self.row(&item);
				Step::Stay
			},
			Action::Level(_) => Step::Stay,
		}
	}
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;
	use crate::view::tools::testkit::all;

	/// The sheet for a form request with `schema`.
	fn form(schema: Value) -> Ask {
		let form: acp::ElicitationFormMode = serde_json::from_value(json!({
			"sessionId": "s1",
			"requestedSchema": schema,
		}))
		.expect("a valid form");
		Ask::new(json!(7), "Questions".into(), &form)
	}

	/// The heading and the field titles on the sheet, in order.
	fn titles(ask: &Ask) -> Vec<String> {
		let sheet = ask.node("dock.composer.dialog.ask");
		let heading = all(&sheet, "md")
			.into_iter()
			.filter_map(|node| node.props().get("text")?.as_str().map(str::to_owned));
		let labels = all(&sheet, "text")
			.into_iter()
			.filter(|node| {
				node
					.props()
					.get("role")
					.is_some_and(|role| role == "omp.ask.heading" || role == "omp.ask.label")
			})
			.filter_map(|node| node.props()["spans"][0]["t"].as_str().map(str::to_owned));
		heading.chain(labels).collect()
	}

	/// The sheet codex-acp's async questions open: `message` over a choice
	/// with its note, and `more`.
	fn codex_async(message: &str, more: Option<Value>) -> Ask {
		let mut properties = json!({
			"question_0": {"type": "string", "title": "Which environment?", "oneOf": [
				{"const": "Staging", "title": "Staging"},
				{"const": "None of the above", "title": "None of the above"},
			], "_meta": {"codex": {"isOther": true}}},
			"question_0_note": {"type": "string", "title": "Additional answer or note", "_meta": {"codex": {"questionId": "question_0", "role": "user_note"}}},
		});
		if let Some(more) = more {
			properties["question_1"] = more;
		}
		let form: acp::ElicitationFormMode = serde_json::from_value(json!({
			"sessionId": "s1",
			"requestedSchema": {"type": "object", "properties": properties},
		}))
		.expect("a valid form");
		Ask::new(json!(7), message.into(), &form)
	}

	#[test]
	fn a_heading_that_asks_the_first_question_is_its_title() {
		const NOTE: &str = "Additional answer or note";
		assert_eq!(titles(&codex_async("Which environment?", None)), ["Which environment?", NOTE]);
		assert_eq!(titles(&codex_async(" Which environment?\n", None))[1..], [NOTE]);

		let second = || Some(json!({"type": "string", "title": "Anything else?"}));
		assert_eq!(titles(&codex_async("Which environment? (+1 more)", second())), [
			"Which environment? (+1 more)",
			NOTE,
			"Anything else?"
		]);
	}

	#[test]
	fn a_heading_that_asks_something_else_leaves_every_title() {
		const NOTE: &str = "Additional answer or note";
		for message in
			["Codex has a question", "Which environment? Pick one", "Which environment? (+4 more)"]
		{
			assert_eq!(titles(&codex_async(message, None)), [message, "Which environment?", NOTE]);
		}
		// The heading is not next to a later field, which needs its own title.
		let second = Some(json!({"type": "string", "title": "Anything else?"}));
		assert_eq!(titles(&codex_async("Anything else?", second)), [
			"Anything else?",
			"Which environment?",
			NOTE,
			"Anything else?"
		]);
	}

	/// A key that types `c`.
	fn typed(c: &str) -> Key {
		Key { name: c.to_owned(), text: Some(c.to_owned()), ..Key::default() }
	}

	/// Types `text` into the focused field.
	fn type_text(ask: &mut Ask, text: &str) {
		for c in text.chars() {
			ask.key_press(&typed(&c.to_string()));
		}
	}

	/// The problem of a one-field form with property `schema` answered
	/// `text`.
	fn problem(schema: Value, text: &str) -> Option<String> {
		let mut ask = form(json!({"type": "object", "properties": {"x": schema}}));
		ask.fields[0].text.set(text, None);
		ask.fields[0].problem()
	}

	#[test]
	fn typed_constraints() {
		let table: &[(Value, &str, bool)] = &[
			(json!({"type": "string", "minLength": 3}), "ab", false),
			(json!({"type": "string", "minLength": 3}), "abc", true),
			(json!({"type": "string", "maxLength": 3}), "abcd", false),
			// Characters, not bytes.
			(json!({"type": "string", "maxLength": 3}), "äöü", true),
			(json!({"type": "string", "pattern": "^[a-z]+$"}), "abc", true),
			(json!({"type": "string", "pattern": "^[a-z]+$"}), "abc1", false),
			// Unanchored, as JSON Schema searches.
			(json!({"type": "string", "pattern": "[0-9]"}), "ab1c", true),
			// An invalid pattern is no constraint.
			(json!({"type": "string", "pattern": "(["}), "anything", true),
			// Lookaround `regex` refuses falls back to Oniguruma.
			(json!({"type": "string", "pattern": "^(?!admin$).+$"}), "admin", false),
			(json!({"type": "string", "pattern": "^(?!admin$).+$"}), "administrator", true),
			(json!({"type": "string", "pattern": "(?<=@)example\\.com"}), "me@example.com", true),
			(json!({"type": "string", "pattern": "(?<=@)example\\.com"}), "example.com", false),
			// Backreferences, named the ES2018 way.
			(json!({"type": "string", "pattern": "^(?<c>.)\\k<c>$"}), "aa", true),
			(json!({"type": "string", "pattern": "^(?<c>.)\\k<c>$"}), "ab", false),
			(json!({"type": "string", "format": "email"}), "a@b.co", true),
			(json!({"type": "string", "format": "email"}), "a@b", false),
			(json!({"type": "string", "format": "email"}), "a b@c.de", false),
			(json!({"type": "string", "format": "uri"}), "https://x.dev/a", true),
			(json!({"type": "string", "format": "uri"}), "x.dev", false),
			(json!({"type": "string", "format": "date"}), "2024-02-29", true),
			(json!({"type": "string", "format": "date"}), "2023-02-29", false),
			(json!({"type": "string", "format": "date"}), "2024-06-19T10:00:00Z", false),
			(json!({"type": "string", "format": "date-time"}), "2024-06-19T10:00:00Z", true),
			(json!({"type": "string", "format": "date-time"}), "2024-06-19T10:00:00+02:00", true),
			(json!({"type": "string", "format": "date-time"}), "2024-06-19", false),
			(json!({"type": "number", "minimum": 1.5}), "1.4", false),
			(json!({"type": "number", "maximum": 2}), "2", true),
			(json!({"type": "number"}), "two", false),
			(json!({"type": "integer", "minimum": 1, "maximum": 10}), "0", false),
			(json!({"type": "integer", "minimum": 1, "maximum": 10}), "10", true),
			(json!({"type": "integer", "minimum": 1, "maximum": 10}), "11", false),
			(json!({"type": "integer"}), "2.5", false),
			(json!({"type": "integer"}), "3.0", true),
			// An optional empty answer is omitted, never checked.
			(json!({"type": "string", "minLength": 3}), "", true),
		];
		for (schema, text, ok) in table {
			assert_eq!(problem(schema.clone(), text).is_none(), *ok, "{schema} with {text:?}");
		}
	}

	#[test]
	fn required_and_multiselect_bounds() {
		let mut ask = form(json!({
			"type": "object",
			"properties": {
				"tags": {"type": "array", "minItems": 2, "maxItems": 2, "items": {"type": "string", "enum": ["a", "b", "c"]}},
			},
			"required": ["tags"],
		}));
		assert!(
			ask.fields[0]
				.problem()
				.is_some_and(|p| p.contains("needs an answer"))
		);
		ask.fields[0].activate(0);
		assert!(
			ask.fields[0]
				.problem()
				.is_some_and(|p| p.contains("at least 2"))
		);
		ask.fields[0].activate(1);
		assert_eq!(ask.fields[0].problem(), None);
		ask.fields[0].activate(2);
		assert!(
			ask.fields[0]
				.problem()
				.is_some_and(|p| p.contains("at most 2"))
		);
	}

	#[test]
	fn submit_is_blocked_while_a_field_has_a_problem_and_errors_show_inline() {
		let mut ask = form(json!({
			"type": "object",
			"properties": {"name": {"type": "string", "minLength": 2}},
			"required": ["name"],
		}));
		type_text(&mut ask, "a");
		assert!(
			format!("{:?}", ask.node("dock.composer.dialog.ask")).contains("at least 2"),
			"shown as the user types"
		);
		assert!(matches!(ask.key_press(&Key::named("enter")), Step::Stay));
		type_text(&mut ask, "b");
		match ask.key_press(&Key::named("enter")) {
			Step::Finish(Effect::Elicitation { response, .. }) => {
				let response = serde_json::to_value(response).expect("serializable");
				assert_eq!(response["content"]["name"], "ab");
			},
			_ => panic!("a valid answer submits"),
		}
	}

	#[test]
	fn enum_descriptions_show_under_their_choice() {
		let ask = form(json!({
			"type": "object",
			"properties": {"pick": {"type": "string", "oneOf": [
				{"const": "a", "title": "Alpha", "description": "The first one"},
			]}},
		}));
		assert!(format!("{:?}", ask.node("dock.composer.dialog.ask")).contains("The first one"));
	}

	#[test]
	fn a_codex_secret_never_renders_its_text() {
		let mut ask = form(json!({
			"type": "object",
			"properties": {"token": {"type": "string", "title": "Token", "_meta": {"codex": {"isSecret": true}}}},
		}));
		type_text(&mut ask, "hunter2");
		assert_eq!(ask.fields[0].text.text, "hunter2");
		let node = format!("{:?}", ask.node("dock.composer.dialog.ask"));
		assert!(!node.contains("hunter2"));
		assert!(node.contains("•••••••"));
	}

	#[test]
	fn a_codex_other_note_follows_its_question() {
		let mut ask = form(json!({
			"type": "object",
			"properties": {
				"a_q": {"type": "string", "oneOf": [
					{"const": "Yes", "title": "Yes"},
					{"const": "None of the above", "title": "None of the above", "description": "Provide a different answer in the note field."},
				], "_meta": {"codex": {"isOther": true}}},
				"b": {"type": "string"},
				"z_note": {"type": "string", "title": "Additional answer or note", "_meta": {"codex": {"questionId": "a_q", "role": "user_note"}}},
			},
			"required": ["a_q", "b"],
		}));
		let names: Vec<&str> = ask.fields.iter().map(|f| f.name.as_str()).collect();
		assert_eq!(names, ["a_q", "z_note", "b"]);
		assert!(ask.fields[1].typed());
		ask.key_press(&Key::named("enter"));
		assert_eq!(ask.fields[ask.at].name, "z_note", "Enter visits a Codex note");
	}

	/// omp's form of choice `db`, its Other answer, and `more`.
	fn omp_ask(more: Option<Value>) -> Ask {
		let mut properties = json!({
			"db": {"type": "string", "title": "Store", "oneOf": [
				{"const": "sqlite", "title": "SQLite"},
				{"const": "pg", "title": "Postgres"},
			]},
			"db__other": {"type": "string", "title": "Store — Other", "description": "Your own answer instead"},
		});
		if let Some(more) = more {
			properties["more"] = more;
		}
		form(json!({"type": "object", "properties": properties}))
	}

	/// The content a submitted sheet accepts with.
	fn accepted(step: Step) -> Value {
		match step {
			Step::Finish(Effect::Elicitation { response, .. }) => {
				serde_json::to_value(response).expect("serializable")["content"].clone()
			},
			_ => panic!("the sheet submits"),
		}
	}

	#[test]
	fn stale_focus_keeps_typing_in_the_current_ask_field() {
		let mut ask = form(json!({
			"type": "object",
			"properties": {"city": {"type": "string"}, "country": {"type": "string"}},
		}));
		ask.action(Action::Focus("f1".into()));
		type_text(&mut ask, "Ja");
		ask.action(Action::Focus("f2".into()));
		type_text(&mut ask, "pan");
		assert_eq!(accepted(ask.key_press(&Key::named("enter"))), json!({"country": "Japan"}));
	}

	#[test]
	fn one_enter_answers_an_omp_question_past_its_other_answer() {
		let mut ask = omp_ask(None);
		ask.key_press(&Key::named("down"));
		assert_eq!(accepted(ask.key_press(&Key::named("enter"))), json!({"db": "pg"}));

		let mut ask = omp_ask(None);
		ask.key_press(&Key::named("tab"));
		type_text(&mut ask, "duckdb");
		assert_eq!(accepted(ask.key_press(&Key::named("enter"))), json!({"db__other": "duckdb"}));

		let mut ask = omp_ask(Some(json!({"type": "string"})));
		assert!(matches!(ask.key_press(&Key::named("enter")), Step::Stay));
		assert_eq!(ask.fields[ask.at].name, "more", "the next question, not the Other answer");
	}

	#[test]
	fn a_paste_goes_into_the_other_answer_not_past_a_choice() {
		let mut ask = omp_ask(None);
		assert!(!ask.paste("duckdb"), "the choice list takes no text");
		ask.key_press(&Key::named("tab"));
		assert!(ask.paste("duck"));
		type_text(&mut ask, "db");
		assert_eq!(accepted(ask.key_press(&Key::named("enter"))), json!({"db__other": "duckdb"}));
	}

	/// Cursor's two-question fixture.
	fn cursor_ask() -> Ask {
		Ask::cursor(json!(3), cursor::AskQuestion {
			tool_call_id: "tc1".into(),
			title:        Some("Pick".into()),
			questions:    vec![
				cursor::Question {
					id:             "q1".into(),
					prompt:         "Which db?".into(),
					options:        vec![
						cursor::Choice { id: "pg".into(), label: "Postgres".into() },
						cursor::Choice { id: "my".into(), label: "MySQL".into() },
					],
					allow_multiple: false,
				},
				cursor::Question {
					id:             "q2".into(),
					prompt:         "Which tools?".into(),
					options:        vec![
						cursor::Choice { id: "a".into(), label: "A".into() },
						cursor::Choice { id: "b".into(), label: "B".into() },
					],
					allow_multiple: true,
				},
			],
		})
	}

	/// The result a finished step answers with.
	fn respond(step: Step) -> Value {
		match step {
			Step::Finish(Effect::Respond { id, result }) => {
				assert_eq!(id, json!(3));
				result
			},
			_ => panic!("the sheet answers the request"),
		}
	}

	#[test]
	fn cursor_answers_from_keys() {
		let mut ask = cursor_ask();
		ask.key_press(&Key::named("down"));
		assert!(
			matches!(ask.key_press(&Key::named("enter")), Step::Stay),
			"Enter picks MySQL, next question"
		);
		ask.key_press(&Key::named("1"));
		ask.key_press(&Key::named("2"));
		let result = respond(ask.key_press(&Key::named("enter")));
		let expected = cursor::AskOutcome::Answered(vec![
			cursor::Answer { question_id: "q1".into(), option_ids: vec!["my".into()] },
			cursor::Answer { question_id: "q2".into(), option_ids: vec!["a".into(), "b".into()] },
		]);
		assert_eq!(result, expected.to_result());
	}

	#[test]
	fn moving_between_questions_moves_only_the_highlight() {
		fn highlighted(ask: &Ask) -> Vec<String> {
			all(&ask.node("dock.composer.dialog.ask"), "list")
				.into_iter()
				.filter_map(|node| node.props().get("selected")?.as_str().map(str::to_owned))
				.collect()
		}

		let mut ask = omp_ask(Some(json!({"type": "boolean"})));
		ask.key_press(&Key::named("2"));
		assert_eq!(highlighted(&ask), ["dock.composer.dialog.ask.body.f0.options.1"]);
		ask.key_press(&Key::named("tab"));
		assert!(highlighted(&ask).is_empty(), "Other has the keys");
		ask.key_press(&Key::named("tab"));
		assert_eq!(highlighted(&ask), ["dock.composer.dialog.ask.body.f2.options.0"]);
		assert_eq!(accepted(ask.key_press(&Key::named("enter"))), json!({"db":"pg","more":true}));
	}

	#[test]
	fn a_recommendation_does_not_change_the_enum_value_sent_back() {
		let mut ask = form(json!({
			"type": "object",
			"properties": {"db": {"type": "string", "enum": ["(Recommended) SQLite", "Postgres"]}},
		}));
		let sheet = ask.node("dock.composer.dialog.ask");
		let option = all(&sheet, "item")
			.into_iter()
			.find(|node| node.props().contains_key("value"))
			.expect("recommended choice");
		assert_eq!(option.props()["label"][0]["t"], "SQLite");
		assert_eq!(
			accepted(ask.key_press(&Key::named("enter"))),
			json!({"db": "(Recommended) SQLite"})
		);
	}

	#[test]
	fn clicks_answer_without_keys() {
		let mut ask = cursor_ask();
		let click = |ask: &mut Ask, row: &str| {
			ask.action(Action::Select(format!("dock.composer.dialog.ask.body.{row}")));
		};
		click(&mut ask, "f0.options.1");
		click(&mut ask, "f1.options.0");
		click(&mut ask, "f1.options.1");
		click(&mut ask, "f1.options.0");
		// A double click on a checkbox: two clicks, then `activate`.
		click(&mut ask, "f1.options.1");
		click(&mut ask, "f1.options.1");
		ask.action(Action::Activate("dock.composer.dialog.ask.body.f1.options.1".into()));
		let result = respond(ask.action(Action::Act("submit".into())));
		let expected = cursor::AskOutcome::Answered(vec![
			cursor::Answer { question_id: "q1".into(), option_ids: vec!["my".into()] },
			cursor::Answer { question_id: "q2".into(), option_ids: vec!["b".into()] },
		]);
		assert_eq!(result, expected.to_result());
	}

	#[test]
	fn cursor_skip_and_cancel() {
		let mut ask = cursor_ask();
		assert_eq!(
			respond(ask.key_press(&Key { name: "d".into(), ctrl: true, ..Key::default() })),
			cursor::AskOutcome::Skipped(None).to_result()
		);
		let mut ask = cursor_ask();
		assert_eq!(
			respond(ask.action(Action::Act("skip".into()))),
			cursor::AskOutcome::Skipped(None).to_result()
		);
		let mut ask = cursor_ask();
		assert_eq!(
			respond(ask.key_press(&Key::named("escape"))),
			cursor::AskOutcome::Cancelled.to_result()
		);
	}
}
