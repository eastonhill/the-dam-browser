//! Save-as-PDF (PDF 1.4) writer using `slop_deflate::zlib_compress`.
//!
//! Renders a laid-out page into A4-proportioned slices and embeds each slice
//! as a zlib-compressed RGB image XObject so every CSS feature SlopBrowse
//! paints (fonts, SVG, transforms, gradients, borders, masks) appears
//! faithfully in the exported PDF without external dependencies.

use crate::view;
use slop_gfx::{Canvas, FontLibrary};
use std::fmt::Write as _;

/// Standard A4 dimensions in PDF points (1 pt = 1/72 inch).
const A4_WIDTH_PT: f32 = 595.28;
const A4_HEIGHT_PT: f32 = 841.89;
const MARGIN_PT: f32 = 24.0;
const CONTENT_WIDTH_PT: f32 = A4_WIDTH_PT - 2.0 * MARGIN_PT;
const CONTENT_HEIGHT_PT: f32 = A4_HEIGHT_PT - 2.0 * MARGIN_PT;

/// CSS viewport width used when laying out a document for A4 print output
/// (A4 width 8.27 in × 96 CSS px/in ≈ 794 px).
pub const PRINT_WIDTH_CSS: f32 = 794.0;
/// CSS viewport height matching one A4 printable content slice.
pub const PRINT_PAGE_HEIGHT_CSS: f32 = 1123.0;
/// Cap total rendered height to 20 pages to prevent OOM on infinite-scroll pages.
const MAX_PDF_PAGES: usize = 20;

/// Slice `canvas` vertically into pages of `page_height_px` rows, padding the
/// bottom of the final slice with opaque white (`0xFFFF_FFFF`).
pub fn paginate_canvas(canvas: &Canvas, page_height_px: usize) -> Vec<(u32, u32, Vec<u32>)> {
    let w = canvas.width;
    let h = canvas.height;
    if w == 0 || h == 0 || page_height_px == 0 {
        return Vec::new();
    }
    let page_h = page_height_px.max(1);
    let page_count = h.div_ceil(page_h).min(MAX_PDF_PAGES);
    let mut pages = Vec::with_capacity(page_count);
    for p in 0..page_count {
        let y0 = p * page_h;
        let rows = (h - y0).min(page_h);
        let mut slice = vec![0xFFFF_FFFFu32; w * page_h];
        let src_start = y0 * w;
        let src_end = (y0 + rows) * w;
        slice[..rows * w].copy_from_slice(&canvas.pixels[src_start..src_end]);
        pages.push((w as u32, page_h as u32, slice));
    }
    pages
}

/// Encode one or more ARGB (`0xAARRGGBB`) raster pages into a valid PDF 1.4 file.
pub fn encode_pages(pages: &[(u32, u32, Vec<u32>)]) -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n");

    // Object numbering:
    //   1: Catalog
    //   2: Pages
    //   For each page i (0..N):
    //     3 + 3*i     : Page object
    //     3 + 3*i + 1 : Content stream
    //     3 + 3*i + 2 : Image XObject
    let n = pages.len();
    let total_objs = 2 + 3 * n;
    let mut offsets = vec![0usize; total_objs + 1]; // 1-based

    let push_obj = |buf: &mut Vec<u8>, offsets: &mut [usize], id: usize, body: &[u8]| {
        offsets[id] = buf.len();
        let header = format!("{id} 0 obj\n");
        buf.extend_from_slice(header.as_bytes());
        buf.extend_from_slice(body);
        if !body.ends_with(b"\n") {
            buf.push(b'\n');
        }
        buf.extend_from_slice(b"endobj\n");
    };

    // 1: Catalog
    push_obj(&mut pdf, &mut offsets, 1, b"<< /Type /Catalog /Pages 2 0 R >>");

    // 2: Pages
    let mut kids = String::new();
    for i in 0..n {
        if i > 0 {
            kids.push(' ');
        }
        let _ = write!(kids, "{} 0 R", 3 + 3 * i);
    }
    let pages_dict = format!("<< /Type /Pages /Kids [{kids}] /Count {n} >>");
    push_obj(&mut pdf, &mut offsets, 2, pages_dict.as_bytes());

    for (i, (w, h, pixels)) in pages.iter().enumerate() {
        let page_id = 3 + 3 * i;
        let content_id = page_id + 1;
        let image_id = page_id + 2;

        // Fit image inside printable A4 content box preserving aspect ratio.
        let (pw, ph) = ((*w).max(1) as f32, (*h).max(1) as f32);
        let scale = (CONTENT_WIDTH_PT / pw).min(CONTENT_HEIGHT_PT / ph);
        let draw_w = pw * scale;
        let draw_h = ph * scale;
        let x = MARGIN_PT + (CONTENT_WIDTH_PT - draw_w) * 0.5;
        let y = A4_HEIGHT_PT - MARGIN_PT - draw_h;

        let page_dict = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {A4_WIDTH_PT:.2} {A4_HEIGHT_PT:.2}] \
             /Resources << /XObject << /Im0 {image_id} 0 R >> >> /Contents {content_id} 0 R >>"
        );
        push_obj(&mut pdf, &mut offsets, page_id, page_dict.as_bytes());

        let stream_cmd = format!("q\n{draw_w:.2} 0 0 {draw_h:.2} {x:.2} {y:.2} cm\n/Im0 Do\nQ\n");
        let content_obj = format!(
            "<< /Length {} >>\nstream\n{stream_cmd}endstream",
            stream_cmd.len()
        );
        push_obj(&mut pdf, &mut offsets, content_id, content_obj.as_bytes());

        // Pack 0xAARRGGBB into RGB bytes and compress with zlib (/FlateDecode).
        let mut rgb = Vec::with_capacity((*w as usize) * (*h as usize) * 3);
        for &px in pixels {
            rgb.push(((px >> 16) & 0xFF) as u8);
            rgb.push(((px >> 8) & 0xFF) as u8);
            rgb.push((px & 0xFF) as u8);
        }
        let compressed = slop_deflate::zlib_compress(&rgb);

        offsets[image_id] = pdf.len();
        let img_header = format!(
            "{image_id} 0 obj\n<< /Type /XObject /Subtype /Image /Width {w} /Height {h} \
             /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode /Length {} >>\nstream\n",
            compressed.len()
        );
        pdf.extend_from_slice(img_header.as_bytes());
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
    }

    let xref_offset = pdf.len();
    let _ = writeln_bytes(&mut pdf, &format!("xref\n0 {}", total_objs + 1));
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for &off in &offsets[1..] {
        let line = format!("{off:010} 00000 n \n");
        pdf.extend_from_slice(line.as_bytes());
    }
    let trailer = format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
        total_objs + 1
    );
    pdf.extend_from_slice(trailer.as_bytes());
    pdf
}

fn writeln_bytes(buf: &mut Vec<u8>, s: &str) -> std::fmt::Result {
    buf.extend_from_slice(s.as_bytes());
    buf.push(b'\n');
    Ok(())
}

/// Lay out and paint `page` into a multi-page A4 PDF document.
pub fn render_page_to_pdf(page: &crate::Page, fonts: &mut FontLibrary) -> Vec<u8> {
    let layout = page.render_with(
        fonts,
        PRINT_WIDTH_CSS,
        PRINT_PAGE_HEIGHT_CSS,
        1.0,
        None,
        &std::collections::HashMap::new(),
        None,
        None,
    );
    let page_h = (PRINT_WIDTH_CSS * (CONTENT_HEIGHT_PT / CONTENT_WIDTH_PT)).round() as usize;
    let total_h = (layout.height.ceil() as usize)
        .max(page_h)
        .min(page_h * MAX_PDF_PAGES);
    let w = PRINT_WIDTH_CSS as usize;
    let mut canvas = Canvas::new(w, total_h);
    let mut scaled = view::ScaledImages::default();
    let pictures = view::PageImages { styles: layout.styles.as_ref(), ..page.pictures() };
    view::paint_viewport(
        &mut canvas,
        fonts,
        &layout,
        &pictures,
        &mut scaled,
        0.0,
        1.0,
        0,
    );
    let pages = paginate_canvas(&canvas, page_h);
    encode_pages(&pages)
}

/// Build a safe `.pdf` filename from a page title or URL.
pub fn pdf_filename(title: Option<&str>, url: Option<&slop_url::Url>) -> String {
    let raw = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or_else(|| url.and_then(|u| u.host()).filter(|h| !h.is_empty()))
        .unwrap_or("sida");
    let no_slashes: String = raw.chars().map(|c| if c == '/' || c == '\\' { '_' } else { c }).collect();
    let clean = crate::downloads::sanitize(&no_slashes);
    let stem = if clean.is_empty() { "sida".to_string() } else { clean };
    if stem.to_ascii_lowercase().ends_with(".pdf") {
        stem
    } else {
        format!("{stem}.pdf")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_valid_multipage_pdf_with_accurate_xref_and_zlib_stream() {
        let mut canvas = Canvas::new(4, 6);
        for y in 0..6 {
            for x in 0..4 {
                canvas.pixels[y * 4 + x] = if y < 4 { 0xFF11_2233 } else { 0xFFAA_BBCC };
            }
        }
        let slices = paginate_canvas(&canvas, 4);
        assert_eq!(slices.len(), 2);
        assert_eq!(slices[0].0, 4);
        assert_eq!(slices[0].1, 4);
        // Second slice has 2 content rows + 2 white padded rows.
        assert_eq!(slices[1].2[0], 0xFFAA_BBCC);
        assert_eq!(slices[1].2[2 * 4], 0xFFFF_FFFF);

        let bytes = encode_pages(&slices);
        assert!(bytes.starts_with(b"%PDF-1.4\n"));
        assert!(bytes.ends_with(b"%%EOF\n"));

        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("/Count 2"));
        assert!(text.contains("/Kids [3 0 R 6 0 R]"));

        // Verify xref table points to every object's exact byte offset.
        let xref_pos = bytes
            .windows(5)
            .position(|w| w == b"xref\n")
            .expect("xref present");
        let xref_text = std::str::from_utf8(&bytes[xref_pos..]).expect("ascii xref/trailer");
        let startxref_line = xref_text
            .lines()
            .skip_while(|l| *l != "startxref")
            .nth(1)
            .expect("startxref value");
        assert_eq!(startxref_line.parse::<usize>().unwrap(), xref_pos);

        let xref_entries: Vec<&str> = xref_text
            .lines()
            .skip(2)
            .take(9) // obj 0..=8
            .collect();
        assert_eq!(xref_entries.len(), 9);
        for (id, line) in xref_entries.iter().enumerate().skip(1) {
            let off: usize = line[..10].parse().unwrap();
            let expected = format!("{id} 0 obj\n");
            assert!(
                bytes[off..].starts_with(expected.as_bytes()),
                "obj {id} offset {off} did not start with {expected:?}"
            );
        }

        // Verify zlib-compressed RGB stream of page 1 decompresses cleanly.
        let obj5_off: usize = xref_entries[5][..10].parse().unwrap();
        let obj5 = &bytes[obj5_off..];
        let stream_marker = b"stream\n";
        let start = obj5
            .windows(stream_marker.len())
            .position(|w| w == stream_marker)
            .unwrap()
            + stream_marker.len();
        let end_marker = b"\nendstream";
        let end = obj5[start..]
            .windows(end_marker.len())
            .position(|w| w == end_marker)
            .unwrap()
            + start;
        let raw_rgb = slop_deflate::zlib_decompress(&obj5[start..end]).expect("valid zlib");
        assert_eq!(raw_rgb.len(), 4 * 4 * 3);
        assert_eq!(&raw_rgb[..3], &[0x11, 0x22, 0x33]);
    }

    #[test]
    fn pdf_filename_sanitizes_title_and_fallback() {
        assert_eq!(pdf_filename(Some("Rapport: Q4/2026"), None), "Rapport_ Q4_2026.pdf");
        assert_eq!(pdf_filename(Some("doc.pdf"), None), "doc.pdf");
        let url = slop_url::Url::parse("https://example.org/page").unwrap();
        assert_eq!(pdf_filename(Some("   "), Some(&url)), "example.org.pdf");
    }
}
