//! Pure-Rust PDF engine modeled on PDF.js.
//!
//! Provides a complete PDF parsing, decryption, content-stream interpretation,
//! text extraction, annotation, outline, XMP metadata, and SVG export stack
//! built on Stencil's shared geometry, path, color, image, and XML primitives.

pub mod agl;
pub mod annotation;
pub mod cmap;
pub mod color;
pub mod content;
pub mod crypto;
pub mod document;
pub mod encoding;
pub mod error;
pub mod filter;
pub mod font;
pub mod function;
pub mod image;
pub mod lexer;
pub mod metadata;
pub mod object;
pub mod ops;
pub mod outline;
pub mod parser;
pub mod shading;
pub mod svg_export;
pub mod text;
pub mod type1;
pub mod xref;

pub use annotation::{Annotation, AnnotationAction, AnnotationType};
pub use color::ColorSpace;
pub use crypto::Permissions;
pub use document::{
	DocumentOptions, PageLayout, PageMode, PageViewport, PdfDocument, PdfInfo, PdfPage,
	ViewportParams, get_document, probe,
};
pub use error::{PdfError, Result};
pub use function::PdfFunction;
pub use metadata::PdfMetadata;
pub use ops::{
	FallbackFamily, FallbackFont, Op, OperatorList, Ops, PdfBlendMode, PdfImage, PdfPaint,
	PositionedGlyph, RenderingIntent, SoftMask, TextRenderingMode, TilingPattern,
};
pub use outline::{Destination, DestinationFit, OutlineItem};
pub use shading::{Shading, ShadingKind, ShadingVertex};
pub use text::{TextChar, TextContent, TextDir, TextItem, TextMatch};

#[cfg(test)]
mod tests {
	use std::io::Write as _;

	use flate2::{Compression, write::ZlibEncoder};

	use super::*;

	struct PdfBuilder {
		buf:     Vec<u8>,
		offsets: Vec<usize>,
	}

	impl PdfBuilder {
		fn new() -> Self {
			let mut buf = Vec::new();
			buf.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");
			Self { buf, offsets: Vec::new() }
		}

		fn add_object(&mut self, body: &[u8]) -> u32 {
			let id = (self.offsets.len() + 1) as u32;
			self.offsets.push(self.buf.len());
			let header = format!("{id} 0 obj\n");
			self.buf.extend_from_slice(header.as_bytes());
			self.buf.extend_from_slice(body);
			self.buf.extend_from_slice(b"\nendobj\n");
			id
		}

		fn add_stream(&mut self, dict_entries: &str, data: &[u8]) -> u32 {
			let mut body = Vec::new();
			let head = format!("<< {dict_entries} /Length {} >>\nstream\n", data.len());
			body.extend_from_slice(head.as_bytes());
			body.extend_from_slice(data);
			body.extend_from_slice(b"\nendstream");
			self.add_object(&body)
		}

		fn finish(mut self, root_id: u32, info_id: Option<u32>) -> Vec<u8> {
			let xref_offset = self.buf.len();
			let total = self.offsets.len() + 1;
			let header = format!("xref\n0 {total}\n0000000000 65535 f \n");
			self.buf.extend_from_slice(header.as_bytes());
			for off in &self.offsets {
				let line = format!("{off:010} 00000 n \n");
				self.buf.extend_from_slice(line.as_bytes());
			}
			let info_part = info_id.map_or_else(String::new, |id| format!(" /Info {id} 0 R"));
			let trailer = format!(
				"trailer\n<< /Size {total} /Root {root_id} 0 R{info_part} \
				 >>\nstartxref\n{xref_offset}\n%%EOF\n"
			);
			self.buf.extend_from_slice(trailer.as_bytes());
			self.buf
		}
	}

	fn compress_zlib(data: &[u8]) -> Vec<u8> {
		let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
		enc.write_all(data).unwrap();
		enc.finish().unwrap()
	}

	fn build_rich_sample_pdf() -> Vec<u8> {
		let mut pdf = PdfBuilder::new();

		// 1: Helvetica Standard-14 font
		let font_id = pdf.add_object(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");

		// 2: Linear shading function (Type 2 exponential interpolation)
		let fn_id =
			pdf.add_object(b"<< /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >>");

		// 3: Axial shading (ShadingType 2)
		let shading_id = pdf.add_object(
			format!(
				"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [50 500 250 500] /Function {fn_id} \
				 0 R /Extend [true true] >>"
			)
			.as_bytes(),
		);

		// 4: Page 1 content stream (FlateDecode compressed): vector rect,
		// shading, text
		let page1_ops = b"q\n0.2 0.4 0.8 rg\n50 600 200 80 re f\n1 0 0 RG 2 w\n50 600 200 80 re S\nQ\nq\n/Sh1 sh\nQ\nBT\n/F1 18 Tf\n72 720 Td\n(Hello PDF World) Tj\nET\n";
		let page1_compressed = compress_zlib(page1_ops);
		let p1_content_id = pdf.add_stream("/Filter /FlateDecode", &page1_compressed);

		// 5: Page 2 content stream
		let p2_content_id =
			pdf.add_stream("", b"BT\n/F1 12 Tf\n72 700 Td\n(Second Page Content) Tj\nET\n");

		// 6: Link annotation on page 1
		let annot_id = pdf.add_object(
			b"<< /Type /Annot /Subtype /Link /Rect [72 710 240 740] /A << /S /URI /URI (https://stencil.so) >> >>",
		);

		// Reserve object numbers for pages, pages tree, outlines, metadata, info,
		// catalog 7: Page 1 (parent = 9)
		let p1_id = pdf.add_object(
			format!(
				"<< /Type /Page /Parent 9 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 \
				 {font_id} 0 R >> /Shading << /Sh1 {shading_id} 0 R >> >> /Contents {p1_content_id} 0 \
				 R /Annots [{annot_id} 0 R] >>"
			)
			.as_bytes(),
		);
		assert_eq!(p1_id, 7);

		// 8: Page 2 (parent = 9)
		let p2_id = pdf.add_object(
			format!(
				"<< /Type /Page /Parent 9 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 \
				 {font_id} 0 R >> >> /Contents {p2_content_id} 0 R >>"
			)
			.as_bytes(),
		);
		assert_eq!(p2_id, 8);

		// 9: Pages tree
		let pages_id = pdf.add_object(
			format!("<< /Type /Pages /Kids [{p1_id} 0 R {p2_id} 0 R] /Count 2 >>").as_bytes(),
		);
		assert_eq!(pages_id, 9);

		// 10: Outline item 1 (next = 11)
		let ol1_id = pdf.add_object(
			format!(
				"<< /Title (Chapter 1) /Parent 12 0 R /Next 11 0 R /Dest [{p1_id} 0 R /Fit] /F 2 >>"
			)
			.as_bytes(),
		);
		assert_eq!(ol1_id, 10);

		// 11: Outline item 2
		let ol2_id = pdf.add_object(
			format!(
				"<< /Title (Chapter 2) /Parent 12 0 R /Prev {ol1_id} 0 R /Dest [{p2_id} 0 R /XYZ 0 \
				 792 0] >>"
			)
			.as_bytes(),
		);
		assert_eq!(ol2_id, 11);

		// 12: Outlines root
		let outlines_id = pdf.add_object(
			format!("<< /Type /Outlines /First {ol1_id} 0 R /Last {ol2_id} 0 R /Count 2 >>")
				.as_bytes(),
		);
		assert_eq!(outlines_id, 12);

		// 13: XMP Metadata stream
		let xmp = br#"<?xpacket begin="" id="W5M0MpCehiHzreSzNTczkc9d"?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description rdf:about=""
      xmlns:dc="http://purl.org/dc/elements/1.1/"
      xmlns:xmp="http://ns.adobe.com/xap/1.0/"
      xmlns:pdf="http://ns.adobe.com/pdf/1.3/">
      <dc:title><rdf:Alt><rdf:li xml:lang="x-default">Stencil PDF Specification</rdf:li></rdf:Alt></dc:title>
      <dc:creator><rdf:Seq><rdf:li>Stencil Team</rdf:li></rdf:Seq></dc:creator>
      <xmp:CreatorTool>Stencil PDF Builder</xmp:CreatorTool>
      <pdf:Producer>stencil-pdf</pdf:Producer>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
		let meta_id = pdf.add_stream("/Type /Metadata /Subtype /XML", xmp);

		// 14: Info dictionary
		let info_id = pdf.add_object(b"<< /Subject (End-to-end PDF engine test) >>");

		// 15: Catalog
		let catalog_id = pdf.add_object(
			format!(
				"<< /Type /Catalog /Pages {pages_id} 0 R /Outlines {outlines_id} 0 R /Metadata \
				 {meta_id} 0 R /PageLabels << /Nums [0 << /S /r >> 1 << /S /D /P (Ch-) /St 1 >>] >> >>"
			)
			.as_bytes(),
		);

		pdf.finish(catalog_id, Some(info_id))
	}

	#[test]
	fn end_to_end_document_pipeline() {
		let bytes = build_rich_sample_pdf();

		// 1. Probe
		let info = probe(&bytes).expect("probe should detect valid PDF");
		assert_eq!(info.version, "1.7");
		assert_eq!(info.num_pages, 2);
		let size = info.page_size.expect("first page size");
		assert!((size.w - 612.0).abs() < 0.01);
		assert!((size.h - 792.0).abs() < 0.01);

		// 2. Open document
		let doc = get_document(bytes, DocumentOptions::default()).expect("open PDF");
		assert_eq!(doc.num_pages(), 2);
		assert!(!doc.is_encrypted());

		// 3. XMP + /Info Metadata
		let meta = doc.metadata();
		assert_eq!(meta.title.as_deref(), Some("Stencil PDF Specification"));
		assert_eq!(meta.author.as_deref(), Some("Stencil Team"));
		assert_eq!(meta.creator.as_deref(), Some("Stencil PDF Builder"));
		assert_eq!(meta.producer.as_deref(), Some("stencil-pdf"));
		assert_eq!(meta.subject.as_deref(), Some("End-to-end PDF engine test"));
		assert!(meta.xmp_raw.is_some());

		// 4. Outlines
		let outline = doc.outline();
		assert_eq!(outline.len(), 2);
		assert_eq!(outline[0].title, "Chapter 1");
		assert!(outline[0].bold);
		assert_eq!(outline[0].dest.as_ref().and_then(|d| d.page_index), Some(0));
		assert_eq!(outline[1].title, "Chapter 2");
		assert_eq!(outline[1].dest.as_ref().and_then(|d| d.page_index), Some(1));

		// 5. Page labels
		let labels = doc.page_labels().expect("page labels");
		assert_eq!(labels, vec!["i", "Ch-1"]);

		// 6. Page 1 operator list
		let page1 = doc.get_page(1).expect("page 1");
		let ops = page1.operator_list().expect("operator list");
		assert!(
			ops.ops
				.iter()
				.any(|op| matches!(op, Op::DrawPath { fill: Some(_), .. }))
		);
		assert!(
			ops.ops
				.iter()
				.any(|op| matches!(op, Op::DrawPath { stroke: true, .. }))
		);
		assert!(ops.ops.iter().any(|op| matches!(op, Op::Shading(_))));
		assert!(ops.ops.iter().any(|op| matches!(op, Op::ShowGlyphs { .. })));

		// 7. Page 1 text extraction & search
		let text1 = page1.text_content().expect("text content");
		assert!(text1.full_text().contains("Hello PDF World"), "got: {}", text1.full_text());
		let hits = text1.search("pdf world", false);
		assert_eq!(hits.len(), 1);
		assert_eq!(hits[0].text, "PDF World");
		assert!(!hits[0].rects.is_empty());

		// 8. Page 1 annotations
		let annots = page1.annotations().expect("annotations");
		assert_eq!(annots.len(), 1);
		assert_eq!(annots[0].subtype, AnnotationType::Link);
		assert_eq!(annots[0].action, Some(AnnotationAction::Uri("https://stencil.so".to_owned())));

		// 9. Page 1 SVG export (valid XML)
		let svg = page1.to_svg().expect("svg export");
		let parsed_svg = stencil_xml::Document::parse(&svg).expect("SVG must be valid XML");
		assert_eq!(parsed_svg.root_element().tag_name().name(), "svg");
		assert!(svg.contains("<path"));
		assert!(svg.contains("<linearGradient"));

		// 10. Page 2 text extraction
		let page2 = doc.page(1).expect("page 2");
		let text2 = page2.text_content().expect("page 2 text");
		assert!(text2.full_text().contains("Second Page Content"));
		assert!(page2.annotations().expect("empty annotations").is_empty());
	}

	fn alphabetic_labels(style: &str, start: u32) -> Vec<String> {
		let mut pdf = PdfBuilder::new();
		for _ in 0..3 {
			pdf.add_object(b"<< /Type /Page /Parent 4 0 R /MediaBox [0 0 612 792] >>");
		}
		pdf.add_object(b"<< /Type /Pages /Kids [1 0 R 2 0 R 3 0 R] /Count 3 >>");
		let catalog = format!(
			"<< /Type /Catalog /Pages 4 0 R /PageLabels << /Nums [0 << /S /{style} /P (Part-) /St \
			 {start} >>] >> >>"
		);
		let catalog_id = pdf.add_object(catalog.as_bytes());
		let doc =
			get_document(pdf.finish(catalog_id, None), DocumentOptions::default()).expect("open PDF");
		doc.page_labels().expect("page labels")
	}

	#[test]
	fn alphabetic_page_labels_repeat_the_letter_after_z() {
		assert_eq!(alphabetic_labels("A", 26), ["Part-Z", "Part-AA", "Part-BB"]);
		assert_eq!(alphabetic_labels("a", 52), ["Part-zz", "Part-aaa", "Part-bbb"]);
	}

	#[test]
	fn large_alphabetic_page_labels_keep_the_prefix_and_count_in_decimal() {
		let labels = alphabetic_labels("A", 3999);
		assert_eq!(labels[0], format!("Part-{}", "U".repeat(154)));
		assert_eq!(labels[1..], ["Part-4000", "Part-4001"]);
		assert_eq!(alphabetic_labels("a", 10000), ["Part-10000", "Part-10001", "Part-10002"]);
	}

	#[test]
	fn destinations_nest_to_the_depth_limit_and_no_deeper() {
		let nested =
			|depth: usize| format!("{}[1 0 R /Fit]{}", "<< /D ".repeat(depth), " >>".repeat(depth));
		let mut pdf = PdfBuilder::new();
		pdf.add_object(b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>");
		pdf.add_object(b"<< /Type /Pages /Kids [1 0 R] /Count 1 >>");
		let catalog = format!(
			"<< /Type /Catalog /Pages 2 0 R /Dests << /deepest {} /deeper {} >> >>",
			nested(64),
			nested(65)
		);
		let catalog_id = pdf.add_object(catalog.as_bytes());
		let doc =
			get_document(pdf.finish(catalog_id, None), DocumentOptions::default()).expect("open PDF");

		let dests = doc.destinations();
		assert_eq!(dests["deepest"].page_index, Some(0));
		assert!(!dests.contains_key("deeper"));
	}

	#[test]
	fn cyclic_destinations_resolve_to_none() {
		let mut pdf = PdfBuilder::new();
		// 1: refers to itself; 2 and 3: refer to each other; 4: valid.
		pdf.add_object(b"<< /D 1 0 R >>");
		pdf.add_object(b"<< /D 3 0 R >>");
		pdf.add_object(b"<< /D 2 0 R >>");
		pdf.add_object(b"<< /D << /D [5 0 R /Fit] >> >>");
		let page_id = pdf.add_object(
			b"<< /Type /Page /Parent 6 0 R /MediaBox [0 0 612 792] /Annots [\
			<< /Subtype /Link /Rect [0 0 9 9] /Dest 1 0 R >> \
			<< /Subtype /Link /Rect [0 0 9 9] /A << /S /GoTo /D 2 0 R >> >> \
			<< /Subtype /Link /Rect [0 0 9 9] /Dest 4 0 R >>] >>",
		);
		assert_eq!(page_id, 5);
		let pages_id = pdf.add_object(b"<< /Type /Pages /Kids [5 0 R] /Count 1 >>");
		assert_eq!(pages_id, 6);
		pdf.add_object(b"<< /Title (Loop) /Next 8 0 R /Dest 1 0 R >>");
		pdf.add_object(b"<< /Title (Valid) /Dest 4 0 R >>");
		let catalog_id = pdf.add_object(
			b"<< /Type /Catalog /Pages 6 0 R /Outlines << /First 7 0 R /Last 8 0 R >> \
			/Dests << /loop 1 0 R /pair 2 0 R /valid 4 0 R >> >>",
		);
		let doc =
			get_document(pdf.finish(catalog_id, None), DocumentOptions::default()).expect("open PDF");

		let dests = doc.destinations();
		assert_eq!(dests.len(), 1);
		assert_eq!(dests["valid"].page_index, Some(0));

		let outline = doc.outline();
		assert_eq!(outline.len(), 2);
		assert_eq!(outline[0].dest, None);
		assert_eq!(outline[1].dest.as_ref().and_then(|d| d.page_index), Some(0));

		let annots = doc
			.page(0)
			.expect("page")
			.annotations()
			.expect("annotations");
		assert_eq!(annots.len(), 3);
		assert_eq!(annots[0].action, None);
		assert_eq!(annots[1].action, None);
		assert!(matches!(
			&annots[2].action,
			Some(AnnotationAction::GoTo(dest)) if dest.page_index == Some(0)
		));
	}

	#[test]
	fn recursive_forms_skip_only_the_active_invocation() {
		let mut pdf = PdfBuilder::new();
		pdf.add_stream("/Subtype /Form /BBox [0 0 100 100]", b"/Nested Do BT /F 10 Tf (OK) Tj ET");
		pdf.add_stream("/Subtype /Form /BBox [0 0 100 100]", b"/Outer Do");
		pdf.add_object(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
		pdf.add_stream("", b"/Outer Do 1 0 0 1 0 40 cm /Outer Do");
		pdf.add_object(
			b"<< /Type /Page /Parent 6 0 R /MediaBox [0 0 100 100]
			/Resources << /XObject << /Outer 1 0 R /Nested 2 0 R >> /Font << /F 3 0 R >> >>
			/Contents 4 0 R >>",
		);
		pdf.add_object(b"<< /Type /Pages /Kids [5 0 R] /Count 1 >>");
		let root = pdf.add_object(b"<< /Type /Catalog /Pages 6 0 R >>");
		let doc = get_document(pdf.finish(root, None), DocumentOptions::default()).unwrap();
		let page = doc.page(0).unwrap();
		let text = page.text_content_uncached().unwrap();
		assert_eq!(text.full_text().matches("OK").count(), 2);
		let (ops, compiled) = page.compile_uncached().unwrap();
		assert_eq!(compiled.full_text(), text.full_text());
		assert_eq!(
			ops.ops
				.iter()
				.filter(|op| matches!(op, Op::BeginGroup { .. }))
				.count(),
			4
		);
		assert_eq!(
			ops.ops
				.iter()
				.filter(|op| matches!(op, Op::EndGroup))
				.count(),
			4
		);
	}

	#[test]
	fn text_only_mode_and_compile_uncached_parity() {
		let mut pdf = PdfBuilder::new();

		// 1: Font
		let font_id = pdf.add_object(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
		// 2: 2x2 opaque RGB image XObject
		let img_id = pdf.add_stream(
			"/Type /XObject /Subtype /Image /Width 2 /Height 2 /BitsPerComponent 8 /ColorSpace \
			 /DeviceRGB",
			&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255],
		);
		// 3: Form XObject containing text under a translation matrix
		let form_id = pdf.add_stream(
			&format!(
				"/Type /XObject /Subtype /Form /BBox [0 0 200 50] /Matrix [1 0 0 1 100 500] \
				 /Resources << /Font << /F1 {font_id} 0 R >> >>"
			),
			b"BT /F1 12 Tf 10 20 Td <01> Tj (Inside Form) Tj ET",
		);
		// 4: Content stream with vector path, image XObject, inline image, Form
		// XObject, and text
		let page_ops = b"q 0.5 0.5 0.5 rg 0 0 100 100 re f Q\n\
			q 10 0 0 10 0 0 cm /Im1 Do Q\n\
			BI /W 1 /H 1 /CS /RGB /BPC 8 ID \xFF\x00\x00 EI\n\
			q 1 0 0 1 0 0 cm /Fm1 Do Q\n\
			BT /F1 14 Tf 50 700 Td (Main Stream Text) Tj <0203> Tj ET\n";
		let content_id = pdf.add_stream("", page_ops);
		// 5: Page
		let page_id = pdf.add_object(
			format!(
				"<< /Type /Page /Parent 6 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 \
				 {font_id} 0 R >> /XObject << /Im1 {img_id} 0 R /Fm1 {form_id} 0 R >> >> /Contents \
				 {content_id} 0 R >>"
			)
			.as_bytes(),
		);
		assert_eq!(page_id, 5);
		// 6: Pages
		let pages_id =
			pdf.add_object(format!("<< /Type /Pages /Kids [{page_id} 0 R] /Count 1 >>").as_bytes());
		assert_eq!(pages_id, 6);
		// 7: Catalog
		let catalog_id =
			pdf.add_object(format!("<< /Type /Catalog /Pages {pages_id} 0 R >>").as_bytes());
		let bytes = pdf.finish(catalog_id, None);

		// First: extract text via TextOnly fast path (page.text_content()).
		let doc_fast = get_document(bytes.clone(), DocumentOptions::default()).unwrap();
		let page_fast = doc_fast.page(0).unwrap();
		let text_only = page_fast.text_content().unwrap();
		// Unmapped glyphs in both the form and the page contribute even when
		// the entire string is unmapped and thus has no positioned text.
		assert_eq!(text_only.unmapped_glyphs, 3);
		assert_eq!(page_fast.text_content_uncached().unwrap(), *text_only);
		assert!(text_only.full_text().contains("Inside Form"), "got: {}", text_only.full_text());
		assert!(text_only.full_text().contains("Main Stream Text"), "got: {}", text_only.full_text());

		// Second: compile_uncached() on a fresh document runs a single Full pass
		// returning both OperatorList and cached TextContent.
		let doc_full = get_document(bytes, DocumentOptions::default()).unwrap();
		let page_full = doc_full.page(0).unwrap();
		let (ops, text_full) = page_full.compile_uncached().unwrap();

		// Full mode emitted path, 2 images (XObject + inline), and text glyphs.
		assert!(ops.ops.iter().any(|op| matches!(op, Op::DrawPath { .. })));
		let image_count = ops
			.ops
			.iter()
			.filter(|op| matches!(op, Op::Image(_)))
			.count();
		assert_eq!(image_count, 2);
		assert!(ops.ops.iter().any(|op| matches!(op, Op::ShowGlyphs { .. })));

		// TextOnly and Full produce identical extracted text items & bounds.
		assert_eq!(text_only.as_ref(), text_full.as_ref());

		// Subsequent text_content() reuses the Arc populated by
		// compile_uncached().
		let text_cached = page_full.text_content().unwrap();
		assert!(std::sync::Arc::ptr_eq(&text_full, &text_cached));

		// Directly verify TextOnly emits zero ops.
		let xref = xref::XRef::parse(std::sync::Arc::from(build_rich_sample_pdf()), "").unwrap();
		let (empty_ops, text) = content::interpret_content_with_text(
			b"q 0 0 100 100 re f Q BT 10 20 Td (Fast) Tj ET",
			None,
			&xref,
			stencil_math::Affine2::IDENTITY,
			content::InterpretMode::TextOnly,
			true,
			None,
			None,
		);
		assert!(empty_ops.ops.is_empty());
		assert_eq!(text.runs.len(), 1);
	}

	#[test]
	fn type3_glyph_with_flate_compressed_char_proc_draws_its_outline() {
		// Mirrors Chrome/Skia "Save as PDF" variable fonts: a y-flipped
		// `/FontMatrix` and `/FlateDecode` char procs.
		let mut pdf = PdfBuilder::new();
		let proc_id = pdf.add_stream(
			"/Filter /FlateDecode",
			&compress_zlib(b"600 0 0 -700 500 0 d1\n0 0 m 500 0 l 500 -700 l 0 -700 l h f\n"),
		);
		let font_id = pdf.add_object(
			format!(
				"<< /Type /Font /Subtype /Type3 /FontMatrix [0.001 0 0 -0.001 0 0] /FontBBox [0 0 500 \
				 -700] /CharProcs << /gA {proc_id} 0 R >> /Encoding << /Type /Encoding /Differences \
				 [65 /gA] >> /FirstChar 65 /LastChar 65 /Widths [600] >>"
			)
			.as_bytes(),
		);
		let content_id = pdf.add_stream("", b"BT /T3 20 Tf 1 0 0 -1 72 100 Tm (A) Tj ET");
		let page_id = pdf.add_object(
			format!(
				"<< /Type /Page /Parent 5 0 R /MediaBox [0 0 612 792] /Resources << /Font << /T3 \
				 {font_id} 0 R >> >> /Contents {content_id} 0 R >>"
			)
			.as_bytes(),
		);
		let pages_id =
			pdf.add_object(format!("<< /Type /Pages /Kids [{page_id} 0 R] /Count 1 >>").as_bytes());
		assert_eq!(pages_id, 5);
		let catalog_id =
			pdf.add_object(format!("<< /Type /Catalog /Pages {pages_id} 0 R >>").as_bytes());

		let doc = get_document(pdf.finish(catalog_id, None), DocumentOptions::default()).unwrap();
		let ops = doc.page(0).unwrap().operator_list().unwrap();
		let glyph_ops = ops
			.ops
			.iter()
			.find_map(|op| match op {
				Op::ShowGlyphs { glyphs, .. } => glyphs.first()?.type3_ops.clone(),
				_ => None,
			})
			.expect("Type 3 glyph compiled to ops");
		let bounds = glyph_ops
			.ops
			.iter()
			.find_map(|op| match op {
				Op::DrawPath { path, fill: Some(_), .. } => Some(path.bounds()),
				_ => None,
			})
			.expect("char proc fill");
		assert_eq!((bounds.x, bounds.y, bounds.w, bounds.h), (0.0, -700.0, 500.0, 700.0));
	}
}
