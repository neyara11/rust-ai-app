//! Platform PDF layer: text/geometry inspection and cached page rendering
//! through PDFium. All file access stays inside the workspace; rendering is
//! exposed to the model as MCP image content by the gateway.

use crate::error::{msg, Error, Result};
use base64::Engine as _;
use pdfium_render::prelude::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const MAX_RENDER_PAGES_PER_CALL: usize = 8;
pub const MAX_RENDER_DPI: u32 = 200;
pub const MIN_RENDER_DPI: u32 = 72;
pub const MAX_RENDER_SIDE_PX: u32 = 2400;
pub const MAX_RENDER_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const ATTACHMENT_TEXT_CHARS: usize = 12_000;

fn library_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    for key in ["ECO_PDFIUM_PATH", "PDFIUM_PATH"] {
        if let Ok(raw) = std::env::var(key) {
            let path = PathBuf::from(raw);
            if path.is_dir() {
                out.push(path.join(Pdfium::pdfium_platform_library_name()));
            } else if !path.as_os_str().is_empty() {
                out.push(path);
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join(Pdfium::pdfium_platform_library_name()));
            out.push(dir.join("pdfium").join(Pdfium::pdfium_platform_library_name()));
            out.push(
                dir.join("resources")
                    .join("pdfium")
                    .join(Pdfium::pdfium_platform_library_name()),
            );
        }
    }
    out.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("pdfium")
            .join(Pdfium::pdfium_platform_library_name()),
    );
    out.push(
        PathBuf::from(".")
            .join(Pdfium::pdfium_platform_library_name()),
    );
    out
}

fn pdfium() -> Result<&'static Pdfium> {
    static INSTANCE: OnceLock<std::result::Result<Pdfium, String>> = OnceLock::new();
    let loaded = INSTANCE.get_or_init(|| {
        let mut tried = Vec::new();
        for candidate in library_candidates() {
            if !candidate.is_file() {
                tried.push(format!("{} (missing)", candidate.display()));
                continue;
            }
            match Pdfium::bind_to_library(&candidate) {
                Ok(bindings) => return Ok(Pdfium::new(bindings)),
                Err(error) => tried.push(format!("{} ({error})", candidate.display())),
            }
        }
        Err(format!(
            "PDFium library was not found; set ECO_PDFIUM_PATH or ship pdfium.dll. Tried: {}",
            tried.join("; ")
        ))
    });
    loaded.as_ref().map_err(|error| Error::Msg(error.clone()))
}

fn open_pdf(path: &Path, raw: &str, password: Option<&str>) -> Result<PdfDocument<'static>> {
    let pdfium = pdfium()?;
    pdfium
        .load_pdf_from_file(path, password)
        .map_err(|error| {
            let text = error.to_string();
            if text.to_ascii_lowercase().contains("password") {
                Error::Msg(format!(
                    "cannot open PDF '{raw}': the document is password-protected; pass password"
                ))
            } else {
                Error::Msg(format!("cannot open PDF '{raw}': {text}"))
            }
        })
}

fn password_arg(args: &Value) -> Result<Option<String>> {
    match args.get("password") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => msg("password must be a string"),
    }
}

fn input_pdf(workspace: &Path, args: &Value) -> Result<(PathBuf, String)> {
    let raw = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Error::Msg("path is required".to_string()))?;
    let path = crate::proxy::resolve_path(workspace, raw, false)?;
    if !path.is_file() {
        return msg(format!("not a file: {raw}"));
    }
    let metadata = fs::metadata(&path)?;
    if metadata.len() > crate::engine::MAX_DOCUMENT_BYTES as u64 {
        return msg(format!(
            "PDF '{raw}' is too large ({} bytes, limit {})",
            metadata.len(),
            crate::engine::MAX_DOCUMENT_BYTES
        ));
    }
    let mut head = [0u8; 5];
    use std::io::Read as _;
    fs::File::open(&path)?.read_exact(&mut head).map_err(|_| {
        Error::Msg(format!("'{raw}' is not a readable PDF"))
    })?;
    if &head != b"%PDF-" {
        return msg(format!("'{raw}' is not a PDF file"));
    }
    Ok((path, raw.to_string()))
}

/// Parses `pages`: "1-3,5", "all" or an array of 1-based page numbers.
pub fn parse_pages(value: Option<&Value>, total: usize) -> Result<Vec<usize>> {
    let mut out = Vec::new();
    let mut push = |page: usize| -> Result<()> {
        if page == 0 || page > total {
            return msg(format!(
                "page {page} is out of range: the document has {total} page(s)"
            ));
        }
        if !out.contains(&page) {
            out.push(page);
        }
        Ok(())
    };
    match value {
        None | Some(Value::Null) => {
            for page in 1..=total {
                out.push(page);
            }
            Ok(out)
        }
        Some(Value::Array(items)) => {
            for item in items {
                let page = item
                    .as_u64()
                    .ok_or_else(|| Error::Msg("pages array must contain page numbers".to_string()))?
                    as usize;
                push(page)?;
            }
            Ok(out)
        }
        Some(Value::String(raw)) => {
            let raw = raw.trim();
            if raw.is_empty() || raw.eq_ignore_ascii_case("all") {
                return Ok((1..=total).collect());
            }
            for part in raw.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                if let Some((first, last)) = part.split_once('-') {
                    let first: usize = first
                        .trim()
                        .parse()
                        .map_err(|_| Error::Msg(format!("invalid page range '{part}'")))?;
                    let last: usize = last
                        .trim()
                        .parse()
                        .map_err(|_| Error::Msg(format!("invalid page range '{part}'")))?;
                    if first == 0 || last < first {
                        return msg(format!("invalid page range '{part}'"));
                    }
                    if last - first > 200 {
                        return msg(format!("page range '{part}' is too large"));
                    }
                    for page in first..=last {
                        push(page)?;
                    }
                } else {
                    let page = part
                        .parse::<usize>()
                        .map_err(|_| Error::Msg(format!("invalid page number '{part}'")))?;
                    push(page)?;
                }
            }
            Ok(out)
        }
        Some(_) => msg("pages must be a string like \"1-3,5\" or an array of numbers"),
    }
}

fn round1(value: f32) -> f64 {
    ((value as f64) * 10.0).round() / 10.0
}

fn string_arg<'a>(args: &'a Value, key: &str, default: &'a str) -> Result<&'a str> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::String(value)) => Ok(value.as_str()),
        Some(_) => msg(format!("{key} must be a string")),
    }
}

fn uint_arg(args: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => {
            let value = number
                .as_u64()
                .ok_or_else(|| Error::Msg(format!("{key} must be an integer")))?;
            if value < min || value > max {
                return msg(format!("{key} must be in range {min}..={max}"));
            }
            Ok(value)
        }
        Some(_) => msg(format!("{key} must be an integer")),
    }
}

pub fn call(workspace: &Path, name: &str, args: &Value) -> Result<Value> {
    match name {
        "pdf_info" => pdf_info(workspace, args),
        "pdf_read" => pdf_read(workspace, args),
        "pdf_render_pages" => pdf_render_pages(workspace, args),
        _ => msg(format!("unknown PDF tool {name}")),
    }
}

fn pdf_info(workspace: &Path, args: &Value) -> Result<Value> {
    let (path, raw) = input_pdf(workspace, args)?;
    let password = password_arg(args)?;
    let document = open_pdf(&path, &raw, password.as_deref())?;
    let pages = document.pages();
    let total = pages.len() as usize;
    let mut sizes = Vec::with_capacity(total.min(200));
    let mut chars_per_page = Vec::with_capacity(total.min(200));
    let mut needs_vision = Vec::new();
    let mut text_pages = 0usize;
    let detailed = total <= 200;
    for index in 0..total {
        let page = pages.get(index as i32).map_err(|error| Error::Msg(format!("PDF page {}: {error}", index + 1)))?;
        let page_chars = page.text().map(|text| text.len().max(0) as usize).unwrap_or(0);
        if page_chars >= 20 {
            text_pages += 1;
        } else {
            needs_vision.push(index + 1);
        }
        if detailed {
            sizes.push(json!({
                "page": index + 1,
                "width_pt": round1(page.width().value),
                "height_pt": round1(page.height().value),
                "rotation": format!("{:?}", page.rotation().unwrap_or(PdfPageRenderRotation::None)),
            }));
            chars_per_page.push(json!({ "page": index + 1, "text_chars": page_chars, "has_text": page_chars >= 20 }));
        }
    }
    let metadata = document.metadata();
    let title = metadata.get(PdfDocumentMetadataTagType::Title).map(|tag| tag.value().to_string());
    let author = metadata.get(PdfDocumentMetadataTagType::Author).map(|tag| tag.value().to_string());
    Ok(json!({
        "path": raw,
        "pages": total,
        "text_pages": text_pages,
        "pages_without_text": needs_vision.len(),
        "needs_vision_pages": needs_vision,
        "page_sizes": sizes,
        "page_text": if detailed { Value::Array(chars_per_page) } else { json!({ "omitted": true, "reason": "more than 200 pages; use platform_pdf_read with pages" }) },
        "metadata": { "title": title, "author": author },
        "hint": "Text-layer pages can be read with platform_pdf_read (geometry: true gives per-glyph positions in page points, origin top-left). Pages listed in needs_vision_pages have little or no text: render them with platform_pdf_render_pages and inspect with vision."
    }))
}

fn pdf_read(workspace: &Path, args: &Value) -> Result<Value> {
    let (path, raw) = input_pdf(workspace, args)?;
    let password = password_arg(args)?;
    let document = open_pdf(&path, &raw, password.as_deref())?;
    let pages = document.pages();
    let total = pages.len() as usize;
    let requested = parse_pages(args.get("pages"), total)?;
    if requested.is_empty() {
        return msg("no pages selected");
    }
    if requested.len() > 40 {
        return msg("too many pages in one call (limit 40); select a smaller range");
    }
    let max_chars = uint_arg(args, "max_chars", 40_000, 1_000, 120_000)? as usize;
    let max_glyphs = uint_arg(args, "max_glyphs", 3_000, 100, 20_000)? as usize;
    let geometry_arg = args.get("geometry");
    let geometry = match geometry_arg {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return msg("geometry must be a boolean"),
    };
    let mut out_pages = Vec::new();
    let mut used_chars = 0usize;
    let mut used_glyphs = 0usize;
    let mut text_truncated = false;
    let mut glyphs_truncated = false;
    for page_number in &requested {
        if used_chars >= max_chars {
            text_truncated = true;
            break;
        }
        let page = pages
            .get((*page_number - 1) as i32)
            .map_err(|error| Error::Msg(format!("PDF page {page_number}: {error}")))?;
        let page_height = page.height().value;
        let text_handle = page
            .text()
            .map_err(|error| Error::Msg(format!("PDF text for page {page_number}: {error}")))?;
        let full_text = text_handle.all();
        let remaining = max_chars.saturating_sub(used_chars);
        let page_truncated = full_text.chars().count() > remaining;
        let text: String = full_text.chars().take(remaining).collect();
        used_chars += text.chars().count();
        let total_chars = full_text.chars().count();
        let mut page_json = json!({
            "page": page_number,
            "width_pt": round1(page.width().value),
            "height_pt": round1(page_height),
            "text_chars": total_chars,
            "has_text": total_chars >= 20,
            "needs_vision": total_chars < 20,
            "text": text,
            "text_truncated": page_truncated,
        });
        if page_truncated {
            text_truncated = true;
        }
        if geometry {
            let mut glyphs = Vec::new();
            {
                for item in text_handle.chars().iter() {
                    if used_glyphs + glyphs.len() >= max_glyphs {
                        glyphs_truncated = true;
                        break;
                    }
                    let Some(unicode) = item.unicode_char() else {
                        continue;
                    };
                    if unicode == '\r' || unicode == '\n' {
                        continue;
                    }
                    let bounds = item
                        .loose_bounds()
                        .or_else(|_| item.tight_bounds())
                        .unwrap_or(PdfRect::ZERO);
                    let left = bounds.left().value;
                    let right = bounds.right().value;
                    let top = bounds.top().value;
                    let bottom = bounds.bottom().value;
                    // Top-left origin in page points, rounded to 0.1 pt.
                    let x = round1(left);
                    let y = round1(page_height - top);
                    let width = round1((right - left).abs());
                    let height = round1((top - bottom).abs());
                    let size = round1(item.scaled_font_size().value);
                    glyphs.push(json!([unicode.to_string(), x, y, width, height, size]));
                }
            }
            used_glyphs += glyphs.len();
            page_json["glyphs"] = json!(glyphs);
        }
        out_pages.push(page_json);
    }
    let more_pages = out_pages.len() < requested.len();
    Ok(json!({
        "path": raw,
        "total_pages": total,
        "pages_returned": out_pages.iter().map(|page| page["page"].clone()).collect::<Vec<_>>(),
        "pages": out_pages,
        "truncated": text_truncated || glyphs_truncated || more_pages,
        "text_truncated": text_truncated,
        "glyphs_truncated": glyphs_truncated,
        "more_pages": more_pages,
        "max_chars": max_chars,
        "glyph_format": if geometry { json!("[char, x, y, width, height, font_size] — page points, origin top-left") } else { Value::Null },
    }))
}

fn render_format(args: &Value) -> Result<&'static str> {
    let raw = string_arg(args, "format", "png")?.trim().to_ascii_lowercase();
    match raw.as_str() {
        "png" => Ok("png"),
        "jpeg" | "jpg" => Ok("jpeg"),
        _ => msg("format must be png or jpeg"),
    }
}

fn render_page_png_jpeg(
    document: &PdfDocument<'_>,
    page_number: usize,
    dpi: u32,
    format: &str,
) -> Result<(Vec<u8>, u32, u32)> {
    let page = document
        .pages()
        .get((page_number - 1) as i32)
        .map_err(|error| Error::Msg(format!("PDF page {page_number}: {error}")))?;
    let width_pt = page.width().value.max(0.0);
    let height_pt = page.height().value.max(0.0);
    if width_pt <= 0.0 || height_pt <= 0.0 {
        return msg(format!("PDF page {page_number} has zero size"));
    }
    let mut width_px = ((width_pt * dpi as f32) / 72.0).round().max(1.0) as u32;
    let mut height_px = ((height_pt * dpi as f32) / 72.0).round().max(1.0) as u32;
    let side = width_px.max(height_px);
    if side > MAX_RENDER_SIDE_PX {
        let scale = MAX_RENDER_SIDE_PX as f64 / side as f64;
        width_px = (width_px as f64 * scale).round().max(1.0) as u32;
        height_px = (height_px as f64 * scale).round().max(1.0) as u32;
    }
    let config = PdfRenderConfig::new()
        .set_target_size(width_px as i32, height_px as i32)
        .render_annotations(true)
        .render_form_data(false);
    let bitmap = page
        .render_with_config(&config)
        .map_err(|error| Error::Msg(format!("cannot render PDF page {page_number}: {error}")))?;
    let image = bitmap
        .as_image()
        .map_err(|error| Error::Msg(format!("cannot convert PDF page {page_number}: {error}")))?;
    let mut bytes = Cursor::new(Vec::new());
    let image_format = if format == "jpeg" {
        image::ImageFormat::Jpeg
    } else {
        image::ImageFormat::Png
    };
    image
        .write_to(&mut bytes, image_format)
        .map_err(|error| Error::Msg(format!("cannot encode PDF page {page_number}: {error}")))?;
    let bytes = bytes.into_inner();
    if bytes.len() > MAX_RENDER_IMAGE_BYTES {
        return msg(format!(
            "rendered page {page_number} is too large ({} bytes, limit {MAX_RENDER_IMAGE_BYTES}); lower dpi",
            bytes.len()
        ));
    }
    Ok((bytes, bitmap.width() as u32, bitmap.height() as u32))
}

fn pdf_render_pages(workspace: &Path, args: &Value) -> Result<Value> {
    let (path, raw) = input_pdf(workspace, args)?;
    let password = password_arg(args)?;
    let format = render_format(args)?;
    let dpi = uint_arg(args, "dpi", 150, MIN_RENDER_DPI as u64, MAX_RENDER_DPI as u64)? as u32;
    let document = open_pdf(&path, &raw, password.as_deref())?;
    let total = document.pages().len() as usize;
    let requested = parse_pages(args.get("pages"), total)?;
    if requested.is_empty() {
        return msg("no pages selected");
    }
    if requested.len() > MAX_RENDER_PAGES_PER_CALL {
        return msg(format!(
            "too many pages in one render call: {} (limit {MAX_RENDER_PAGES_PER_CALL}); split into batches and inspect only the pages you need",
            requested.len()
        ));
    }
    let source_bytes = fs::read(&path)?;
    let hash = hex::encode(Sha256::digest(&source_bytes));
    let cache_dir = workspace.join(".platform").join("pdf-cache").join(&hash);
    fs::create_dir_all(&cache_dir)?;
    let ext = if format == "jpeg" { "jpg" } else { "png" };
    let mime = if format == "jpeg" { "image/jpeg" } else { "image/png" };
    let mut metadata = Vec::new();
    let mut images = Vec::new();
    let mut total_bytes = 0usize;
    for page_number in requested {
        let file_name = format!("page-{page_number:04}-{dpi}dpi.{ext}");
        let cache_path = cache_dir.join(&file_name);
        let (bytes, width_px, height_px) = if cache_path.is_file() {
            let bytes = fs::read(&cache_path)?;
            let (width_px, height_px) = image::image_dimensions(&cache_path)
                .map_err(|error| Error::Msg(format!("cannot read cached render: {error}")))?;
            (bytes, width_px, height_px)
        } else {
            let rendered = render_page_png_jpeg(&document, page_number, dpi, format)?;
            let tmp = cache_path.with_extension(format!("{ext}.tmp"));
            fs::write(&tmp, &rendered.0)?;
            fs::rename(&tmp, &cache_path)?;
            rendered
        };
        total_bytes = total_bytes.saturating_add(bytes.len());
        let cache_relative = format!(".platform/pdf-cache/{hash}/{file_name}");
        metadata.push(json!({
            "page": page_number,
            "mime": mime,
            "width_px": width_px,
            "height_px": height_px,
            "bytes": bytes.len(),
            "cache_path": cache_relative,
        }));
        images.push(json!({
            "type": "image",
            "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "mimeType": mime,
        }));
    }
    let summary = json!({
        "path": raw,
        "total_pages": total,
        "dpi": dpi,
        "format": format,
        "max_side_px": MAX_RENDER_SIDE_PX,
        "images": metadata,
        "total_bytes": total_bytes,
        "note": "Rendered page images follow as MCP image content. They are sent to the vision model automatically; originals are unchanged and cached under .platform/pdf-cache."
    });
    let mut content = Vec::with_capacity(images.len() + 1);
    content.push(json!({ "type": "text", "text": serde_json::to_string_pretty(&summary).unwrap_or_else(|_| summary.to_string()) }));
    content.extend(images);
    Ok(json!({ "content": content, "isError": false }))
}

/// Extracts the text layer of a PDF attachment for the chat prompt. Returns a
/// short status line when the document has no usable text layer or cannot be
/// opened; the attachment still remains available in the workspace inbox.
pub fn attachment_text(bytes: &[u8], filename: &str) -> String {
    let pdfium = match pdfium() {
        Ok(value) => value,
        Err(error) => {
            return format!("[attachment: {filename}]\n[PDF: разбор недоступен: {error}]");
        }
    };
    let document = match pdfium.load_pdf_from_byte_slice(bytes, None) {
        Ok(value) => value,
        Err(error) => {
            let text = error.to_string();
            if text.to_ascii_lowercase().contains("password") {
                return format!(
                    "[attachment: {filename}]\n[PDF: документ защищён паролем; текстовый слой недоступен без пароля]"
                );
            }
            return format!("[attachment: {filename}]\n[PDF: не удалось прочитать документ ({text})]");
        }
    };
    let pages = document.pages();
    let total = pages.len() as usize;
    let mut per_page = Vec::new();
    let mut text_pages = 0usize;
    for index in 0..total {
        let Ok(page) = pages.get(index as i32) else {
            continue;
        };
        let text = page.text().map(|value| value.all()).unwrap_or_default();
        let trimmed = text.trim();
        let chars = trimmed.chars().count();
        if chars >= 20 {
            text_pages += 1;
        }
        per_page.push((index + 1, text, chars));
    }
    let no_text = total.saturating_sub(text_pages);
    if text_pages == 0 {
        return format!(
            "[attachment: {filename}]\n[PDF: {total} стр., текстового слоя нет. Используй platform_pdf_render_pages(path, pages) и посмотри отрендеренные страницы через vision.]"
        );
    }
    let mut out = format!(
        "[attachment: {filename}]\n[PDF: {total} стр., с текстом: {text_pages}, без текста: {no_text}. Ниже текстовый слой (до {ATTACHMENT_TEXT_CHARS} символов); для геометрии таблиц вызывай platform_pdf_read(path, pages, geometry: true), для страниц без текста — platform_pdf_render_pages.]\n"
    );
    let mut used = 0usize;
    let mut truncated = false;
    for (page, text, chars) in per_page {
        if chars < 20 {
            continue;
        }
        if used >= ATTACHMENT_TEXT_CHARS {
            truncated = true;
            break;
        }
        let remaining = ATTACHMENT_TEXT_CHARS - used;
        let page_text: String = text.chars().take(remaining).collect();
        let taken = page_text.chars().count();
        if taken < text.chars().count() {
            truncated = true;
        }
        out.push_str(&format!("\n--- page {page} ---\n{page_text}\n"));
        used += taken;
        if truncated {
            break;
        }
    }
    if truncated {
        out.push_str(&format!(
            "\n[текст PDF обрезан до {ATTACHMENT_TEXT_CHARS} символов; оставшиеся страницы читай через platform_pdf_read(path, pages)]\n"
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a tiny valid PDF with one or more pages; empty text means a blank (scan-like) page.
    fn make_pdf(pages: &[&str]) -> Vec<u8> {
        let mut objects: Vec<Vec<u8>> = Vec::new();
        let font_id = 3 + pages.len() * 2;
        let kids: Vec<String> = (0..pages.len())
            .map(|index| format!("{} 0 R", 3 + index * 2))
            .collect();
        objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
        objects.push(format!("<< /Type /Pages /Kids [{}] /Count {} >>", kids.join(" "), pages.len()).into_bytes());
        for (index, text) in pages.iter().enumerate() {
            let page_id = 3 + index * 2;
            let content_id = page_id + 1;
            objects.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Resources << /Font << /F1 {font_id} 0 R >> >> /Contents {content_id} 0 R >>").into_bytes());
            let stream = if text.is_empty() {
                String::new()
            } else {
                format!("BT /F1 12 Tf 72 720 Td ({}) Tj ET", text.replace('(', "\\(").replace(')', "\\)"))
            };
            objects.push(format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()).into_bytes());
        }
        objects.push(b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec());
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = vec![0usize];
        for (index, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in offsets.iter().skip(1) {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
        out
    }

    fn workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eco-pdf-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn info_read_and_geometry_work_for_text_pages() {
        let dir = workspace("text");
        fs::write(
            dir.join("doc.pdf"),
            make_pdf(&["Hello PDF table with compound tariff fields"]),
        )
        .unwrap();
        let info = call(&dir, "pdf_info", &json!({ "path": "doc.pdf" })).unwrap();
        assert_eq!(info["pages"], 1);
        assert_eq!(info["text_pages"], 1);
        assert_eq!(info["pages_without_text"], 0);
        assert_eq!(info["page_sizes"][0]["width_pt"], 595.0);

        let read = call(&dir, "pdf_read", &json!({ "path": "doc.pdf", "geometry": true })).unwrap();
        assert!(read["pages"][0]["text"]
            .as_str()
            .unwrap()
            .contains("compound tariff fields"));
        assert_eq!(read["pages"][0]["has_text"], true);
        let glyphs = read["pages"][0]["glyphs"].as_array().unwrap();
        assert!(glyphs.len() >= 10);
        assert_eq!(glyphs[0].as_array().unwrap().len(), 6);
        assert_eq!(read["truncated"], false);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn blank_page_is_marked_for_vision_and_rendered_to_cached_png() {
        let dir = workspace("scan");
        fs::write(dir.join("scan.pdf"), make_pdf(&["", ""])).unwrap();
        let info = call(&dir, "pdf_info", &json!({ "path": "scan.pdf" })).unwrap();
        assert_eq!(info["pages"], 2);
        assert_eq!(info["needs_vision_pages"], json!([1, 2]));
        let read = call(&dir, "pdf_read", &json!({ "path": "scan.pdf", "pages": "1" })).unwrap();
        assert_eq!(read["pages"][0]["needs_vision"], true);
        assert_eq!(read["pages"][0]["text"], "");

        let rendered = call(&dir, "pdf_render_pages", &json!({ "path": "scan.pdf", "pages": "1", "dpi": 72 })).unwrap();
        let content = rendered["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["mimeType"], "image/png");
        let png = base64::engine::general_purpose::STANDARD
            .decode(content[1]["data"].as_str().unwrap())
            .unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 595);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 842);
        let cache = dir.join(".platform").join("pdf-cache");
        let cached: Vec<_> = fs::read_dir(fs::read_dir(&cache).unwrap().next().unwrap().unwrap().path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .collect();
        assert!(cached.contains(&"page-0001-72dpi.png".to_string()));

        let again = call(&dir, "pdf_render_pages", &json!({ "path": "scan.pdf", "pages": [1] })).unwrap();
        // Different DPI is a different cache entry.
        assert!(again["content"][1]["data"].as_str().unwrap().len() > 100);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_limits_pages_and_rejects_paths_outside_workspace() {
        let dir = workspace("limits");
        fs::write(dir.join("many.pdf"), make_pdf(&["Page one"; 9])).unwrap();
        let pages: Vec<usize> = parse_pages(Some(&json!("1-3")), 9).unwrap();
        assert_eq!(pages, vec![1, 2, 3]);
        assert!(parse_pages(Some(&json!("10")), 9).is_err());
        let error = call(&dir, "pdf_render_pages", &json!({ "path": "many.pdf", "pages": "1-9" })).unwrap_err();
        assert!(error.to_string().contains("too many pages"), "{error}");
        assert!(call(&dir, "pdf_info", &json!({ "path": "../outside.pdf" })).is_err());
        fs::write(dir.join("fake.pdf"), b"not a pdf").unwrap();
        assert!(call(&dir, "pdf_info", &json!({ "path": "fake.pdf" })).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
