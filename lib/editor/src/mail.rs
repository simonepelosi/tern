//! Email document importers for `.eml` (RFC 5322 / MIME) and `.mbox` (RFC 4155)
//! files, rendered read-only in Document mode ([`crate::DocxView`]).
//!
//! [`parse_eml`] decodes a single RFC 5322 message with folded headers,
//! RFC 2047 encoded words (`=?charset?B|Q?...?=`), recursive MIME multipart
//! trees, `base64` and `quoted-printable` transfer encodings, non-UTF-8
//! charsets via `encoding_rs`, HTML-to-Markdown fallback with `cid:` inline
//! image resolution into [`ImportedDoc::media`], and attachment extraction into
//! [`ImportedDoc::attachments`].
//!
//! [`parse_mbox`] splits a multi-message mailbox on `From ` envelope lines
//! (unescaping `>From ` body lines), renders every message in order with a
//! clickable table of contents ([`ImportedDoc::toc`]), and collects every
//! attachment and inline image.

use std::{borrow::Cow, fmt::Write as _, path::Path, sync::Arc};

use stencil_encoding::base64;
use stencil_filetype::FileType;
use stencil_hash::{HashMap, HashSet};
use stencil_markdown::anchor::{Slugger, headings, slug};
use stencil_textbuf::encoding::{Encoding, WINDOWS_1252};

use crate::doc_import::{Attachment, DocImporter, ImportedDoc, TocEntry};

/// Maximum MIME nesting depth before recursion stops, counted through
/// forwarded messages.
const MAX_MIME_DEPTH: usize = 32;
/// Maximum MIME parts processed per message; each forwarded message has its
/// own count, so long digests render whole.
const MAX_PARTS_PER_MESSAGE: usize = 256;
/// Maximum messages processed from a single `.mbox` file.
const MAX_MESSAGES: usize = 500;
/// Maximum headers parsed from a single header block.
const MAX_HEADERS: usize = 512;
/// Maximum attachments collected across an imported document.
const MAX_ATTACHMENTS: usize = 256;
/// Maximum inline media items collected across an imported document.
const MAX_MEDIA: usize = 256;
/// Maximum decoded byte size for any single MIME part (32 MiB).
const MAX_PART_BYTES: usize = 32 * 1024 * 1024;
/// Maximum HTML element nesting depth during HTML-to-Markdown conversion.
const MAX_HTML_DEPTH: usize = 128;
/// Maximum lines inspected by [`matches_eml`] while sniffing a header block.
const SNIFF_MAX_LINES: usize = 64;

/// The single-message email (`.eml`) document importer.
pub const EML_IMPORTER: DocImporter =
	DocImporter { kind: FileType::Eml, matches: matches_eml, import: parse_eml };

/// The Unix mailbox (`.mbox`) document importer.
pub const MBOX_IMPORTER: DocImporter =
	DocImporter { kind: FileType::Mbox, matches: matches_mbox, import: parse_mbox };

/// Whether `head` looks like an RFC 5322 email message (`.eml`).
fn matches_eml(_path: &Path, head: &[u8]) -> bool {
	if head.is_empty() || head.contains(&0) {
		return false;
	}
	let head = strip_utf8_bom(head);
	let mut saw_mail_header = false;
	let mut line_count = 0;
	let mut pos = 0;
	while pos < head.len() && line_count < SNIFF_MAX_LINES {
		let (line, next) = next_line(head, pos);
		pos = next;
		if line.is_empty() {
			break;
		}
		line_count += 1;
		// Allow an optional mbox `From ` envelope on line 1.
		if line_count == 1 && line.starts_with(b"From ") {
			continue;
		}
		// Folded header continuation line.
		if line_count > 1 && matches!(line[0], b' ' | b'\t') {
			continue;
		}
		let Some(colon) = line.iter().position(|&b| b == b':') else {
			return false;
		};
		let name = &line[..colon];
		if name.is_empty() || !name.iter().all(|&b| is_header_name_byte(b)) {
			return false;
		}
		if is_recognized_mail_header(name) {
			saw_mail_header = true;
		}
	}
	saw_mail_header
}

/// Whether `head` looks like an RFC 4155 `.mbox` archive (`From ` envelope).
fn matches_mbox(_path: &Path, head: &[u8]) -> bool {
	if head.is_empty() || head.contains(&0) {
		return false;
	}
	let head = strip_utf8_bom(head);
	let Some(rest) = head.strip_prefix(b"From ") else {
		return false;
	};
	let (first_line, _) = next_line(rest, 0);
	first_line.iter().any(|b| !b.is_ascii_whitespace())
}

/// Parses a single RFC 5322 / MIME `.eml` message into an [`ImportedDoc`].
pub fn parse_eml(bytes: &[u8]) -> Result<ImportedDoc, String> {
	let _span = tracing::debug_span!("mail_parse_eml", bytes = bytes.len()).entered();
	if bytes.is_empty() {
		return Err(String::from("Empty email file"));
	}
	let bytes = strip_utf8_bom(bytes);
	if bytes[..bytes.len().min(crate::SNIFF_LEN)].contains(&0) {
		return Err(String::from("Binary data is not a valid RFC 5322 email"));
	}
	// Tolerate a single leading mbox `From ` envelope line in exported `.eml`.
	let msg_bytes = if bytes.starts_with(b"From ") {
		let (_, next) = next_line(bytes, 0);
		&bytes[next..]
	} else {
		bytes
	};
	let parsed = parse_message(msg_bytes, None, 0)?;
	let mut markdown = String::new();
	if let Some(subject) = parsed.subject.as_deref().filter(|s| !s.is_empty()) {
		let _ = writeln!(markdown, "# {}\n", clean_heading_text(subject));
	}
	write_header_table(&mut markdown, &parsed);
	if !parsed.body.is_empty() {
		if !markdown.is_empty() {
			markdown.push('\n');
		}
		markdown.push_str(&parsed.body);
		if !markdown.ends_with('\n') {
			markdown.push('\n');
		}
	}
	Ok(ImportedDoc {
		markdown,
		media: parsed.media,
		toc: Vec::new(),
		attachments: parsed.attachments,
	})
}

/// Parses an `.mbox` mailbox containing one or more `From `-delimited messages
/// into an [`ImportedDoc`] with a table of contents and collected attachments.
pub fn parse_mbox(bytes: &[u8]) -> Result<ImportedDoc, String> {
	let _span = tracing::debug_span!("mail_parse_mbox", bytes = bytes.len()).entered();
	if bytes.is_empty() {
		return Err(String::from("Empty mailbox file"));
	}
	let bytes = strip_utf8_bom(bytes);
	if bytes[..bytes.len().min(crate::SNIFF_LEN)].contains(&0) {
		return Err(String::from("Binary data is not a valid mbox archive"));
	}
	if !bytes.starts_with(b"From ") {
		return Err(String::from("Mailbox does not start with a 'From ' envelope line"));
	}

	let raw_messages = split_mbox_messages(bytes);
	if raw_messages.is_empty() {
		return Err(String::from("No messages found in mailbox"));
	}

	let mut markdown = String::new();
	let mut media: HashMap<String, Arc<[u8]>> = HashMap::default();
	let mut attachments: Vec<Attachment> = Vec::new();
	let mut heading_marks: Vec<(String, usize)> = Vec::new();

	for (idx, raw) in raw_messages.into_iter().take(MAX_MESSAGES).enumerate() {
		let num = idx + 1;
		let prefix = format!("m{num}/");
		let unescaped = unescape_mbox_body(raw);
		let Ok(msg) = parse_message(&unescaped, Some(&prefix), 0) else {
			continue;
		};

		if !markdown.is_empty() {
			if !markdown.ends_with('\n') {
				markdown.push('\n');
			}
			markdown.push_str("\n---\n\n");
		}

		let display_title = msg
			.subject
			.as_deref()
			.map(str::trim)
			.filter(|s| !s.is_empty())
			.or_else(|| msg.from.as_deref().map(str::trim).filter(|s| !s.is_empty()))
			.map_or_else(|| format!("Message {num}"), clean_heading_text);
		let heading_text = format!("{num}. {display_title}");
		let heading_offset = markdown.len();
		let _ = writeln!(markdown, "## {heading_text}\n");
		heading_marks.push((heading_text, heading_offset));

		write_header_table(&mut markdown, &msg);
		if !msg.body.is_empty() {
			markdown.push('\n');
			markdown.push_str(&msg.body);
			if !markdown.ends_with('\n') {
				markdown.push('\n');
			}
		}

		for (key, data) in msg.media {
			if media.len() >= MAX_MEDIA {
				break;
			}
			media.insert(key, data);
		}
		for att in msg.attachments {
			if attachments.len() >= MAX_ATTACHMENTS {
				break;
			}
			attachments.push(att);
		}
	}

	if heading_marks.is_empty() {
		return Err(String::from("No readable messages found in mailbox"));
	}

	// Resolve exact heading anchors via the same Markdown slugger used by the
	// renderer.
	let rendered_headings = headings(&markdown);
	let mut fallback_slugger = Slugger::default();
	let toc: Vec<TocEntry> = heading_marks
		.into_iter()
		.map(|(title, offset)| {
			let anchor = rendered_headings
				.iter()
				.find(|(_, at)| *at == offset)
				.map_or_else(|| fallback_slugger.unique(&slug(&title)), |(a, _)| a.clone());
			TocEntry { title, anchor, level: 2 }
		})
		.collect();

	Ok(ImportedDoc { markdown, media, toc, attachments })
}

// --------------------------------------------------------------- mbox
// splitting

/// Splits an mbox byte slice into individual raw RFC 5322 messages (each with
/// its leading `From ` envelope line removed).
fn split_mbox_messages(bytes: &[u8]) -> Vec<&[u8]> {
	let mut out = Vec::new();
	let mut pos = 0;
	let mut msg_start: Option<usize> = None;

	while pos < bytes.len() {
		let line_start = pos;
		let (line, next) = next_line(bytes, pos);
		pos = next;
		if line.starts_with(b"From ") {
			if let Some(start) = msg_start {
				out.push(&bytes[start..line_start]);
				if out.len() >= MAX_MESSAGES {
					msg_start = None;
					break;
				}
			}
			msg_start = Some(pos);
		}
	}
	if let Some(start) = msg_start
		&& start <= bytes.len()
	{
		out.push(&bytes[start..]);
	}
	out
}

/// Unescapes mboxo / mboxrd `>From ` lines (`^>+From ` loses one leading `>`)
/// inside the body portion of a message while leaving headers untouched.
fn unescape_mbox_body(raw: &[u8]) -> Cow<'_, [u8]> {
	let (head_end, body_start) = split_header_body_offsets(raw);
	let body = &raw[body_start..];
	// Quick scan: if no `>From ` appears anywhere, borrow directly.
	if !body.windows(6).any(|w| w == b">From ") {
		return Cow::Borrowed(raw);
	}
	let mut out = Vec::with_capacity(raw.len());
	out.extend_from_slice(&raw[..head_end]);
	out.extend_from_slice(&raw[head_end..body_start]);
	let mut pos = 0;
	while pos < body.len() {
		let line_start = pos;
		let (line, next) = next_line(body, pos);
		pos = next;
		let gt_count = line.iter().take_while(|&&b| b == b'>').count();
		if gt_count > 0 && line[gt_count..].starts_with(b"From ") {
			// Strip one leading `>` while preserving the original line ending.
			out.extend_from_slice(&body[line_start + 1..pos]);
		} else {
			out.extend_from_slice(&body[line_start..pos]);
		}
	}
	Cow::Owned(out)
}

// --------------------------------------------------------------- message
// parsing

/// Parsed representation of one email message.
struct ParsedMessage {
	from:        Option<String>,
	to:          Option<String>,
	cc:          Option<String>,
	date:        Option<String>,
	subject:     Option<String>,
	body:        String,
	media:       HashMap<String, Arc<[u8]>>,
	attachments: Vec<Attachment>,
}

/// Parses one RFC 5322 message into headers, Markdown body, media, and
/// attachments. `depth` is the MIME nesting depth of its root entity: 0 for a
/// top-level message, deeper for a forwarded one.
fn parse_message(
	bytes: &[u8],
	media_prefix: Option<&str>,
	depth: usize,
) -> Result<ParsedMessage, String> {
	let (head_end, body_start) = split_header_body_offsets(bytes);
	let headers = parse_headers(&bytes[..head_end]);
	if headers.is_empty() {
		return Err(String::from("No RFC 5322 headers found"));
	}
	let has_mail_hdr = headers
		.iter()
		.any(|(name, _)| is_recognized_mail_header(name.as_bytes()));
	if !has_mail_hdr {
		return Err(String::from("Input does not contain recognizable email headers"));
	}

	let from = header_decoded(&headers, "from");
	let to = header_decoded(&headers, "to");
	let cc = header_decoded(&headers, "cc");
	let date = header_decoded(&headers, "date");
	let subject = header_decoded(&headers, "subject");

	let mut state = ParseState {
		parts_seen:   0,
		inline_seq:   0,
		att_seq:      0,
		media_prefix: media_prefix.unwrap_or(""),
		cid_map:      HashMap::default(),
		cid_order:    Vec::new(),
		used_cids:    HashSet::default(),
		media:        HashMap::default(),
		attachments:  Vec::new(),
	};

	let body_bytes = &bytes[body_start..];
	let collected =
		parse_entity(&headers, body_bytes, stencil_filetype::mime::TEXT_PLAIN, depth, &mut state);

	// Resolve HTML vs plain text at the message root.
	let mut body = finalize_body(collected, &mut state);

	// Register all referenced `cid:` images into `state.media`, and append any
	// unreferenced inline images so they remain visible.
	let cid_order = std::mem::take(&mut state.cid_order);
	for cid_key in cid_order {
		if let Some((media_key, label, img_bytes)) = state.cid_map.remove(&cid_key) {
			if state.media.len() < MAX_MEDIA {
				state.media.insert(media_key.clone(), img_bytes);
			}
			if !state.used_cids.contains(&cid_key) {
				if !body.is_empty() && !body.ends_with('\n') {
					body.push('\n');
				}
				if !body.is_empty() {
					body.push('\n');
				}
				let _ = writeln!(body, "![{}]({})", escape_md_alt(&label), media_key);
			}
		}
	}

	Ok(ParsedMessage {
		from,
		to,
		cc,
		date,
		subject,
		body: body.trim().to_owned(),
		media: state.media,
		attachments: state.attachments,
	})
}

/// Mutable state threaded through recursive MIME part parsing for one message.
struct ParseState<'a> {
	parts_seen:   usize,
	inline_seq:   usize,
	att_seq:      usize,
	media_prefix: &'a str,
	/// Lowercased Content-ID -> `(media_key, label, bytes)`.
	cid_map:      HashMap<String, (String, String, Arc<[u8]>)>,
	/// Insertion order of Content-IDs for deterministic output.
	cid_order:    Vec<String>,
	/// Lowercased Content-IDs referenced by rendered HTML.
	used_cids:    HashSet<String>,
	/// Inline media ready for `ImportedDoc::media`.
	media:        HashMap<String, Arc<[u8]>>,
	/// Non-inline attachments collected for `ImportedDoc::attachments`.
	attachments:  Vec<Attachment>,
}

/// Content fragments collected from a MIME entity or subtree.
#[derive(Default)]
struct PartContent {
	/// Plain-text body segments.
	plain:        Vec<String>,
	/// Raw HTML body segments (converted after all sibling `cid:` parts are
	/// known).
	html:         Vec<String>,
	/// Inline non-cid image markdown snippets.
	inline_imgs:  Vec<String>,
	/// Embedded `message/rfc822` rendered markdown sections.
	embedded:     Vec<String>,
	/// Whether any HTML segment in this subtree references `cid:`.
	html_has_cid: bool,
}

impl PartContent {
	/// Appends another subtree's content into `self`.
	fn extend_from(&mut self, other: Self) {
		self.plain.extend(other.plain);
		self.html.extend(other.html);
		self.inline_imgs.extend(other.inline_imgs);
		self.embedded.extend(other.embedded);
		self.html_has_cid |= other.html_has_cid;
	}

	/// Whether this subtree has non-empty plain text.
	fn has_plain(&self) -> bool {
		self.plain.iter().any(|s| !s.trim().is_empty())
	}

	/// Whether this subtree has non-empty HTML.
	fn has_html(&self) -> bool {
		self.html.iter().any(|s| !s.trim().is_empty())
	}
}

/// Renders collected body segments into final Markdown, resolving `cid:` links.
fn finalize_body(content: PartContent, state: &mut ParseState<'_>) -> String {
	let mut sections: Vec<String> = Vec::new();
	if content.has_html() && (!content.has_plain() || content.html_has_cid) {
		for html in content.html {
			let md = html_to_markdown(&html, state);
			if !md.trim().is_empty() {
				sections.push(md);
			}
		}
	} else if content.has_plain() {
		for plain in content.plain {
			let normalized = normalize_newlines(&plain);
			let trimmed = normalized.trim();
			if !trimmed.is_empty() {
				sections.push(trimmed.to_owned());
			}
		}
	} else {
		for html in content.html {
			let md = html_to_markdown(&html, state);
			if !md.trim().is_empty() {
				sections.push(md);
			}
		}
	}
	for img in content.inline_imgs {
		if !img.is_empty() {
			sections.push(img);
		}
	}
	for emb in content.embedded {
		if !emb.trim().is_empty() {
			sections.push(emb);
		}
	}
	sections.join("\n\n")
}

/// Recursively parses a MIME entity (headers + body).
fn parse_entity(
	headers: &[(String, Vec<u8>)],
	body: &[u8],
	default_mime: &str,
	depth: usize,
	state: &mut ParseState<'_>,
) -> PartContent {
	if depth >= MAX_MIME_DEPTH || state.parts_seen >= MAX_PARTS_PER_MESSAGE {
		return PartContent::default();
	}
	state.parts_seen += 1;

	let ct = header_raw(headers, "content-type").map_or_else(
		|| StructuredHeader { value: default_mime.to_owned(), params: HashMap::default() },
		parse_structured_header,
	);
	let mime = if ct.value.is_empty() {
		default_mime.to_owned()
	} else {
		ct.value.clone()
	};

	if stencil_filetype::mime::is_family(&mime, "multipart")
		&& let Some(boundary) = ct.params.get("boundary").filter(|b| !b.is_empty())
	{
		let child_default = if mime == stencil_filetype::mime::MULTIPART_DIGEST {
			stencil_filetype::mime::MESSAGE_RFC822
		} else {
			stencil_filetype::mime::TEXT_PLAIN
		};
		let parts = split_multipart(body, boundary.as_bytes());
		if mime == stencil_filetype::mime::MULTIPART_ALTERNATIVE {
			return parse_alternative(&parts, child_default, depth + 1, state);
		}
		let mut out = PartContent::default();
		for part_bytes in parts {
			if state.parts_seen >= MAX_PARTS_PER_MESSAGE {
				break;
			}
			let (p_head_end, p_body_start) = split_header_body_offsets(part_bytes);
			let p_headers = parse_headers(&part_bytes[..p_head_end]);
			let child =
				parse_entity(&p_headers, &part_bytes[p_body_start..], child_default, depth + 1, state);
			out.extend_from(child);
		}
		return out;
	}

	let cd = header_raw(headers, "content-disposition").map(parse_structured_header);
	let disp_type = cd.as_ref().map_or("", |d| d.value.as_str());
	let filename = extract_filename(cd.as_ref(), &ct);
	let content_id = header_raw(headers, "content-id").and_then(parse_content_id);
	let cte = header_raw(headers, "content-transfer-encoding")
		.map(|v| String::from_utf8_lossy(v).trim().to_ascii_lowercase());

	let decoded = decode_transfer_encoding(body, cte.as_deref());
	let decoded = if decoded.len() > MAX_PART_BYTES {
		decoded[..MAX_PART_BYTES].to_vec()
	} else {
		decoded
	};

	// Embedded forwarded RFC 822 message. One nested too deep to render falls
	// through to the attachments below.
	if mime == stencil_filetype::mime::MESSAGE_RFC822
		&& disp_type != "attachment"
		&& depth + 1 < MAX_MIME_DEPTH
		&& let Ok(inner) = parse_message(&decoded, Some(state.media_prefix), depth + 1)
	{
		let mut md = String::new();
		md.push_str("### Forwarded Message\n\n");
		write_header_table(&mut md, &inner);
		if !inner.body.is_empty() {
			md.push('\n');
			md.push_str(&inner.body);
		}
		for (k, v) in inner.media {
			if state.media.len() < MAX_MEDIA {
				state.media.insert(k, v);
			}
		}
		for att in inner.attachments {
			if state.attachments.len() < MAX_ATTACHMENTS {
				state.attachments.push(att);
			}
		}
		return PartContent { embedded: vec![md], ..PartContent::default() };
	}

	let is_image = stencil_filetype::mime::is_family(&mime, "image");
	let is_explicit_attachment = disp_type == "attachment";

	// Inline image with Content-ID (`cid:`).
	if is_image
		&& !is_explicit_attachment
		&& let Some(cid) = content_id
	{
		let cid_lower = cid.to_ascii_lowercase();
		let media_key = make_cid_media_key(state.media_prefix, &cid_lower);
		let label = filename.unwrap_or_else(|| cid.clone());
		if !state.cid_map.contains_key(&cid_lower) && state.cid_order.len() < MAX_MEDIA {
			state.cid_order.push(cid_lower.clone());
			state
				.cid_map
				.insert(cid_lower, (media_key, label, Arc::from(decoded)));
		}
		return PartContent::default();
	}

	// Inline image without Content-ID.
	if is_image && disp_type == "inline" {
		state.inline_seq += 1;
		let label = filename.unwrap_or_else(|| format!("image-{}", state.inline_seq));
		let media_key = format!("{}inline-{}", state.media_prefix, state.inline_seq);
		if state.media.len() < MAX_MEDIA {
			state.media.insert(media_key.clone(), Arc::from(decoded));
		}
		let snippet = format!("![{}]({})", escape_md_alt(&label), media_key);
		return PartContent { inline_imgs: vec![snippet], ..PartContent::default() };
	}

	// Body text parts (when not explicitly marked as an attachment).
	if !is_explicit_attachment
		&& (mime == stencil_filetype::mime::TEXT_PLAIN || mime == stencil_filetype::mime::TEXT_HTML)
	{
		let charset = ct.params.get("charset").map(String::as_str);
		let text = decode_charset(&decoded, charset, true);
		if mime == stencil_filetype::mime::TEXT_HTML {
			let has_cid = contains_ascii_case_insensitive(text.as_bytes(), b"cid:");
			return PartContent { html: vec![text], html_has_cid: has_cid, ..PartContent::default() };
		}
		return PartContent { plain: vec![text], ..PartContent::default() };
	}

	// Any other part (explicit attachment, named file, non-text payload):
	// collect as attachment.
	if is_explicit_attachment
		|| filename.is_some()
		|| !stencil_filetype::mime::is_family(&mime, "text")
	{
		if state.attachments.len() < MAX_ATTACHMENTS && !decoded.is_empty() {
			state.att_seq += 1;
			let name = filename
				.map(|f| sanitize_filename(&f))
				.filter(|f| !f.is_empty())
				.unwrap_or_else(|| default_attachment_name(state.att_seq, &mime));
			state
				.attachments
				.push(Attachment { name, mime: Some(mime), bytes: Arc::from(decoded) });
		}
		return PartContent::default();
	}

	// Other inline `text/*` subtypes (e.g. `text/enriched`, `text/calendar`).
	let charset = ct.params.get("charset").map(String::as_str);
	let text = decode_charset(&decoded, charset, true);
	PartContent { plain: vec![text], ..PartContent::default() }
}

/// Parses a `multipart/alternative` container, picking one best representation
/// rather than duplicating plain text and HTML.
fn parse_alternative(
	parts: &[&[u8]],
	child_default: &str,
	depth: usize,
	state: &mut ParseState<'_>,
) -> PartContent {
	let mut best_plain: Option<PartContent> = None;
	let mut best_html: Option<PartContent> = None;
	let mut extras = PartContent::default();

	for part_bytes in parts {
		if state.parts_seen >= MAX_PARTS_PER_MESSAGE {
			break;
		}
		let (p_head_end, p_body_start) = split_header_body_offsets(part_bytes);
		let p_headers = parse_headers(&part_bytes[..p_head_end]);
		let child =
			parse_entity(&p_headers, &part_bytes[p_body_start..], child_default, depth, state);
		if child.has_html() {
			best_html = Some(child);
		} else if child.has_plain() {
			best_plain = Some(child);
		} else {
			extras.extend_from(child);
		}
	}

	// Prefer HTML when plain text is absent/empty or when HTML embeds `cid:`
	// images.
	let mut chosen = match (best_plain, best_html) {
		(Some(_), Some(html)) if html.html_has_cid => html,
		(Some(plain), _) => plain,
		(None, Some(html)) => html,
		(None, None) => PartContent::default(),
	};
	chosen.extend_from(extras);
	chosen
}

/// Splits a MIME multipart body on `--boundary` lines (stopping at
/// `--boundary--`).
fn split_multipart<'a>(body: &'a [u8], boundary: &[u8]) -> Vec<&'a [u8]> {
	if boundary.is_empty() {
		return Vec::new();
	}
	let mut delim = Vec::with_capacity(boundary.len() + 2);
	delim.extend_from_slice(b"--");
	delim.extend_from_slice(boundary);

	let mut parts = Vec::new();
	let mut pos = 0;
	let mut part_start: Option<usize> = None;

	while pos <= body.len() {
		let line_start = pos;
		if pos == body.len() {
			break;
		}
		let (line, next) = next_line(body, pos);
		pos = next;

		if let Some(after) = line.strip_prefix(delim.as_slice()) {
			let trimmed_after = trim_ascii_wsp(after);
			let is_close = trimmed_after.starts_with(b"--");
			let is_delim = is_close || trimmed_after.is_empty();
			if is_delim {
				if let Some(start) = part_start {
					let end = strip_preceding_eol(body, start, line_start);
					parts.push(&body[start..end]);
					if parts.len() >= MAX_PARTS_PER_MESSAGE {
						part_start = None;
						break;
					}
				}
				if is_close {
					part_start = None;
					break;
				}
				part_start = Some(pos);
			}
		}
	}

	// Broken/missing closing boundary: keep trailing part gracefully.
	if let Some(start) = part_start
		&& start < body.len()
		&& parts.len() < MAX_PARTS_PER_MESSAGE
	{
		parts.push(&body[start..]);
	}
	parts
}

/// Removes the single CRLF or LF immediately preceding a MIME boundary line.
fn strip_preceding_eol(buf: &[u8], start: usize, line_start: usize) -> usize {
	if line_start >= start + 2 && &buf[line_start - 2..line_start] == b"\r\n" {
		line_start - 2
	} else if line_start > start && buf[line_start - 1] == b'\n' {
		line_start - 1
	} else {
		line_start
	}
}

// --------------------------------------------------------------- header
// parsing

/// Finds the end of the header block and start of the body in `bytes`.
fn split_header_body_offsets(bytes: &[u8]) -> (usize, usize) {
	let mut pos = 0;
	while pos < bytes.len() {
		let line_start = pos;
		let (line, next) = next_line(bytes, pos);
		if line.is_empty() {
			return (line_start, next);
		}
		pos = next;
	}
	(bytes.len(), bytes.len())
}

/// Parses RFC 5322 headers, unfolding continuation lines.
fn parse_headers(head: &[u8]) -> Vec<(String, Vec<u8>)> {
	let mut out: Vec<(String, Vec<u8>)> = Vec::new();
	let mut pos = 0;
	while pos < head.len() {
		let (line, next) = next_line(head, pos);
		pos = next;
		if line.is_empty() {
			break;
		}
		if matches!(line[0], b' ' | b'\t') {
			if let Some((_, val)) = out.last_mut() {
				val.push(b' ');
				val.extend_from_slice(trim_ascii_wsp_start(line));
			}
			continue;
		}
		if out.len() >= MAX_HEADERS {
			break;
		}
		let Some(colon) = line.iter().position(|&b| b == b':') else {
			continue;
		};
		let raw_name = &line[..colon];
		if raw_name.is_empty() || !raw_name.iter().all(|&b| is_header_name_byte(b)) {
			continue;
		}
		let name = std::str::from_utf8(raw_name)
			.unwrap_or("")
			.to_ascii_lowercase();
		let val = trim_ascii_wsp(&line[colon + 1..]).to_vec();
		out.push((name, val));
	}
	out
}

/// Returns the raw value of the first header matching lowercased `name`.
fn header_raw<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
	headers
		.iter()
		.find(|(k, _)| k == name)
		.map(|(_, v)| v.as_slice())
}

/// Returns the RFC 2047 decoded value of the first header matching `name`.
fn header_decoded(headers: &[(String, Vec<u8>)], name: &str) -> Option<String> {
	let raw = header_raw(headers, name)?;
	let decoded = decode_rfc2047(raw);
	let trimmed = decoded.trim();
	(!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Structured MIME header (`type/subtype; param=val; ...`).
struct StructuredHeader {
	value:  String,
	params: HashMap<String, String>,
}

/// Parses a structured MIME header such as `Content-Type` or
/// `Content-Disposition`, supporting quoted strings and RFC 2231 parameters.
fn parse_structured_header(raw: &[u8]) -> StructuredHeader {
	let text = String::from_utf8_lossy(raw);
	let segments = split_semicolon_unquoted(&text);
	let value = segments
		.first()
		.map_or_else(String::new, |s| s.trim().to_ascii_lowercase());
	let mut params: HashMap<String, String> = HashMap::default();
	let mut continuations: HashMap<String, Vec<(u32, bool, String)>> = HashMap::default();

	for seg in segments.iter().skip(1) {
		let seg = seg.trim();
		let Some((k, v)) = seg.split_once('=') else {
			continue;
		};
		let key = k.trim().to_ascii_lowercase();
		let val = unquote_param_value(v.trim());
		if let Some((base, rest)) = key.split_once('*') {
			if rest.is_empty() {
				// RFC 2231 single extended parameter `filename*=UTF-8''...`.
				params.insert(base.to_owned(), decode_rfc2231_value(&val));
			} else {
				let (idx_str, extended) = rest.strip_suffix('*').map_or((rest, false), |s| (s, true));
				if let Ok(idx) = idx_str.parse::<u32>() {
					continuations
						.entry(base.to_owned())
						.or_default()
						.push((idx, extended, val));
				}
			}
		} else {
			params.entry(key).or_insert(val);
		}
	}

	for (base, mut pieces) in continuations {
		pieces.sort_by_key(|(idx, ..)| *idx);
		let is_extended = pieces.first().is_some_and(|(_, ext, _)| *ext);
		let joined: String = pieces.into_iter().map(|(_, _, v)| v).collect();
		let decoded = if is_extended {
			decode_rfc2231_value(&joined)
		} else {
			joined
		};
		params.insert(base, decoded);
	}

	StructuredHeader { value, params }
}

/// Splits `s` on `;` outside double-quoted strings.
fn split_semicolon_unquoted(s: &str) -> Vec<&str> {
	let mut parts = Vec::new();
	let mut start = 0;
	let mut in_quotes = false;
	let mut escaped = false;
	for (i, b) in s.bytes().enumerate() {
		if escaped {
			escaped = false;
			continue;
		}
		if b == b'\\' && in_quotes {
			escaped = true;
		} else if b == b'"' {
			in_quotes = !in_quotes;
		} else if b == b';' && !in_quotes {
			parts.push(&s[start..i]);
			start = i + 1;
		}
	}
	parts.push(&s[start..]);
	parts
}

/// Strips surrounding quotes and unescapes `\"` / `\\` in a MIME parameter
/// value.
fn unquote_param_value(val: &str) -> String {
	let Some(inner) = val.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
		return val.to_owned();
	};
	let mut out = String::with_capacity(inner.len());
	let mut chars = inner.chars();
	while let Some(c) = chars.next() {
		if c == '\\'
			&& let Some(next) = chars.next()
		{
			out.push(next);
		} else {
			out.push(c);
		}
	}
	out
}

/// Decodes an RFC 2231 `charset'lang'percent-encoded` value.
fn decode_rfc2231_value(val: &str) -> String {
	let Some((charset, rest)) = val.split_once('\'') else {
		return val.to_owned();
	};
	let Some((_, encoded)) = rest.split_once('\'') else {
		return val.to_owned();
	};
	let bytes = percent_decode_bytes(encoded.as_bytes());
	let cs = (!charset.is_empty()).then_some(charset);
	decode_charset(&bytes, cs, false)
}

/// Decodes `%HH` percent escapes into raw bytes.
fn percent_decode_bytes(input: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(input.len());
	let mut i = 0;
	while i < input.len() {
		if input[i] == b'%'
			&& i + 2 < input.len()
			&& let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2]))
		{
			out.push((hi << 4) | lo);
			i += 3;
		} else {
			out.push(input[i]);
			i += 1;
		}
	}
	out
}

/// Extracts an attachment filename from `Content-Disposition` or
/// `Content-Type`.
fn extract_filename(cd: Option<&StructuredHeader>, ct: &StructuredHeader) -> Option<String> {
	let raw = cd
		.and_then(|d| d.params.get("filename"))
		.or_else(|| ct.params.get("name"))?;
	let decoded = decode_rfc2047(raw.as_bytes());
	let trimmed = decoded.trim();
	(!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Extracts a normalized `Content-ID` value (stripping angle brackets).
fn parse_content_id(raw: &[u8]) -> Option<String> {
	let s = String::from_utf8_lossy(raw);
	let s = s.trim();
	let s = s.strip_prefix('<').unwrap_or(s);
	let s = s.strip_suffix('>').unwrap_or(s).trim();
	(!s.is_empty()).then(|| s.to_owned())
}

// --------------------------------------------------------------- RFC 2047
// decoding

/// Decodes RFC 2047 encoded words (`=?charset?B|Q?text?=`) in a header value.
///
/// Adjacent encoded words separated only by linear whitespace have their
/// intervening whitespace discarded, and consecutive adjacent words sharing the
/// same charset have their raw decoded bytes concatenated before charset
/// decoding so split multi-byte sequences reassemble cleanly.
fn decode_rfc2047(input: &[u8]) -> String {
	let mut out = String::new();
	let mut pending_charset: Option<String> = None;
	let mut pending_bytes: Vec<u8> = Vec::new();
	let mut pos = 0;
	let mut last_was_encoded = false;

	let flush_pending = |out: &mut String, cs: &mut Option<String>, buf: &mut Vec<u8>| {
		if !buf.is_empty() {
			out.push_str(&decode_charset(buf, cs.as_deref(), false));
			buf.clear();
		}
		*cs = None;
	};

	while pos < input.len() {
		// Look ahead for `=?` possibly after linear whitespace.
		let ws_end = pos
			+ input[pos..]
				.iter()
				.take_while(|&&b| b == b' ' || b == b'\t')
				.count();
		if ws_end < input.len()
			&& input[ws_end..].starts_with(b"=?")
			&& let Some((charset, bytes, end)) = parse_encoded_word(&input[ws_end..])
		{
			if !last_was_encoded && ws_end > pos {
				flush_pending(&mut out, &mut pending_charset, &mut pending_bytes);
				out.push_str(&decode_charset(&input[pos..ws_end], None, false));
			}
			let cs_lower = charset.to_ascii_lowercase();
			if pending_charset.as_deref() == Some(cs_lower.as_str()) {
				pending_bytes.extend_from_slice(&bytes);
			} else {
				flush_pending(&mut out, &mut pending_charset, &mut pending_bytes);
				pending_charset = Some(cs_lower);
				pending_bytes = bytes;
			}
			pos = ws_end + end;
			last_was_encoded = true;
			continue;
		}

		// Plain text segment until the next potential `=?`.
		flush_pending(&mut out, &mut pending_charset, &mut pending_bytes);
		last_was_encoded = false;
		let next_eq = input[pos + 1..]
			.windows(2)
			.position(|w| w == b"=?")
			.map_or(input.len(), |rel| pos + 1 + rel);
		// Stop before whitespace that might precede the next encoded word.
		let mut plain_end = next_eq;
		if next_eq < input.len() {
			while plain_end > pos && matches!(input[plain_end - 1], b' ' | b'\t') {
				plain_end -= 1;
			}
			if plain_end == pos {
				// Leading whitespace didn't introduce a valid encoded word: emit it
				// now.
				plain_end = next_eq;
			}
		}
		out.push_str(&decode_charset(&input[pos..plain_end], None, false));
		pos = plain_end;
	}

	flush_pending(&mut out, &mut pending_charset, &mut pending_bytes);
	out
}

/// Parses one RFC 2047 encoded word starting at `input[0..]`
/// (`=?cs?enc?text?=`). Returns `(charset, decoded_bytes, bytes_consumed)`.
fn parse_encoded_word(input: &[u8]) -> Option<(String, Vec<u8>, usize)> {
	let rest = input.strip_prefix(b"=?")?;
	let q1 = rest.iter().position(|&b| b == b'?')?;
	if q1 == 0 {
		return None;
	}
	let raw_charset = std::str::from_utf8(&rest[..q1]).ok()?;
	// Strip RFC 2231 language tag (`UTF-8*en` -> `UTF-8`).
	let charset = raw_charset
		.split_once('*')
		.map_or(raw_charset, |(cs, _)| cs);
	if charset.is_empty() || charset.bytes().any(|b| b.is_ascii_whitespace()) {
		return None;
	}
	let after_q1 = &rest[q1 + 1..];
	if after_q1.len() < 4 || after_q1[1] != b'?' {
		return None;
	}
	let enc = after_q1[0].to_ascii_uppercase();
	if enc != b'B' && enc != b'Q' {
		return None;
	}
	let payload_start = &after_q1[2..];
	let end_rel = payload_start.windows(2).position(|w| w == b"?=")?;
	let payload = &payload_start[..end_rel];
	if payload.iter().any(u8::is_ascii_whitespace) {
		return None;
	}
	let decoded = if enc == b'B' {
		base64::decode_forgiving(payload).unwrap_or_else(|_| base64::decode_lenient(payload))
	} else {
		decode_q_word(payload)
	};
	// Total consumed: "=?" (2) + q1 + "?" (1) + enc (1) + "?" (1) + end_rel +
	// "?=" (2)
	let consumed = 2 + q1 + 1 + 1 + 1 + end_rel + 2;
	Some((charset.to_owned(), decoded, consumed))
}

/// Decodes RFC 2047 Q-encoding (`_` -> space, `=HH` -> byte).
fn decode_q_word(input: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(input.len());
	let mut i = 0;
	while i < input.len() {
		match input[i] {
			b'_' => {
				out.push(b' ');
				i += 1;
			},
			b'=' if i + 2 < input.len() => {
				if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
					out.push((hi << 4) | lo);
					i += 3;
				} else {
					out.push(b'=');
					i += 1;
				}
			},
			b => {
				out.push(b);
				i += 1;
			},
		}
	}
	out
}

// --------------------------------------------------------------- transfer &
// charset decoding

/// Decodes a MIME `Content-Transfer-Encoding` payload without panicking.
fn decode_transfer_encoding(body: &[u8], cte: Option<&str>) -> Vec<u8> {
	match cte.map(str::trim) {
		Some("base64") => {
			base64::decode_forgiving(body).unwrap_or_else(|_| base64::decode_lenient(body))
		},
		Some("quoted-printable") => decode_quoted_printable(body),
		_ => body.to_vec(),
	}
}

/// Decodes RFC 2045 §6.7 `quoted-printable` bytes safely.
fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
	let mut out = Vec::with_capacity(input.len());
	let mut i = 0;
	while i < input.len() {
		if input[i] == b'=' {
			// Check for soft line break: `=` + optional spaces/tabs + CRLF or LF.
			let mut j = i + 1;
			while j < input.len() && matches!(input[j], b' ' | b'\t') {
				j += 1;
			}
			if j < input.len() && input[j] == b'\r' && j + 1 < input.len() && input[j + 1] == b'\n' {
				i = j + 2;
				continue;
			}
			if j < input.len() && input[j] == b'\n' {
				i = j + 1;
				continue;
			}
			if i + 2 < input.len()
				&& let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2]))
			{
				out.push((hi << 4) | lo);
				i += 3;
				continue;
			}
		}
		out.push(input[i]);
		i += 1;
	}
	out
}

/// Decodes `bytes` according to `charset` (via `encoding_rs`), falling back to
/// UTF-8 then Windows-1252 when no known label is supplied.
fn decode_charset(bytes: &[u8], charset: Option<&str>, strip_bom: bool) -> String {
	if let Some(label) = charset {
		let label = label.trim().trim_matches('"');
		if let Some(enc) = Encoding::for_label(label.as_bytes()) {
			return if strip_bom {
				enc.decode(bytes).0.into_owned()
			} else {
				enc.decode_without_bom_handling(bytes).0.into_owned()
			};
		}
	}
	let slice = if strip_bom {
		strip_utf8_bom(bytes)
	} else {
		bytes
	};
	match std::str::from_utf8(slice) {
		Ok(s) => s.to_owned(),
		Err(_) => WINDOWS_1252
			.decode_without_bom_handling(slice)
			.0
			.into_owned(),
	}
}

// --------------------------------------------------------------- HTML to
// Markdown

/// Converts an email `text/html` body into clean Markdown, resolving `cid:`
/// and `data:` inline images into `state`.
fn html_to_markdown(html: &str, state: &mut ParseState<'_>) -> String {
	let mut conv = HtmlConv {
		out: String::with_capacity(html.len() / 2),
		state,
		skip_tag: None,
		pre_depth: 0,
		quote_depth: 0,
		list_stack: Vec::new(),
		link_stack: Vec::new(),
		depth: 0,
		pending_space: false,
	};
	conv.run(html);
	collapse_blank_lines(&conv.out)
}

/// Active list context while walking HTML.
enum ListKind {
	Unordered,
	Ordered(usize),
}

/// Pending `<a href="...">` capture.
struct OpenLink {
	href:      String,
	start_len: usize,
}

/// Streaming HTML-to-Markdown converter.
struct HtmlConv<'a, 'b> {
	out:           String,
	state:         &'a mut ParseState<'b>,
	skip_tag:      Option<String>,
	pre_depth:     usize,
	quote_depth:   usize,
	list_stack:    Vec<ListKind>,
	link_stack:    Vec<OpenLink>,
	depth:         usize,
	pending_space: bool,
}

impl HtmlConv<'_, '_> {
	/// Scans `html` token by token and writes Markdown to `self.out`.
	fn run(&mut self, html: &str) {
		let bytes = html.as_bytes();
		let mut i = 0;
		while i < bytes.len() {
			if bytes[i] == b'<' {
				// HTML comment `<!-- ... -->`.
				if html[i..].starts_with("<!--") {
					if let Some(end) = html[i + 4..].find("-->") {
						i = i + 4 + end + 3;
					} else {
						break;
					}
					continue;
				}
				// Find closing `>` respecting attribute quotes.
				if let Some(end) = find_tag_end(bytes, i + 1) {
					let inner = &html[i + 1..end];
					self.handle_tag(inner);
					i = end + 1;
					continue;
				}
				// Unclosed `<`: emit literally.
				self.push_text("<");
				i += 1;
			} else {
				let next = bytes[i..]
					.iter()
					.position(|&b| b == b'<')
					.map_or(bytes.len(), |rel| i + rel);
				if self.skip_tag.is_none() {
					let decoded = decode_html_entities(&html[i..next]);
					self.push_text(&decoded);
				}
				i = next;
			}
		}
	}

	/// Processes the interior of one `<...>` tag.
	fn handle_tag(&mut self, raw: &str) {
		let trimmed = raw.trim();
		if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
			return;
		}
		let is_closing = trimmed.starts_with('/');
		let body = trimmed.strip_prefix('/').unwrap_or(trimmed).trim_start();
		let self_closing = body.ends_with('/');
		let body = body.strip_suffix('/').unwrap_or(body);

		let name_end = body
			.bytes()
			.position(|b| b.is_ascii_whitespace() || b == b'/')
			.unwrap_or(body.len());
		let tag = body[..name_end].to_ascii_lowercase();
		if tag.is_empty() {
			return;
		}
		let attrs_str = &body[name_end..];

		// Inside `<script>` / `<style>` / `<head>` / etc.: skip until matching
		// close.
		if let Some(skip) = &self.skip_tag {
			if is_closing && skip == &tag {
				self.skip_tag = None;
			}
			return;
		}
		if !is_closing
			&& !self_closing
			&& matches!(
				tag.as_str(),
				"script" | "style" | "head" | "noscript" | "title" | "template" | "svg"
			) {
			self.skip_tag = Some(tag);
			return;
		}

		if is_closing {
			self.depth = self.depth.saturating_sub(1);
			self.close_tag(&tag);
		} else {
			if self.depth >= MAX_HTML_DEPTH {
				return;
			}
			if !self_closing && !is_void_html_tag(&tag) {
				self.depth += 1;
			}
			self.open_tag(&tag, attrs_str);
		}
	}

	/// Handles an opening (or self-closing) HTML tag.
	fn open_tag(&mut self, tag: &str, attrs_str: &str) {
		match tag {
			"h1" => self.start_heading(1),
			"h2" => self.start_heading(2),
			"h3" => self.start_heading(3),
			"h4" => self.start_heading(4),
			"h5" => self.start_heading(5),
			"h6" => self.start_heading(6),
			"p" | "div" | "section" | "article" | "header" | "footer" | "main" | "table" => {
				self.ensure_paragraph_break();
			},
			"tr" => self.ensure_line_break(),
			"td" | "th" => {
				if !self.out.is_empty() && !self.out.ends_with('\n') && !self.out.ends_with(' ') {
					self.out.push_str("  ");
				}
			},
			"br" => {
				self.pending_space = false;
				self.out.push_str("  \n");
				self.write_quote_prefix();
			},
			"hr" => {
				self.ensure_paragraph_break();
				self.out.push_str("---\n\n");
			},
			"strong" | "b" => {
				self.flush_space();
				self.out.push_str("**");
			},
			"em" | "i" => {
				self.flush_space();
				self.out.push('*');
			},
			"s" | "del" | "strike" => {
				self.flush_space();
				self.out.push_str("~~");
			},
			"code" if self.pre_depth == 0 => {
				self.flush_space();
				self.out.push('`');
			},
			"pre" => {
				self.ensure_paragraph_break();
				self.out.push_str("```\n");
				self.pre_depth += 1;
			},
			"blockquote" => {
				self.ensure_paragraph_break();
				self.quote_depth = (self.quote_depth + 1).min(8);
				self.write_quote_prefix();
			},
			"ul" => {
				if self.list_stack.is_empty() {
					self.ensure_paragraph_break();
				} else {
					self.ensure_line_break();
				}
				self.list_stack.push(ListKind::Unordered);
			},
			"ol" => {
				if self.list_stack.is_empty() {
					self.ensure_paragraph_break();
				} else {
					self.ensure_line_break();
				}
				self.list_stack.push(ListKind::Ordered(1));
			},
			"li" => {
				self.ensure_line_break();
				let indent = "  ".repeat(self.list_stack.len().saturating_sub(1));
				self.write_quote_prefix();
				self.out.push_str(&indent);
				match self.list_stack.last_mut() {
					Some(ListKind::Ordered(n)) => {
						let _ = write!(self.out, "{n}. ");
						*n += 1;
					},
					_ => self.out.push_str("- "),
				}
			},
			"a" => {
				let attrs = parse_html_attrs(attrs_str);
				if let Some(href) = attrs.get("href").filter(|h| !h.trim().is_empty()) {
					let href = decode_html_entities(href.trim());
					self.flush_space();
					let start_len = self.out.len();
					self.link_stack.push(OpenLink { href, start_len });
				}
			},
			"img" => {
				let attrs = parse_html_attrs(attrs_str);
				if let Some(src_raw) = attrs.get("src").map(|s| decode_html_entities(s.trim()))
					&& !src_raw.is_empty()
				{
					let alt = attrs
						.get("alt")
						.map_or_else(String::new, |a| decode_html_entities(a.trim()));
					if let Some(resolved) = self.resolve_img_src(&src_raw) {
						self.flush_space();
						let _ = write!(self.out, "![{}]({})", escape_md_alt(&alt), resolved);
					}
				}
			},
			_ => {},
		}
	}

	/// Handles a closing HTML tag.
	fn close_tag(&mut self, tag: &str) {
		match tag {
			"h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section" | "article"
			| "header" | "footer" | "main" | "table" => {
				self.ensure_paragraph_break();
			},
			"tr" | "li" => self.ensure_line_break(),
			"strong" | "b" => {
				self.pending_space = false;
				if self.out.ends_with("**") {
					self.out.truncate(self.out.len() - 2);
				} else {
					self.out.push_str("**");
				}
			},
			"em" | "i" => {
				self.pending_space = false;
				if self.out.ends_with('*') && !self.out.ends_with("**") {
					self.out.pop();
				} else {
					self.out.push('*');
				}
			},
			"s" | "del" | "strike" => {
				self.pending_space = false;
				if self.out.ends_with("~~") {
					self.out.truncate(self.out.len() - 2);
				} else {
					self.out.push_str("~~");
				}
			},
			"code" if self.pre_depth == 0 => {
				self.pending_space = false;
				if self.out.ends_with('`') {
					self.out.pop();
				} else {
					self.out.push('`');
				}
			},
			"pre" if self.pre_depth > 0 => {
				self.pre_depth -= 1;
				if !self.out.ends_with('\n') {
					self.out.push('\n');
				}
				self.out.push_str("```\n\n");
			},
			"blockquote" => {
				self.quote_depth = self.quote_depth.saturating_sub(1);
				self.ensure_paragraph_break();
			},
			"ul" | "ol" => {
				self.list_stack.pop();
				if self.list_stack.is_empty() {
					self.ensure_paragraph_break();
				} else {
					self.ensure_line_break();
				}
			},
			"a" => {
				if let Some(link) = self.link_stack.pop() {
					let label = if link.start_len <= self.out.len()
						&& self.out.is_char_boundary(link.start_len)
					{
						let text = self.out[link.start_len..].trim().to_owned();
						self.out.truncate(link.start_len);
						text
					} else {
						String::new()
					};
					if label.is_empty() || label == link.href {
						let _ = write!(self.out, "<{}>", link.href);
					} else {
						let _ = write!(self.out, "[{label}]({})", link.href);
					}
				}
			},
			_ => {},
		}
	}

	/// Resolves an `<img src="...">` attribute (`cid:`, `data:`, or external
	/// URL).
	fn resolve_img_src(&mut self, src: &str) -> Option<String> {
		// `cid:` inline image reference.
		if src
			.as_bytes()
			.get(..4)
			.is_some_and(|p| p.eq_ignore_ascii_case(b"cid:"))
		{
			let cid = src[4..]
				.trim()
				.trim_start_matches('<')
				.trim_end_matches('>');
			let cid_lower = cid.to_ascii_lowercase();
			if let Some((media_key, ..)) = self.state.cid_map.get(&cid_lower) {
				self.state.used_cids.insert(cid_lower);
				return Some(media_key.clone());
			}
			// Mark cid as referenced even if attachment appears later in the
			// message.
			self.state.used_cids.insert(cid_lower.clone());
			return Some(make_cid_media_key(self.state.media_prefix, &cid_lower));
		}
		// `data:image/...;base64,...` embedded image.
		if src
			.as_bytes()
			.get(..11)
			.is_some_and(|p| p.eq_ignore_ascii_case(b"data:image/"))
		{
			if let Some((meta, payload)) = src.split_once(',')
				&& meta.to_ascii_lowercase().contains(";base64")
				&& self.state.media.len() < MAX_MEDIA
			{
				let decoded = base64::decode_forgiving(payload.as_bytes())
					.unwrap_or_else(|_| base64::decode_lenient(payload.as_bytes()));
				if !decoded.is_empty() && decoded.len() <= MAX_PART_BYTES {
					self.state.inline_seq += 1;
					let key = format!("{}data-img-{}", self.state.media_prefix, self.state.inline_seq);
					self.state.media.insert(key.clone(), Arc::from(decoded));
					return Some(key);
				}
			}
			return None;
		}
		Some(src.to_owned())
	}

	/// Appends decoded text, collapsing whitespace outside `<pre>`.
	fn push_text(&mut self, text: &str) {
		if self.pre_depth > 0 {
			self.out.push_str(&normalize_newlines(text));
			return;
		}
		for ch in text.chars() {
			if ch.is_whitespace() {
				if !self.out.is_empty() && !self.out.ends_with(['\n', ' ']) {
					self.pending_space = true;
				}
			} else {
				self.flush_space();
				self.out.push(ch);
			}
		}
	}

	/// Emits a queued separating space if needed.
	fn flush_space(&mut self) {
		if self.pending_space {
			if !self.out.is_empty() && !self.out.ends_with(['\n', ' ']) {
				self.out.push(' ');
			}
			self.pending_space = false;
		}
	}

	/// Starts an ATX heading of `level` (1..=6).
	fn start_heading(&mut self, level: usize) {
		self.ensure_paragraph_break();
		self.write_quote_prefix();
		for _ in 0..level {
			self.out.push('#');
		}
		self.out.push(' ');
	}

	/// Ensures the output ends with a single newline.
	fn ensure_line_break(&mut self) {
		self.pending_space = false;
		if !self.out.is_empty() && !self.out.ends_with('\n') {
			self.out.push('\n');
		}
	}

	/// Ensures the output ends with a blank line (`\n\n`).
	fn ensure_paragraph_break(&mut self) {
		self.pending_space = false;
		if self.out.is_empty() {
			return;
		}
		if !self.out.ends_with('\n') {
			self.out.push_str("\n\n");
		} else if !self.out.ends_with("\n\n") {
			self.out.push('\n');
		}
	}

	/// Emits `> ` prefixes for active `<blockquote>` nesting.
	fn write_quote_prefix(&mut self) {
		for _ in 0..self.quote_depth {
			self.out.push_str("> ");
		}
	}
}

/// Finds the index of the closing `>` of an HTML tag starting at `start`,
/// skipping `>` inside single- or double-quoted attribute values.
const fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
	let mut quote: Option<u8> = None;
	let mut i = start;
	while i < bytes.len() {
		let b = bytes[i];
		if let Some(q) = quote {
			if b == q {
				quote = None;
			}
		} else if b == b'"' || b == b'\'' {
			quote = Some(b);
		} else if b == b'>' {
			return Some(i);
		}
		i += 1;
	}
	None
}

/// Whether `tag` is an HTML void element that never takes a closing tag.
fn is_void_html_tag(tag: &str) -> bool {
	matches!(
		tag,
		"area"
			| "base"
			| "br"
			| "col"
			| "embed"
			| "hr"
			| "img"
			| "input"
			| "link"
			| "meta"
			| "param"
			| "source"
			| "track"
			| "wbr"
	)
}

/// Parses `key="val"` / `key='val'` / `key=val` attributes from an HTML tag.
fn parse_html_attrs(s: &str) -> HashMap<String, String> {
	let mut attrs = HashMap::default();
	let bytes = s.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		// A name ends at a `/`, so one left here would never be passed.
		while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
			i += 1;
		}
		if i >= bytes.len() {
			break;
		}
		let name_start = i;
		while i < bytes.len()
			&& !bytes[i].is_ascii_whitespace()
			&& bytes[i] != b'='
			&& bytes[i] != b'/'
		{
			i += 1;
		}
		let name = s[name_start..i].to_ascii_lowercase();
		while i < bytes.len() && bytes[i].is_ascii_whitespace() {
			i += 1;
		}
		if i < bytes.len() && bytes[i] == b'=' {
			i += 1;
			while i < bytes.len() && bytes[i].is_ascii_whitespace() {
				i += 1;
			}
			if i >= bytes.len() {
				break;
			}
			let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
				let q = bytes[i];
				i += 1;
				let v_start = i;
				while i < bytes.len() && bytes[i] != q {
					i += 1;
				}
				let v = &s[v_start..i];
				if i < bytes.len() {
					i += 1;
				}
				v
			} else {
				let v_start = i;
				while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
					i += 1;
				}
				&s[v_start..i]
			};
			if !name.is_empty() {
				attrs.insert(name, val.to_owned());
			}
		} else if !name.is_empty() {
			attrs.insert(name, String::new());
		}
	}
	attrs
}

/// Decodes common HTML named and numeric character references.
fn decode_html_entities(input: &str) -> String {
	if !input.contains('&') {
		return input.to_owned();
	}
	let mut out = String::with_capacity(input.len());
	let bytes = input.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'&'
			&& let Some(semi_rel) = bytes[i + 1..bytes.len().min(i + 16)]
				.iter()
				.position(|&b| b == b';')
		{
			let entity = &input[i + 1..i + 1 + semi_rel];
			if let Some(decoded) = resolve_html_entity(entity) {
				out.push_str(&decoded);
				i = i + 2 + semi_rel;
				continue;
			}
		}
		let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
		out.push(ch);
		i += ch.len_utf8();
	}
	out
}

/// Resolves one HTML entity body (between `&` and `;`).
fn resolve_html_entity(entity: &str) -> Option<String> {
	if let Some(num) = entity.strip_prefix('#') {
		let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
			u32::from_str_radix(hex, 16).ok()?
		} else {
			num.parse::<u32>().ok()?
		};
		return char::from_u32(code).map(|c| c.to_string());
	}
	let s = match entity {
		"amp" => "&",
		"lt" => "<",
		"gt" => ">",
		"quot" => "\"",
		"apos" => "'",
		"nbsp" => " ",
		"mdash" => "—",
		"ndash" => "–",
		"hellip" => "…",
		"copy" => "©",
		"reg" => "®",
		"trade" => "™",
		"lsquo" => "‘",
		"rsquo" => "’",
		"ldquo" => "“",
		"rdquo" => "”",
		"bull" => "•",
		"middot" => "·",
		"laquo" => "«",
		"raquo" => "»",
		_ => return None,
	};
	Some(s.to_owned())
}

// --------------------------------------------------------------- Markdown
// helpers

/// Appends a Markdown table summarizing the message's key headers.
fn write_header_table(out: &mut String, msg: &ParsedMessage) {
	let rows: [(&str, Option<&str>); 5] = [
		("From", msg.from.as_deref()),
		("To", msg.to.as_deref()),
		("Cc", msg.cc.as_deref()),
		("Date", msg.date.as_deref()),
		("Subject", msg.subject.as_deref()),
	];
	let any = rows.iter().any(|(_, v)| v.is_some());
	if !any {
		return;
	}
	out.push_str("| Header | Value |\n| --- | --- |\n");
	for (label, value) in rows {
		if let Some(val) = value {
			let _ = writeln!(out, "| **{label}** | {} |", escape_table_cell(val));
		}
	}
}

/// Escapes `|` and line breaks for a Markdown table cell.
fn escape_table_cell(s: &str) -> String {
	let mut out = String::with_capacity(s.len());
	for ch in s.chars() {
		match ch {
			'|' => out.push_str("\\|"),
			'\r' | '\n' => out.push(' '),
			_ => out.push(ch),
		}
	}
	out
}

/// Escapes characters in a Markdown image alt text (`[` and `]`).
fn escape_md_alt(s: &str) -> String {
	let mut out = String::with_capacity(s.len());
	for ch in s.chars() {
		match ch {
			'[' | ']' => {
				out.push('\\');
				out.push(ch);
			},
			'\r' | '\n' => out.push(' '),
			_ => out.push(ch),
		}
	}
	out
}

/// Cleans a subject or sender line for use inside an ATX heading.
fn clean_heading_text(s: &str) -> String {
	s.replace(['\r', '\n'], " ").trim().to_owned()
}

/// Builds a Markdown-safe `ImportedDoc::media` key for a lowercased Content-ID.
fn make_cid_media_key(prefix: &str, cid_lower: &str) -> String {
	let mut key = String::with_capacity(prefix.len() + 4 + cid_lower.len());
	key.push_str(prefix);
	key.push_str("cid:");
	for ch in cid_lower.chars() {
		if ch.is_whitespace() || matches!(ch, '(' | ')' | '<' | '>') {
			key.push('_');
		} else {
			key.push(ch);
		}
	}
	key
}

/// Normalizes `\r\n` and bare `\r` to `\n`.
fn normalize_newlines(s: &str) -> String {
	if !s.contains('\r') {
		return s.to_owned();
	}
	s.replace("\r\n", "\n").replace('\r', "\n")
}

/// Collapses runs of 3+ consecutive newlines to `\n\n` and trims outer blank
/// space.
fn collapse_blank_lines(s: &str) -> String {
	let mut out = String::with_capacity(s.len());
	let mut newlines = 0usize;
	for ch in s.chars() {
		if ch == '\n' {
			newlines += 1;
			if newlines <= 2 {
				out.push('\n');
			}
		} else {
			newlines = 0;
			out.push(ch);
		}
	}
	out.trim().to_owned()
}

/// Strips directory components and control characters from an attachment name.
fn sanitize_filename(name: &str) -> String {
	let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
	base
		.chars()
		.filter(|&c| !c.is_control() && c != '\0')
		.collect()
}

/// Generates a fallback attachment filename with an extension guessed from
/// MIME.
fn default_attachment_name(seq: usize, mime: &str) -> String {
	let ext = FileType::from_mime(mime)
		.and_then(FileType::extension)
		.unwrap_or("bin");
	format!("attachment-{seq}.{ext}")
}

// --------------------------------------------------------------- byte helpers

/// Strips a leading UTF-8 BOM if present.
fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
	bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)
}

/// Returns `(line_without_eol, next_pos)` starting at `pos`.
fn next_line(bytes: &[u8], pos: usize) -> (&[u8], usize) {
	let rest = &bytes[pos..];
	if let Some(nl) = rest.iter().position(|&b| b == b'\n') {
		let line_end = if nl > 0 && rest[nl - 1] == b'\r' {
			nl - 1
		} else {
			nl
		};
		(&rest[..line_end], pos + nl + 1)
	} else {
		let line = rest.strip_suffix(b"\r").unwrap_or(rest);
		(line, bytes.len())
	}
}

/// Whether `b` is a valid RFC 5322 header field-name character (33..=126, not
/// `:`).
const fn is_header_name_byte(b: u8) -> bool {
	b >= 33 && b <= 126 && b != b':'
}

/// Whether `name` is a standard RFC 5322 email header name.
const fn is_recognized_mail_header(name: &[u8]) -> bool {
	name.eq_ignore_ascii_case(b"from")
		|| name.eq_ignore_ascii_case(b"subject")
		|| name.eq_ignore_ascii_case(b"date")
		|| name.eq_ignore_ascii_case(b"mime-version")
		|| name.eq_ignore_ascii_case(b"received")
		|| name.eq_ignore_ascii_case(b"to")
		|| name.eq_ignore_ascii_case(b"message-id")
		|| name.eq_ignore_ascii_case(b"return-path")
		|| name.eq_ignore_ascii_case(b"delivered-to")
		|| name.eq_ignore_ascii_case(b"content-type")
}

/// Trims leading and trailing ASCII spaces and tabs.
const fn trim_ascii_wsp(mut s: &[u8]) -> &[u8] {
	while let Some((&first, rest)) = s.split_first() {
		if matches!(first, b' ' | b'\t') {
			s = rest;
		} else {
			break;
		}
	}
	while let Some((&last, rest)) = s.split_last() {
		if matches!(last, b' ' | b'\t') {
			s = rest;
		} else {
			break;
		}
	}
	s
}

/// Trims leading ASCII spaces and tabs.
const fn trim_ascii_wsp_start(mut s: &[u8]) -> &[u8] {
	while let Some((&first, rest)) = s.split_first() {
		if matches!(first, b' ' | b'\t') {
			s = rest;
		} else {
			break;
		}
	}
	s
}

/// Returns the numeric value of an ASCII hex digit.
const fn hex_val(b: u8) -> Option<u8> {
	match b {
		b'0'..=b'9' => Some(b - b'0'),
		b'a'..=b'f' => Some(b - b'a' + 10),
		b'A'..=b'F' => Some(b - b'A' + 10),
		_ => None,
	}
}

/// Case-insensitive ASCII substring check.
fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
	if needle.is_empty() {
		return true;
	}
	haystack
		.windows(needle.len())
		.any(|w| w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
	use stencil_encoding::base64::{Engine as _, STANDARD};

	use super::*;

	#[test]
	fn eml_decodes_rfc2047_headers_and_header_block() {
		let raw = concat!(
			"From: =?UTF-8?B?QWxpY2UgVMO8cg==?= <alice@example.com>\r\n",
			"To: Bob <bob@example.com>\r\n",
			"Cc: Carol <carol@example.com>\r\n",
			"Date: Mon, 10 Dec 2026 10:00:00 +0000\r\n",
			"Subject: =?ISO-8859-1?Q?Caf=E9_au_lait?=\r\n",
			" =?UTF-8?B?IOKAlCBOb3Rlcw==?=\r\n",
			"\r\n",
			"Hello Bob,\r\n\r\nSee you soon.\r\n",
		);
		assert!(matches_eml(Path::new("msg.eml"), raw.as_bytes()));
		let doc = parse_eml(raw.as_bytes()).expect("eml parses");
		assert!(doc.markdown.contains("Alice Tür <alice@example.com>"));
		assert!(doc.markdown.contains("Bob <bob@example.com>"));
		assert!(doc.markdown.contains("Carol <carol@example.com>"));
		assert!(doc.markdown.contains("Mon, 10 Dec 2026 10:00:00 +0000"));
		assert!(doc.markdown.contains("Café au lait — Notes"));
		assert!(doc.markdown.contains("Hello Bob,"));
		assert!(doc.markdown.contains("See you soon."));
	}

	#[test]
	fn eml_handles_multipart_alternative_cleanly() {
		let raw = concat!(
			"From: sender@example.com\r\n",
			"Subject: Alt test\r\n",
			"MIME-Version: 1.0\r\n",
			"Content-Type: multipart/alternative; boundary=\"alt-bound\"\r\n",
			"\r\n",
			"--alt-bound\r\n",
			"Content-Type: text/plain; charset=utf-8\r\n",
			"\r\n",
			"Plain version body.\r\n",
			"--alt-bound\r\n",
			"Content-Type: text/html; charset=utf-8\r\n",
			"\r\n",
			"<p>HTML version body.</p>\r\n",
			"--alt-bound--\r\n",
		);
		let doc = parse_eml(raw.as_bytes()).expect("multipart/alternative parses");
		assert!(doc.markdown.contains("Plain version body."));
		assert!(!doc.markdown.contains("HTML version body."));
	}

	#[test]
	fn eml_handles_html_fallback_cid_inline_images_and_attachments() {
		let png_bytes = b"\x89PNG\r\n\x1a\nFAKEPNG";
		let png_b64 = STANDARD.encode(png_bytes);
		let pdf_bytes = b"%PDF-1.4\n%fake pdf attachment\n";
		let pdf_b64 = STANDARD.encode(pdf_bytes);
		let raw = format!(
			"From: alice@example.com\r\n\
			 Subject: Report with image\r\n\
			 MIME-Version: 1.0\r\n\
			 Content-Type: multipart/mixed; boundary=\"mix\"\r\n\
			 \r\n\
			 --mix\r\n\
			 Content-Type: text/html; charset=utf-8\r\n\
			 Content-Transfer-Encoding: quoted-printable\r\n\
			 \r\n\
			 <html><head><style>body {{ color: red; }}</style></head>\r\n\
			 <body><h1>Quarterly =3D Summary</h1>\r\n\
			 <p>See <strong>chart</strong>: <img src=\"cid:chart@example.com\" alt=\"Sales\"></p>\r\n\
			 <p>Link: <a href=\"https://example.com\">Example</a></p></body></html>\r\n\
			 --mix\r\n\
			 Content-Type: image/png; name=\"sales.png\"\r\n\
			 Content-ID: <chart@example.com>\r\n\
			 Content-Disposition: inline; filename=\"sales.png\"\r\n\
			 Content-Transfer-Encoding: base64\r\n\
			 \r\n\
			 {png_b64}\r\n\
			 --mix\r\n\
			 Content-Type: application/pdf; name=\"report.pdf\"\r\n\
			 Content-Disposition: attachment; filename=\"report.pdf\"\r\n\
			 Content-Transfer-Encoding: base64\r\n\
			 \r\n\
			 {pdf_b64}\r\n\
			 --mix--\r\n"
		);

		let doc = parse_eml(raw.as_bytes()).expect("multipart/mixed parses");
		assert!(doc.markdown.contains("# Quarterly = Summary"));
		assert!(doc.markdown.contains("**chart**"));
		assert!(doc.markdown.contains("![Sales](cid:chart@example.com)"));
		assert!(doc.markdown.contains("[Example](https://example.com)"));
		assert!(!doc.markdown.contains("color: red"));

		let img = doc
			.media
			.get("cid:chart@example.com")
			.expect("cid image stored in media");
		assert_eq!(img.as_ref(), png_bytes);

		assert_eq!(doc.attachments.len(), 1);
		assert_eq!(doc.attachments[0].name, "report.pdf");
		assert_eq!(doc.attachments[0].mime.as_deref(), Some("application/pdf"));
		assert_eq!(doc.attachments[0].bytes.as_ref(), pdf_bytes);
	}

	#[test]
	fn eml_decodes_non_utf8_charsets_and_transfer_encodings() {
		// Windows-1252 (0x80 = Euro sign, 0xE9 = é) via quoted-printable.
		let win1252 = concat!(
			"From: shop@example.com\r\n",
			"Subject: Receipt\r\n",
			"Content-Type: text/plain; charset=windows-1252\r\n",
			"Content-Transfer-Encoding: quoted-printable\r\n",
			"\r\n",
			"Total: =8042 for caf=E9=\r\n!\r\n",
		);
		let doc = parse_eml(win1252.as_bytes()).expect("win1252 parses");
		assert!(doc.markdown.contains("Total: €42 for café!"));

		// Shift_JIS ("こんにちは") via base64.
		let sjis_bytes: &[u8] = &[0x82, 0xb1, 0x82, 0xf1, 0x82, 0xc9, 0x82, 0xbf, 0x82, 0xcd];
		let sjis_b64 = STANDARD.encode(sjis_bytes);
		let sjis_mail = format!(
			"From: jp@example.jp\r\nSubject: Greeting\r\nContent-Type: text/plain; \
			 charset=Shift_JIS\r\nContent-Transfer-Encoding: base64\r\n\r\n{sjis_b64}\r\n"
		);
		let doc = parse_eml(sjis_mail.as_bytes()).expect("shift_jis parses");
		assert!(doc.markdown.contains("こんにちは"));

		// ISO-8859-1 raw 8-bit bytes ("naïve").
		let mut latin1 = Vec::new();
		latin1.extend_from_slice(
			b"From: fr@example.fr\r\nSubject: Latin1\r\nContent-Type: text/plain; charset=ISO-8859-1\r\n\r\nna\xefve\r\n",
		);
		let doc = parse_eml(&latin1).expect("iso-8859-1 parses");
		assert!(doc.markdown.contains("naïve"));
	}

	#[test]
	fn mbox_splits_messages_unescapes_from_builds_toc_and_collects_attachments() {
		let att_b64 = STANDARD.encode(b"col1,col2\n1,2\n");
		let raw = format!(
			"From alice@example.com Mon Dec 10 09:00:00 2026\nFrom: Alice \
			 <alice@example.com>\nSubject: First Message\nDate: Mon, 10 Dec 2026 09:00:00 \
			 +0000\n\nHello!\n>From the desk of Alice\n>>From nested quote\n\nFrom bob@example.com \
			 Mon Dec 10 10:00:00 2026\nFrom: Bob <bob@example.com>\nSubject: Second \
			 Message\nMIME-Version: 1.0\nContent-Type: multipart/mixed; \
			 boundary=\"b2\"\n\n--b2\nContent-Type: text/plain; charset=utf-8\n\nAttached is the \
			 data.\n--b2\nContent-Type: text/csv; name=\"data.csv\"\nContent-Disposition: \
			 attachment; filename=\"data.csv\"\nContent-Transfer-Encoding: \
			 base64\n\n{att_b64}\n--b2--\n"
		);

		assert!(matches_mbox(Path::new("inbox.mbox"), raw.as_bytes()));
		let doc = parse_mbox(raw.as_bytes()).expect("mbox parses");
		assert_eq!(doc.toc.len(), 2);
		assert_eq!(doc.toc[0].title, "1. First Message");
		assert_eq!(doc.toc[1].title, "2. Second Message");
		assert!(!doc.toc[0].anchor.is_empty());
		assert_ne!(doc.toc[0].anchor, doc.toc[1].anchor);
		// Verify `>From ` unescaping (mboxo & mboxrd).
		assert!(doc.markdown.contains("\nFrom the desk of Alice\n"));
		assert!(doc.markdown.contains("\n>From nested quote\n"));
		assert!(doc.markdown.contains("Attached is the data."));
		assert_eq!(doc.attachments.len(), 1);
		assert_eq!(doc.attachments[0].name, "data.csv");
		assert_eq!(doc.attachments[0].bytes.as_ref(), b"col1,col2\n1,2\n");
	}

	#[test]
	fn mail_rejects_corrupt_truncated_and_wrong_content_without_panicking() {
		// Wrong content / binary / empty.
		assert!(!matches_eml(Path::new("a.eml"), b""));
		assert!(!matches_eml(Path::new("a.eml"), b"plain text without headers\n"));
		assert!(!matches_eml(Path::new("a.eml"), b"From: a@b\0binary"));
		assert!(parse_eml(b"").is_err());
		assert!(parse_eml(b"not an email at all").is_err());
		assert!(parse_eml(b"\x00\x01\x02\x03").is_err());

		assert!(!matches_mbox(Path::new("a.mbox"), b""));
		assert!(!matches_mbox(Path::new("a.mbox"), b"From: header@not.mbox\n"));
		assert!(parse_mbox(b"").is_err());
		assert!(parse_mbox(b"From: not an mbox\n").is_err());
		assert!(parse_mbox(b"\x00\x01\x02").is_err());

		// Truncated multipart with broken boundary, bad base64, bad QP, unknown
		// charset, and malformed RFC 2047 must not panic.
		let messy = concat!(
			"From: =?UNKNOWN-CS?Q?broken_=ZZ_=?\r\n",
			"Subject: =?UTF-8?B?not!valid!base64?=\r\n",
			"Content-Type: multipart/mixed; boundary=\"broken\"\r\n",
			"\r\n",
			"--broken\r\n",
			"Content-Type: text/plain; charset=bogus-charset\r\n",
			"Content-Transfer-Encoding: quoted-printable\r\n",
			"\r\n",
			"Partial =ZZ text =\r\n",
			"--broken\r\n",
			"Content-Type: application/octet-stream; name=\"bad.bin\"\r\n",
			"Content-Transfer-Encoding: base64\r\n",
			"\r\n",
			"!!!not-base64-at-all",
		);
		let doc = parse_eml(messy.as_bytes()).expect("malformed body still parses safely");
		assert!(doc.markdown.contains("Partial =ZZ text"));
	}

	#[test]
	fn eml_skips_slashes_between_html_attributes() {
		let render = |html: &str| {
			let raw = format!("From: a@b\r\nContent-Type: text/html\r\n\r\n{html}");
			parse_eml(raw.as_bytes())
				.expect("html mail parses")
				.markdown
		};
		let md = render("<a/href=x>link</a>");
		assert!(md.contains("[link](x)"), "{md}");

		let md = render("<a title=\"t\"/ / href=\"https://example.com/a/b\" //>link</a>");
		assert!(md.contains("[link](https://example.com/a/b)"), "{md}");

		let md = render("<img/src=\"https://example.com/a.png\"/alt=\"Pic\">");
		assert!(md.contains("![Pic](https://example.com/a.png)"), "{md}");
	}

	#[test]
	fn mail_caps_deep_mime_nesting() {
		let mut msg =
			String::from("From: deep@example.com\r\nSubject: Deep\r\nMIME-Version: 1.0\r\n");
		for i in 0..48 {
			let _ = write!(msg, "Content-Type: multipart/mixed; boundary=\"b{i}\"\r\n\r\n--b{i}\r\n");
		}
		msg.push_str("Content-Type: text/plain\r\n\r\nToo deep\r\n");
		// Must terminate cleanly without stack overflow.
		let _ = parse_eml(msg.as_bytes()).expect("deep nesting terminates safely");
	}

	#[test]
	fn mail_caps_forwarded_message_nesting_and_keeps_the_rest_attached() {
		let forward = "Content-Type: message/rfc822\n\n";
		let raw = format!("{}Subject: Innermost\n\nHi\n", forward.repeat(4000));
		let doc = parse_eml(raw.as_bytes()).expect("deep forwards parse");
		assert_eq!(doc.markdown.matches("### Forwarded Message").count(), MAX_MIME_DEPTH - 1);
		let [rest] = doc.attachments.as_slice() else {
			panic!("one attachment holds the unrendered messages");
		};
		assert_eq!(rest.mime.as_deref(), Some("message/rfc822"));
		assert_eq!(rest.name, "attachment-1.eml");
		assert!(rest.bytes.ends_with(b"Subject: Innermost\n\nHi\n"));
	}

	#[test]
	fn mail_caps_forwards_nested_through_multiparts() {
		let mut raw = String::from("Subject: Outer\n");
		for i in 0..2000 {
			let _ = write!(
				raw,
				"Content-Type: multipart/mixed; boundary=\"b{i}\"\n\n--b{i}\nContent-Type: \
				 message/rfc822\n\n"
			);
		}
		raw.push_str("Subject: Innermost\n\nHi\n");
		let doc = parse_eml(raw.as_bytes()).expect("deep forwards parse");
		assert_eq!(doc.attachments.len(), 1);
	}

	#[test]
	fn eml_digest_renders_every_message_with_its_own_part_budget() {
		let mut raw = String::from("Subject: Digest\nContent-Type: multipart/digest; boundary=d\n\n");
		for i in 0..200 {
			let _ = write!(raw, "--d\n\nSubject: Post {i}\n\nBody {i}.\n");
		}
		raw.push_str("--d--\n");
		let doc = parse_eml(raw.as_bytes()).expect("digest parses");
		assert_eq!(doc.markdown.matches("### Forwarded Message").count(), 200);
		assert!(doc.markdown.contains("Body 199."));
	}
}
