use stencil_markdown::{Block, Math, Options};

use super::{DocxError, MAX_TABLE_COLS, MAX_TABLE_ROWS, parse, parse_with_limit};

/// The Word-written-like fixture the document scenarios open: deflated
/// parts, styles, numbering, a table, a picture and a hyperlink.
const REPORT: &[u8] = include_bytes!("../../../../app/tern/goldens/fixtures/files/report.docx");

/// The `WordprocessingML` namespaces a body needs.
const NS: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;

/// CRC-32 (IEEE), as ZIP checks it.
fn crc32(bytes: &[u8]) -> u32 {
	let mut crc = !0u32;
	for &byte in bytes {
		crc ^= u32::from(byte);
		for _ in 0..8 {
			crc = if crc & 1 == 1 {
				(crc >> 1) ^ 0xedb8_8320
			} else {
				crc >> 1
			};
		}
	}
	!crc
}

/// A ZIP archive of `files`, stored.
fn zip(files: &[(&str, &str)]) -> Vec<u8> {
	let mut out = Vec::new();
	let mut central = Vec::new();
	for (name, data) in files {
		let offset = u32::try_from(out.len()).unwrap();
		let (crc, len) = (crc32(data.as_bytes()), u32::try_from(data.len()).unwrap());
		let name_len = u16::try_from(name.len()).unwrap();
		let mut head = Vec::new();
		head.extend(0x0403_4b50u32.to_le_bytes());
		head.extend([20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
		head.extend(crc.to_le_bytes());
		head.extend(len.to_le_bytes());
		head.extend(len.to_le_bytes());
		head.extend(name_len.to_le_bytes());
		head.extend([0, 0]);
		out.extend(&head);
		out.extend(name.as_bytes());
		out.extend(data.as_bytes());
		central.extend(0x0201_4b50u32.to_le_bytes());
		central.extend([20, 0]);
		central.extend(&head[4..28]);
		central.extend([0; 12]);
		central.extend(offset.to_le_bytes());
		central.extend(name.as_bytes());
	}
	let (start, size) = (u32::try_from(out.len()).unwrap(), u32::try_from(central.len()).unwrap());
	let count = u16::try_from(files.len()).unwrap();
	out.extend(central);
	out.extend(0x0605_4b50u32.to_le_bytes());
	out.extend([0, 0, 0, 0]);
	out.extend(count.to_le_bytes());
	out.extend(count.to_le_bytes());
	out.extend(size.to_le_bytes());
	out.extend(start.to_le_bytes());
	out.extend([0, 0]);
	out
}

/// A Word package with `body` and any additional parts.
fn package(body: &str, extra: &[(&str, &str)]) -> Vec<u8> {
	let document = format!("<w:document {NS}><w:body>{body}</w:body></w:document>");
	let mut files = vec![("word/document.xml", document.as_str())];
	files.extend_from_slice(extra);
	zip(&files)
}

fn markdown(body: &str, extra: &[(&str, &str)]) -> String {
	parse(&package(body, extra))
		.expect("the document reads")
		.markdown
}

#[test]
fn the_report_reads_as_markdown_with_its_picture() {
	let docx = parse(REPORT).expect("the report reads");
	assert_eq!(
		docx.markdown,
		"# Quarterly Report\n\nPrepared for the planning review, *Q3 2026*\n\n# Summary\n\n\
		 Revenue grew **18%** over the quarter, ahead of the ~~12%~~ plan. Details live in the \
		 [planning wiki](https://wiki.example.com/planning).\n\n## Highlights\n\n\
		 - Two new regions launched\n  - EMEA in July\n  - APAC in September\n\
		 - Churn fell to ***2.1%***\n\n## Next steps\n\n1. Hire two support engineers\n\
		 2. Ship the billing migration\n3. Review pricing in November\n\n## Results by region\n\n\
		 | **Region** | **Revenue** | **Growth** |\n| --- | --- | --- |\n| Americas | \\$4.2M | +15% |\n\
		 | EMEA | \\$2.8M | +22% |\n| APAC | \\$1.1M | +31% |\n\n\
		 ![Revenue by quarter](<word/media/image1.png>)\n\n\
		 > Growth this quarter came from every region at once.\n"
	);
	let picture = docx
		.media
		.get("word/media/image1.png")
		.expect("the picture");
	assert!(picture.starts_with(b"\x89PNG\r\n\x1a\n"));
	// What the renderer makes of it: the structure Word showed.
	let doc =
		stencil_markdown::parse(&docx.markdown, &Options { math: Math::Off, ..Options::default() });
	let kinds: Vec<&str> = doc
		.blocks
		.iter()
		.map(|block| match block {
			Block::Heading { .. } => "heading",
			Block::List { .. } => "list",
			Block::Table { .. } => "table",
			Block::Quote(_) => "quote",
			Block::Paragraph(_) => "paragraph",
			_ => "other",
		})
		.collect();
	assert_eq!(kinds, [
		"heading",
		"paragraph",
		"heading",
		"paragraph",
		"heading",
		"list",
		"heading",
		"list",
		"heading",
		"table",
		"paragraph",
		"quote",
	]);
}

#[test]
fn text_that_looks_like_markdown_stays_text() {
	let p = |text: &str| format!(r#"<w:p><w:r><w:t xml:space="preserve">{text}</w:t></w:r></w:p>"#);
	let body = [p("# not a heading"), p("1. not a list"), p("*stars* and _under_ [x](y) &lt;b&gt;")]
		.concat();
	let md = markdown(&body, &[]);
	let doc = stencil_markdown::parse(&md, &Options { math: Math::Off, ..Options::default() });
	assert_eq!(doc.blocks.len(), 3);
	assert!(doc.blocks.iter().all(|b| matches!(b, Block::Paragraph(_))), "{md}");
	assert_eq!(
		md,
		"\\# not a heading\n\n1\\. not a list\n\n\\*stars\\* and \\_under\\_ \\[x\\](y) \\<b\\>\n"
	);
}

#[test]
fn emphasis_changes_only_where_the_formatting_does() {
	let body = format!(
		"<w:p>{}{}{}{}</w:p>",
		r#"<w:r><w:rPr><w:b/></w:rPr><w:t xml:space="preserve">bold </w:t></w:r>"#,
		r"<w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>both</w:t></w:r>",
		r#"<w:r><w:rPr><w:b w:val="0"/></w:rPr><w:t xml:space="preserve"> plain</w:t></w:r>"#,
		r"<w:r><w:rPr><w:vanish/></w:rPr><w:t>hidden</w:t></w:r>",
	);
	assert_eq!(markdown(&body, &[]), "**bold *both*** plain\n");
}

#[test]
fn deletions_fields_and_breaks() {
	let body = concat!(
		"<w:p>",
		r#"<w:del><w:r><w:delText>gone</w:delText></w:r></w:del>"#,
		r#"<w:ins><w:r><w:t xml:space="preserve">added </w:t></w:r></w:ins>"#,
		r#"<w:r><w:fldChar w:fldCharType="begin"/></w:r>"#,
		r#"<w:r><w:instrText xml:space="preserve"> HYPERLINK "https://example.com/a b" </w:instrText></w:r>"#,
		r#"<w:r><w:fldChar w:fldCharType="separate"/></w:r>"#,
		r#"<w:r><w:t>site</w:t></w:r>"#,
		r#"<w:r><w:fldChar w:fldCharType="end"/></w:r>"#,
		r#"<w:r><w:br/><w:t>- next line</w:t></w:r>"#,
		"</w:p>",
	);
	assert_eq!(markdown(body, &[]), "added [site](https://example.com/a%20b)\\\n\\- next line\n");
}

#[test]
fn merged_cells_keep_their_columns() {
	let tc = |props: &str, text: &str| {
		format!("<w:tc><w:tcPr>{props}</w:tcPr><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:tc>")
	};
	let body = format!(
		"<w:tbl><w:tr>{}{}</w:tr><w:tr>{}{}{}</w:tr><w:tr>{}{}{}</w:tr></w:tbl>",
		tc(r#"<w:gridSpan w:val="2"/>"#, "Name"),
		tc("", "Note | pipe"),
		tc(r#"<w:vMerge w:val="restart"/>"#, "A"),
		tc("", "1"),
		tc("", "x"),
		tc("<w:vMerge/>", "ignored"),
		tc("", "2"),
		tc("", "y"),
	);
	assert_eq!(
		markdown(&body, &[]),
		"| Name |  | Note \\| pipe |\n| --- | --- | --- |\n| A | 1 | x |\n|  | 2 | y |\n"
	);
}

#[test]
fn table_column_limit_counts_merged_columns() {
	let body = |span| {
		format!(
			r#"<w:tbl><w:tr><w:tc><w:tcPr><w:gridSpan w:val="{span}"/></w:tcPr></w:tc><w:tc><w:p><w:r><w:t>Last column</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#,
		)
	};
	let md = markdown(&body(MAX_TABLE_COLS - 1), &[]);
	assert!(md.lines().next().unwrap().ends_with(" Last column |"));
	assert_eq!(md.lines().nth(1).unwrap().matches(" --- |").count(), MAX_TABLE_COLS);
	assert!(matches!(parse(&package(&body(MAX_TABLE_COLS), &[])), Err(DocxError::TableTooLarge)));
}

#[test]
fn table_row_limit_counts_rows_inside_controls() {
	let body = |rows| {
		let row = "<w:tr><w:tc><w:p><w:r><w:t>Value</w:t></w:r></w:p></w:tc></w:tr>";
		format!("<w:tbl><w:sdt><w:sdtContent>{}</w:sdtContent></w:sdt></w:tbl>", row.repeat(rows))
	};
	let md = markdown(&body(MAX_TABLE_ROWS), &[]);
	assert_eq!(md.lines().filter(|line| *line == "| Value |").count(), MAX_TABLE_ROWS);
	assert!(matches!(
		parse(&package(&body(MAX_TABLE_ROWS + 1), &[])),
		Err(DocxError::TableTooLarge)
	));
}

#[test]
fn markdown_budget_is_shared_across_blocks_and_counts_padding() {
	let paragraph = "<w:p><w:r><w:t>Été | notes</w:t></w:r></w:p>";
	let table =
		format!("<w:tbl><w:tr><w:tc>{paragraph}</w:tc><w:tc/></w:tr><w:tr><w:tc/></w:tr></w:tbl>");
	let bytes = package(&format!("{paragraph}{table}{table}"), &[]);
	let section = "| Été \\| notes |  |\n| --- | --- |\n|  |  |";
	let expected = format!("Été \\| notes\n\n{section}\n\n{section}\n");
	assert_eq!(parse_with_limit(&bytes, expected.len()).unwrap().markdown, expected);
	for limit in [1, expected.len() - 3, expected.len() - 1] {
		assert!(matches!(parse_with_limit(&bytes, limit), Err(DocxError::OutputTooLarge)));
	}
}

#[test]
fn numbering_continues_across_an_interruption_and_styles_fall_back_to_ids() {
	let numbering = concat!(
		r#"<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">"#,
		r#"<w:abstractNum w:abstractNumId="7"><w:lvl w:ilvl="0"><w:start w:val="3"/>"#,
		r#"<w:numFmt w:val="lowerLetter"/></w:lvl></w:abstractNum>"#,
		r#"<w:num w:numId="4"><w:abstractNumId w:val="7"/></w:num></w:numbering>"#,
	);
	let item = |text: &str| {
		format!(
			r#"<w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="4"/></w:numPr></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"#
		)
	};
	let body = [
		item("first"),
		item("second"),
		String::from(
			r#"<w:p><w:pPr><w:pStyle w:val="Heading3"/></w:pPr><w:r><w:t>Aside</w:t></w:r></w:p>"#,
		),
		item("third"),
	]
	.concat();
	let rels = concat!(
		r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
		r#"<Relationship Id="n" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>"#,
		"</Relationships>",
	);
	assert_eq!(
		markdown(
			&body,
			&[("word/numbering.xml", numbering), ("word/_rels/document.xml.rels", rels),]
		),
		"3. first\n4. second\n\n### Aside\n\n5. third\n"
	);
}

fn folded_paragraph_inlines(md: &str) -> Vec<stencil_markdown::Inline<'static>> {
	use stencil_markdown::{Block, Inline, Options, markup};

	let doc = stencil_markdown::parse(md, &Options::default());
	let Some(Block::Paragraph(nodes)) = doc.blocks.first() else {
		panic!("expected a single paragraph for {md:?}, got {:?}", doc.blocks);
	};
	let folded = markup::fold(nodes).unwrap_or_else(|| nodes.clone());
	fn own(node: Inline<'_>) -> Inline<'static> {
		match node {
			Inline::Text(t) => Inline::Text(t.into_owned().into()),
			Inline::Html(t) => Inline::Html(t.into_owned().into()),
			Inline::Strong(c) => Inline::Strong(c.into_iter().map(own).collect()),
			Inline::Em(c) => Inline::Em(c.into_iter().map(own).collect()),
			Inline::Del(c) => Inline::Del(c.into_iter().map(own).collect()),
			Inline::Link { content, href, title, internal } => Inline::Link {
				content: content.into_iter().map(own).collect(),
				href: href.into_owned().into(),
				title: title.map(|t| t.into_owned().into()),
				internal,
			},
			other => panic!("unexpected inline node: {other:?}"),
		}
	}
	folded.into_iter().map(own).collect()
}

#[test]
fn ruby_annotations_preserve_base_text_and_formatting() {
	use stencil_markdown::Inline;

	let styles = concat!(
		r#"<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">"#,
		r#"<w:style w:type="character" w:styleId="Emph"><w:rPr><w:i/></w:rPr></w:style>"#,
		"</w:styles>",
	);
	let body = concat!(
		"<w:p>",
		"<w:r><w:t>日本語の</w:t></w:r>",
		"<w:r><w:rPr><w:b/></w:rPr><w:ruby><w:rubyPr/>",
		"<w:rt><w:r><w:t>かんじ</w:t></w:r></w:rt>",
		"<w:rubyBase><w:r><w:t>漢字</w:t></w:r></w:rubyBase>",
		"</w:ruby></w:r>",
		"<w:r><w:t>と</w:t></w:r>",
		// Run-level `<w:ruby>` where the outer run is bold and the inner
		// `<w:rubyBase>` run adds an italic character style (`rStyle`): both
		// must merge rather than overwriting the inherited bold.
		"<w:r><w:rPr><w:b/></w:rPr><w:ruby><w:rubyPr/>",
		"<w:rt><w:r><w:t>pīnyīn</w:t></w:r></w:rt>",
		r#"<w:rubyBase><w:r><w:rPr><w:rStyle w:val="Emph"/></w:rPr><w:t>拼音</w:t></w:r></w:rubyBase>"#,
		"</w:ruby></w:r>",
		"</w:p>",
	);
	let md = markdown(body, &[("word/styles.xml", styles)]);
	assert_eq!(
		folded_paragraph_inlines(&md),
		vec![
			Inline::Text("日本語の".into()),
			Inline::Strong(vec![Inline::Text("漢字".into())]),
			Inline::Text("と".into()),
			Inline::Em(vec![Inline::Strong(vec![Inline::Text("拼音".into())])]),
		],
		"markdown was: {md:?}"
	);
}

#[test]
fn cjk_punctuation_emphasis_renders_without_stray_delimiters() {
	use stencil_markdown::Inline;

	let cases = [
		(
			concat!(
				"<w:p>",
				"<w:r><w:t>请参见</w:t></w:r>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>《用户协议》</w:t></w:r>",
				"<w:r><w:t>并确认</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Text("请参见".into()),
				Inline::Strong(vec![Inline::Text("《用户协议》".into())]),
				Inline::Text("并确认".into()),
			],
		),
		(
			concat!(
				"<w:p>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>注意：</w:t></w:r>",
				"<w:r><w:t>请先保存</w:t></w:r>",
				"</w:p>",
			),
			vec![Inline::Strong(vec![Inline::Text("注意：".into())]), Inline::Text("请先保存".into())],
		),
		(
			concat!(
				"<w:p>",
				"<w:r><w:t>请阅读</w:t></w:r>",
				"<w:r><w:rPr><w:i/></w:rPr><w:t>「注意事项」</w:t></w:r>",
				"<w:r><w:t>后再操作</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Text("请阅读".into()),
				Inline::Em(vec![Inline::Text("「注意事项」".into())]),
				Inline::Text("后再操作".into()),
			],
		),
		(
			concat!(
				"<w:p>",
				"<w:r><w:t>中</w:t></w:r>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>a</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>《b</w:t></w:r>",
				"<w:r><w:t>文</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Text("中".into()),
				Inline::Strong(vec![
					Inline::Text("a".into()),
					Inline::Em(vec![Inline::Text("《b".into())]),
				]),
				Inline::Text("文".into()),
			],
		),
		(
			concat!(
				"<w:p>",
				"<w:r><w:t>中</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>b》</w:t></w:r>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>a</w:t></w:r>",
				"<w:r><w:t>文</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Text("中".into()),
				Inline::Strong(vec![
					Inline::Em(vec![Inline::Text("b》".into())]),
					Inline::Text("a".into()),
				]),
				Inline::Text("文".into()),
			],
		),
		// Outer italic with inner HTML bold followed by word text and another
		// bold+italic span.
		(
			concat!(
				"<w:p>",
				"<w:r><w:rPr><w:i/></w:rPr><w:t>a</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>《b</w:t></w:r>",
				"<w:r><w:t>c</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>《d</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Em(vec![
					Inline::Text("a".into()),
					Inline::Strong(vec![Inline::Text("《b".into())]),
				]),
				Inline::Text("c".into()),
				Inline::Strong(vec![Inline::Em(vec![Inline::Text("《d".into())])]),
			],
		),
		// Inner strike closing right before outer bold next to word text.
		(
			concat!(
				"<w:p>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>a</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:strike/></w:rPr><w:t>b</w:t></w:r>",
				"<w:r><w:t>c</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Strong(vec![
					Inline::Text("a".into()),
					Inline::Del(vec![Inline::Text("b".into())]),
				]),
				Inline::Text("c".into()),
			],
		),
		// Bold ending in CJK punctuation followed directly by strikethrough keeps
		// ** and autolink.
		(
			concat!(
				"<w:p>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>https://example.org 注意：</w:t></w:r>",
				"<w:r><w:rPr><w:strike/></w:rPr><w:t>删</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Strong(vec![
					Inline::Link {
						content:  vec![Inline::Text("https://example.org".into())],
						href:     "https://example.org".into(),
						title:    None,
						internal: false,
					},
					Inline::Text(" 注意：".into()),
				]),
				Inline::Del(vec![Inline::Text("删".into())]),
			],
		),
		// Inner italic falling back to HTML due to closing ~~ propagates to outer
		// bold.
		(
			concat!(
				"<w:p>",
				"<w:r><w:t>中</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>a</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:i/><w:strike/></w:rPr><w:t>b</w:t></w:r>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>c</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Text("中".into()),
				Inline::Strong(vec![
					Inline::Em(vec![
						Inline::Text("a".into()),
						Inline::Del(vec![Inline::Text("b".into())]),
					]),
					Inline::Text("c".into()),
				]),
			],
		),
		// Preceding ~~ closing right before inner italic punctuation keeps outer
		// ** and autolink.
		(
			concat!(
				"<w:p>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>https://example.org a</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:strike/></w:rPr><w:t>b</w:t></w:r>",
				"<w:r><w:rPr><w:b/><w:i/></w:rPr><w:t>《c</w:t></w:r>",
				"<w:r><w:t>d</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Strong(vec![
					Inline::Link {
						content:  vec![Inline::Text("https://example.org".into())],
						href:     "https://example.org".into(),
						title:    None,
						internal: false,
					},
					Inline::Text(" a".into()),
					Inline::Del(vec![Inline::Text("b".into())]),
					Inline::Em(vec![Inline::Text("《c".into())]),
				]),
				Inline::Text("d".into()),
			],
		),
	];

	for (body, expected) in cases {
		let md = markdown(body, &[]);
		assert_eq!(folded_paragraph_inlines(&md), expected, "markdown was: {md:?}");
	}

	// Adjacent bold/italic boundaries and bold ending with an escaped `*`.
	for (xml, expected) in [
		(
			concat!(
				"<w:p>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>甲</w:t></w:r>",
				"<w:r><w:rPr><w:i/></w:rPr><w:t>《B》</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Strong(vec![Inline::Text("甲".into())]),
				Inline::Em(vec![Inline::Text("《B》".into())]),
			],
		),
		(
			concat!(
				"<w:p>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>《A》</w:t></w:r>",
				"<w:r><w:rPr><w:i/></w:rPr><w:t>乙</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Strong(vec![Inline::Text("《A》".into())]),
				Inline::Em(vec![Inline::Text("乙".into())]),
			],
		),
		(
			concat!(
				"<w:p>",
				"<w:r><w:t>中</w:t></w:r>",
				"<w:r><w:rPr><w:b/></w:rPr><w:t>foo*</w:t></w:r>",
				"<w:r><w:t>文</w:t></w:r>",
				"</w:p>",
			),
			vec![
				Inline::Text("中".into()),
				Inline::Strong(vec![Inline::Text("foo".into()), Inline::Text("*".into())]),
				Inline::Text("文".into()),
			],
		),
	] {
		let md = markdown(xml, &[]);
		assert_eq!(folded_paragraph_inlines(&md), expected, "markdown was: {md:?}");
	}
	// Non-punctuation CJK emphasis stays idiomatic Markdown.
	let plain = concat!(
		"<w:p>",
		"<w:r><w:t>这是</w:t></w:r>",
		"<w:r><w:rPr><w:b/></w:rPr><w:t>重点</w:t></w:r>",
		"<w:r><w:t>内容</w:t></w:r>",
		"</w:p>",
	);
	assert_eq!(markdown(plain, &[]), "这是**重点**内容\n");
}

#[test]
fn what_is_no_word_document_says_so() {
	assert!(matches!(parse(b"plain text"), Err(DocxError::Package(_))));
	let other = zip(&[("readme.txt", "hello")]);
	assert!(matches!(parse(&other), Err(DocxError::NoDocument)));
	let broken = zip(&[("word/document.xml", "<w:document><w:body></w:document>")]);
	assert!(matches!(parse(&broken), Err(DocxError::Xml(_))));
}
