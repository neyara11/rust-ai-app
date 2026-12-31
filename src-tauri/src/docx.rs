//! Platform-owned markdown -> Word (.docx) renderer.
//!
//! Writes a small OOXML package directly with the existing `zip` crate. This
//! is a separate platform tool: package-owned office converters are untouched.

use crate::error::{msg, Error, Result};
use regex::Regex;
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const MAX_MARKDOWN_BYTES: u64 = 8 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_IMAGES: usize = 200;
const MAX_IMAGE_INCHES: f64 = 6.2;
const EMU_PER_INCH: f64 = 914_400.0;
const CONTENT_WIDTH_TWIPS: usize = 11906 - 2 * 1134;

const RELS_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const OFFICE_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

#[derive(Debug, Clone)]
pub struct DocxStats {
    pub bytes: usize,
    pub images: usize,
    pub diagrams: usize,
    pub charts: usize,
    pub tables: usize,
    pub paragraphs: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug)]
pub struct RenderedDocx {
    pub bytes: Vec<u8>,
    pub stats: DocxStats,
    pub title: String,
}

/// Renders `source` into an in-memory .docx package. `workspace` is the
/// canonical boundary for relative image paths.
pub fn render(source: &Path, workspace: &Path) -> Result<RenderedDocx> {
    let meta = fs::metadata(source)?;
    if meta.len() > MAX_MARKDOWN_BYTES {
        return msg(format!(
            "markdown is too large to export ({} bytes, limit {MAX_MARKDOWN_BYTES} bytes)",
            meta.len()
        ));
    }
    let bytes = fs::read(source)?;
    let markdown = String::from_utf8(bytes)
        .map_err(|_| Error::Msg("markdown input is not UTF-8 text".to_string()))?;
    let markdown = markdown.strip_prefix('\u{feff}').unwrap_or(&markdown);
    let root = fs::canonicalize(workspace)?;
    let source_dir = source
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.clone());
    let source_dir = fs::canonicalize(&source_dir)?;
    let default_title = source
        .file_stem()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("Document")
        .to_string();
    let mut renderer = Renderer {
        workspace: root,
        source_dir,
        body: String::new(),
        paragraphs: 0,
        tables: 0,
        images: 0,
        diagrams: 0,
        charts: 0,
        warnings: Vec::new(),
        title: None,
        default_title,
        number_seq: None,
        next_num_id: 2,
        numbered_nums: Vec::new(),
        next_rel_id: 3,
        next_doc_pr: 1,
        media: Vec::new(),
        image_rels: Vec::new(),
        image_cache: HashMap::new(),
    };
    renderer.parse(markdown)?;
    renderer.finish()
}

fn inline_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\*\*.+?\*\*|\*[^*]+?\*|`[^`]+?`|\[[^\]]+\]\([^)]+\)").unwrap()
    })
}

fn image_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"^!\[(.*?)\]\((\S+?)(?:\s+"[^"]*")?\)\s*$"#).unwrap())
}

fn heading_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(#{1,6})\s+(.*)$").unwrap())
}

fn bullet_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*[-*]\s+(.*)$").unwrap())
}

fn numbered_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\d+\.\s+(.*)$").unwrap())
}

fn comment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<!--.*?-->").unwrap())
}

fn escape_xml(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            '\u{fffe}' | '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

#[derive(Clone, Copy, Default)]
struct RunStyle {
    bold: bool,
    italic: bool,
    code: bool,
    underline: bool,
    color: Option<&'static str>,
    size: Option<u32>,
}

fn run(text: &str, style: RunStyle) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut props = String::new();
    if style.code {
        props.push_str(
            "<w:rFonts w:ascii=\"Consolas\" w:hAnsi=\"Consolas\" w:cs=\"Consolas\"/>",
        );
    }
    if style.bold {
        props.push_str("<w:b/><w:bCs/>");
    }
    if style.italic {
        props.push_str("<w:i/><w:iCs/>");
    }
    if let Some(color) = style.color {
        props.push_str(&format!("<w:color w:val=\"{color}\"/>"));
    }
    let size = style.size.or(style.code.then_some(18));
    if let Some(size) = size {
        props.push_str(&format!("<w:sz w:val=\"{size}\"/><w:szCs w:val=\"{size}\"/>"));
    }
    if style.underline {
        props.push_str("<w:u w:val=\"single\"/>");
    }
    let mut content = String::new();
    for (line_index, line) in text.split('\n').enumerate() {
        if line_index > 0 {
            content.push_str("<w:br/>");
        }
        for (tab_index, part) in line.split('\t').enumerate() {
            if tab_index > 0 {
                content.push_str("<w:tab/>");
            }
            if !part.is_empty() {
                content.push_str("<w:t xml:space=\"preserve\">");
                content.push_str(&escape_xml(part));
                content.push_str("</w:t>");
            }
        }
    }
    if props.is_empty() {
        format!("<w:r>{content}</w:r>")
    } else {
        format!("<w:r><w:rPr>{props}</w:rPr>{content}</w:r>")
    }
}

fn inline_runs(text: &str) -> String {
    let mut out = String::new();
    let mut last = 0usize;
    for found in inline_re().find_iter(text) {
        if found.start() > last {
            out.push_str(&run(&text[last..found.start()], RunStyle::default()));
        }
        let token = found.as_str();
        if token.len() > 4 && token.starts_with("**") && token.ends_with("**") {
            out.push_str(&run(
                &token[2..token.len() - 2],
                RunStyle {
                    bold: true,
                    ..RunStyle::default()
                },
            ));
        } else if token.len() > 2 && token.starts_with('*') && token.ends_with('*') {
            out.push_str(&run(
                &token[1..token.len() - 1],
                RunStyle {
                    italic: true,
                    ..RunStyle::default()
                },
            ));
        } else if token.len() > 2 && token.starts_with('`') && token.ends_with('`') {
            out.push_str(&run(
                &token[1..token.len() - 1],
                RunStyle {
                    code: true,
                    ..RunStyle::default()
                },
            ));
        } else if token.starts_with('[') && token.ends_with(')') {
            if let Some(mid) = token.find("](") {
                let label = &token[1..mid];
                let url = &token[mid + 2..token.len() - 1];
                out.push_str(&run(
                    label,
                    RunStyle {
                        underline: true,
                        color: Some("0563C1"),
                        ..RunStyle::default()
                    },
                ));
                if !label.trim_end().ends_with(url) {
                    out.push_str(&run(&format!(" ({url})"), RunStyle::default()));
                }
            } else {
                out.push_str(&run(token, RunStyle::default()));
            }
        } else {
            out.push_str(&run(token, RunStyle::default()));
        }
        last = found.end();
    }
    if last < text.len() {
        out.push_str(&run(&text[last..], RunStyle::default()));
    }
    out
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && trimmed.len() >= 3 && chars.all(|c| c == first)
}

fn is_table_separator(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains('-')
        && trimmed.contains('|')
        && trimmed
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn table_cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

struct Media {
    name: String,
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct CachedImage {
    rid: String,
    filename: String,
    width_px: u32,
    height_px: u32,
}

struct ImageInfo {
    ext: &'static str,
    width_px: u32,
    height_px: u32,
}

fn image_info(bytes: &[u8]) -> Result<ImageInfo> {
    if bytes.len() >= 24 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        return image_dimensions("png", width, height);
    }
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let width = u16::from_le_bytes(bytes[6..8].try_into().unwrap()) as u32;
        let height = u16::from_le_bytes(bytes[8..10].try_into().unwrap()) as u32;
        return image_dimensions("gif", width, height);
    }
    if bytes.len() >= 26 && bytes.starts_with(b"BM") {
        let width = i32::from_le_bytes(bytes[18..22].try_into().unwrap());
        let height = i32::from_le_bytes(bytes[22..26].try_into().unwrap());
        if width <= 0 || height == 0 {
            return msg("cannot read BMP image dimensions");
        }
        return image_dimensions("bmp", width as u32, height.unsigned_abs());
    }
    if bytes.len() >= 3 && bytes[0] == 0xff && bytes[1] == 0xd8 && bytes[2] == 0xff {
        let mut index = 2usize;
        while index + 1 < bytes.len() {
            if bytes[index] != 0xff {
                index += 1;
                continue;
            }
            let marker = bytes[index + 1];
            if marker == 0xff {
                index += 1;
                continue;
            }
            if matches!(marker, 0xd8 | 0xd9) {
                index += 2;
                continue;
            }
            if index + 4 > bytes.len() {
                break;
            }
            let length =
                u16::from_be_bytes(bytes[index + 2..index + 4].try_into().unwrap()) as usize;
            if length < 2 {
                break;
            }
            let is_sof = matches!(
                marker,
                0xc0 | 0xc1 | 0xc2 | 0xc3 | 0xc5 | 0xc6 | 0xc7 | 0xc9 | 0xca | 0xcb | 0xcd
                    | 0xce | 0xcf
            );
            if is_sof {
                if length < 7 || index + 9 > bytes.len() {
                    break;
                }
                let height =
                    u16::from_be_bytes(bytes[index + 5..index + 7].try_into().unwrap()) as u32;
                let width =
                    u16::from_be_bytes(bytes[index + 7..index + 9].try_into().unwrap()) as u32;
                return image_dimensions("jpeg", width, height);
            }
            if marker == 0xda || index + 2 + length > bytes.len() {
                break;
            }
            index += 2 + length;
        }
        return msg("cannot read JPEG image dimensions");
    }
    msg("unsupported image format: use PNG, JPEG, GIF, BMP, WebP or SVG")
}

fn image_dimensions(ext: &'static str, width_px: u32, height_px: u32) -> Result<ImageInfo> {
    if width_px == 0 || height_px == 0 {
        return msg("image has zero width or height");
    }
    Ok(ImageInfo {
        ext,
        width_px,
        height_px,
    })
}

fn svg_to_png(bytes: &[u8], raw: &str) -> Result<Vec<u8>> {
    const MAX_SVG_SIDE: u32 = 4096;
    let tree = resvg::usvg::Tree::from_data(bytes, &resvg::usvg::Options::default())
        .map_err(|error| Error::Msg(format!("cannot parse SVG '{raw}': {error}")))?;
    let size = tree.size();
    let width = size.width().ceil().max(1.0) as u32;
    let height = size.height().ceil().max(1.0) as u32;
    let scale = (MAX_SVG_SIDE as f64 / width.max(height).max(1) as f64).min(1.0);
    let target_w = ((width as f64) * scale).round().max(1.0) as u32;
    let target_h = ((height as f64) * scale).round().max(1.0) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(target_w, target_h)
        .ok_or_else(|| Error::Msg(format!("cannot allocate SVG raster for '{raw}'")))?;
    let transform = resvg::tiny_skia::Transform::from_scale(scale as f32, scale as f32);
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap
        .encode_png()
        .map_err(|error| Error::Msg(format!("cannot encode SVG '{raw}': {error}")))
}

fn normalize_image(bytes: Vec<u8>, raw: &str) -> Result<(Vec<u8>, ImageInfo)> {
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        let image = image::load_from_memory_with_format(&bytes, image::ImageFormat::WebP)
            .map_err(|error| Error::Msg(format!("cannot decode WebP '{raw}': {error}")))?;
        let mut out = Cursor::new(Vec::new());
        image
            .write_to(&mut out, image::ImageFormat::Png)
            .map_err(|error| Error::Msg(format!("cannot convert WebP '{raw}' to PNG: {error}")))?;
        let png = out.into_inner();
        let info = image_info(&png)?;
        return Ok((png, info));
    }
    let sniff = &bytes[..bytes.len().min(2048)];
    let looks_svg = (bytes.starts_with(b"<svg")
        || bytes.starts_with(b"<?xml")
        || sniff.windows(4).any(|window| window == b"<svg"))
        && !bytes.starts_with(&[0x89, b'P', b'N', b'G'])
        && &bytes[..bytes.len().min(3)] != b"\xff\xd8\xff";
    if looks_svg {
        let png = svg_to_png(&bytes, raw)?;
        let info = image_info(&png)?;
        return Ok((png, info));
    }
    let info = image_info(&bytes)?;
    Ok((bytes, info))
}

fn inside(root: &Path, path: &Path) -> bool {
    if path.starts_with(root) {
        return true;
    }
    #[cfg(windows)]
    {
        let root = root.to_string_lossy().to_lowercase();
        let path = path.to_string_lossy().to_lowercase();
        path == root || path.starts_with(&format!("{root}\\"))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

struct Renderer {
    workspace: PathBuf,
    source_dir: PathBuf,
    body: String,
    paragraphs: usize,
    tables: usize,
    images: usize,
    diagrams: usize,
    charts: usize,
    warnings: Vec<String>,
    title: Option<String>,
    default_title: String,
    number_seq: Option<u32>,
    next_num_id: u32,
    numbered_nums: Vec<u32>,
    next_rel_id: u32,
    next_doc_pr: u32,
    media: Vec<Media>,
    image_rels: Vec<(String, String)>,
    image_cache: HashMap<PathBuf, CachedImage>,
}

impl Renderer {
    fn reset_list(&mut self) {
        self.number_seq = None;
    }

    fn paragraph(&mut self, style: Option<&str>, extra_ppr: &str, runs: &str) {
        self.body.push_str("<w:p>");
        if style.is_some() || !extra_ppr.is_empty() {
            self.body.push_str("<w:pPr>");
            if let Some(style) = style {
                self.body
                    .push_str(&format!("<w:pStyle w:val=\"{style}\"/>"));
            }
            self.body.push_str(extra_ppr);
            self.body.push_str("</w:pPr>");
        }
        self.body.push_str(runs);
        self.body.push_str("</w:p>");
        self.paragraphs += 1;
    }

    fn emit_heading(&mut self, level: usize, text: &str) {
        self.reset_list();
        if level == 1 && self.title.is_none() {
            self.title = Some(text.to_string());
        }
        let style = format!("Heading{level}");
        let runs = run(text, RunStyle::default());
        self.paragraph(Some(&style), "", &runs);
    }

    fn emit_code(&mut self, lines: &[&str]) {
        if lines.is_empty() {
            return;
        }
        self.reset_list();
        let text = lines.join("\n");
        let runs = run(
            &text,
            RunStyle {
                code: true,
                ..RunStyle::default()
            },
        );
        self.paragraph(Some("CodeBlock"), "", &runs);
    }

    fn emit_fenced_block(&mut self, language: &str, lines: &[&str]) -> Result<()> {
        let source = lines.join("\n");
        let kind = if language == "mermaid" {
            "mermaid"
        } else if language == "chart" || language == "chartjs" || language == "chart.js" {
            "chart"
        } else {
            self.emit_code(lines);
            return Ok(());
        };
        let rendered = if kind == "mermaid" {
            crate::diagram::render_mermaid_png(&source)
        } else {
            crate::diagram::render_chart_png(&source)
        };
        match rendered {
            Ok(png) => {
                let alt = if kind == "mermaid" {
                    self.diagrams += 1;
                    "Схема Mermaid"
                } else {
                    self.charts += 1;
                    "График"
                };
                if let Err(error) = self.emit_generated_image(alt, png) {
                    if kind == "mermaid" {
                        self.diagrams = self.diagrams.saturating_sub(1);
                    } else {
                        self.charts = self.charts.saturating_sub(1);
                    }
                    self.warnings.push(format!(
                        "{kind}: не удалось вставить изображение ({error}); исходный код оставлен в документе"
                    ));
                    self.emit_diagram_fallback_note(kind, &format!("не удалось вставить изображение: {error}"));
                    self.emit_code(lines);
                }
            }
            Err(error) => {
                self.warnings.push(format!(
                    "{kind}: {error}; исходный код оставлен в документе"
                ));
                self.emit_diagram_fallback_note(kind, &error);
                self.emit_code(lines);
            }
        }
        Ok(())
    }

    fn emit_diagram_fallback_note(&mut self, kind: &str, reason: &str) {
        let label = if kind == "mermaid" { "Mermaid-схема" } else { "График" };
        let text = format!(
            "{label} не отрендерен — ниже приведён исходный код. {reason}",
        );
        self.paragraph(
            Some("Normal"),
            "",
            &run(
                &text,
                RunStyle {
                    italic: true,
                    ..RunStyle::default()
                },
            ),
        );
    }

    fn emit_list_item(&mut self, numbered: bool, runs: &str) {
        let num_id = if numbered {
            match self.number_seq {
                Some(id) => id,
                None => {
                    let id = self.next_num_id;
                    self.next_num_id += 1;
                    self.number_seq = Some(id);
                    self.numbered_nums.push(id);
                    id
                }
            }
        } else {
            self.reset_list();
            1
        };
        let numpr = format!(
            "<w:numPr><w:ilvl w:val=\"0\"/><w:numId w:val=\"{num_id}\"/></w:numPr>"
        );
        self.paragraph(Some("ListParagraph"), &numpr, runs);
    }

    fn emit_table(&mut self, header: &[String], rows: &[Vec<String>]) {
        self.reset_list();
        let cols = header.len().max(1);
        let base = CONTENT_WIDTH_TWIPS / cols;
        let remainder = CONTENT_WIDTH_TWIPS - base * cols;
        let mut grid = String::new();
        for index in 0..cols {
            let width = base + if index == cols - 1 { remainder } else { 0 };
            grid.push_str(&format!("<w:gridCol w:w=\"{width}\"/>"));
        }
        let mut table = String::new();
        table.push_str("<w:tbl><w:tblPr><w:tblStyle w:val=\"TableGrid\"/><w:tblW w:w=\"0\" w:type=\"auto\"/><w:tblBorders>");
        for side in ["top", "left", "bottom", "right", "insideH", "insideV"] {
            table.push_str(&format!(
                "<w:{side} w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"auto\"/>"
            ));
        }
        table.push_str("</w:tblBorders><w:tblCellMar><w:top w:w=\"0\" w:type=\"dxa\"/><w:left w:w=\"108\" w:type=\"dxa\"/><w:bottom w:w=\"0\" w:type=\"dxa\"/><w:right w:w=\"108\" w:type=\"dxa\"/></w:tblCellMar><w:tblLook w:val=\"04A0\" w:firstRow=\"1\" w:lastRow=\"0\" w:firstColumn=\"1\" w:lastColumn=\"0\" w:noHBand=\"0\" w:noVBand=\"1\"/></w:tblPr>");
        table.push_str(&format!("<w:tblGrid>{grid}</w:tblGrid>"));
        let mut push_row = |cells: &[String], is_header: bool| {
            table.push_str("<w:tr>");
            if is_header {
                table.push_str("<w:trPr><w:tblHeader/></w:trPr>");
            }
            for index in 0..cols {
                let width = base + if index == cols - 1 { remainder } else { 0 };
                let text = cells.get(index).map(String::as_str).unwrap_or("");
                table.push_str("<w:tc><w:tcPr>");
                table.push_str(&format!("<w:tcW w:w=\"{width}\" w:type=\"dxa\"/>"));
                if is_header {
                    table.push_str("<w:shd w:val=\"clear\" w:color=\"auto\" w:fill=\"D9E2F3\"/>");
                }
                table.push_str("</w:tcPr><w:p><w:pPr><w:spacing w:after=\"0\" w:line=\"240\" w:lineRule=\"auto\"/></w:pPr>");
                table.push_str(&run(
                    text,
                    RunStyle {
                        bold: is_header,
                        ..RunStyle::default()
                    },
                ));
                table.push_str("</w:p></w:tc>");
            }
            table.push_str("</w:tr>");
        };
        push_row(header, true);
        for row in rows {
            push_row(row, false);
        }
        table.push_str("</w:tbl>");
        self.body.push_str(&table);
        self.body.push_str("<w:p/>");
        self.tables += 1;
    }

    fn load_image(&mut self, raw: &str) -> Result<CachedImage> {
        if raw.is_empty() {
            return msg("image path is empty");
        }
        let relative = Path::new(raw);
        let bytes = raw.as_bytes();
        let drive_absolute =
            bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        if relative.is_absolute()
            || raw.starts_with('/')
            || raw.starts_with('\\')
            || drive_absolute
        {
            return msg(format!("absolute image paths are not allowed: {raw}"));
        }
        let candidate = self.source_dir.join(relative);
        let path = fs::canonicalize(&candidate)
            .map_err(|_| Error::Msg(format!("image not found: {raw}")))?;
        if !inside(&self.workspace, &path) {
            return msg(format!("image path escapes the workspace: {raw}"));
        }
        if let Some(cached) = self.image_cache.get(&path) {
            return Ok(cached.clone());
        }
        if !path.is_file() {
            return msg(format!("image not found: {raw}"));
        }
        let length = fs::metadata(&path)?.len();
        if length > MAX_IMAGE_BYTES {
            return msg(format!(
                "image '{raw}' is too large ({length} bytes, limit {MAX_IMAGE_BYTES} bytes)"
            ));
        }
        let raw_bytes = fs::read(&path)?;
        let (bytes, info) = normalize_image(raw_bytes, raw)?;
        let cached = self.store_media(bytes, info);
        self.image_cache.insert(path, cached.clone());
        Ok(cached)
    }

    fn store_media(&mut self, bytes: Vec<u8>, info: ImageInfo) -> CachedImage {
        let index = self.media.len() + 1;
        let filename = format!("image{index}.{}", info.ext);
        let rid = format!("rId{}", self.next_rel_id);
        self.next_rel_id += 1;
        self.media.push(Media {
            name: filename.clone(),
            bytes,
        });
        self.image_rels
            .push((rid.clone(), format!("media/{filename}")));
        let cached = CachedImage {
            rid,
            filename,
            width_px: info.width_px,
            height_px: info.height_px,
        };
        cached
    }

    fn emit_generated_image(&mut self, alt: &str, png: Vec<u8>) -> Result<()> {
        self.reset_list();
        if self.images >= MAX_IMAGES {
            return msg(format!("too many images in document (limit {MAX_IMAGES})"));
        }
        if png.len() as u64 > MAX_IMAGE_BYTES {
            return msg(format!(
                "rendered diagram is too large ({} bytes, limit {MAX_IMAGE_BYTES} bytes)",
                png.len()
            ));
        }
        let info = image_info(&png)?;
        let image = self.store_media(png, info);
        self.emit_image_drawing(&image, alt)?;
        self.images += 1;
        Ok(())
    }

    fn emit_image(&mut self, alt: &str, raw: &str) -> Result<()> {
        self.reset_list();
        if self.images >= MAX_IMAGES {
            return msg(format!("too many images in document (limit {MAX_IMAGES})"));
        }
        let image = self.load_image(raw)?;
        self.emit_image_drawing(&image, alt)?;
        self.images += 1;
        Ok(())
    }

    fn emit_image_drawing(&mut self, image: &CachedImage, alt: &str) -> Result<()> {
        let natural_width = image.width_px as f64 / 96.0;
        let width_inches = natural_width.min(MAX_IMAGE_INCHES);
        let cx = (width_inches * EMU_PER_INCH).round().max(1.0) as u64;
        let cy = ((cx as f64) * image.height_px as f64 / image.width_px as f64)
            .round()
            .max(1.0) as u64;
        let doc_pr = self.next_doc_pr;
        self.next_doc_pr += 1;
        let alt_attr = escape_xml(alt);
        let drawing = format!(
            "<w:r><w:drawing><wp:inline distT=\"0\" distB=\"0\" distL=\"0\" distR=\"0\"><wp:extent cx=\"{cx}\" cy=\"{cy}\"/><wp:effectExtent l=\"0\" t=\"0\" r=\"0\" b=\"0\"/><wp:docPr id=\"{doc_pr}\" name=\"Picture {doc_pr}\" descr=\"{alt_attr}\"/><wp:cNvGraphicFramePr><a:graphicFrameLocks noChangeAspect=\"1\"/></wp:cNvGraphicFramePr><a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/picture\"><pic:pic><pic:nvPicPr><pic:cNvPr id=\"{doc_pr}\" name=\"{}\" descr=\"{alt_attr}\"/><pic:cNvPicPr/></pic:nvPicPr><pic:blipFill><a:blip r:embed=\"{}\"/><a:stretch><a:fillRect/></a:stretch></pic:blipFill><pic:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{cx}\" cy=\"{cy}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></pic:spPr></pic:pic></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>",
            escape_xml(&image.filename),
            image.rid
        );
        self.paragraph(Some("Normal"), "<w:jc w:val=\"center\"/>", &drawing);
        if !alt.is_empty() {
            let lower = alt.to_lowercase();
            if lower != "изображение" && lower != "image" {
                let caption = run(
                    alt,
                    RunStyle {
                        italic: true,
                        size: Some(18),
                        ..RunStyle::default()
                    },
                );
                self.paragraph(Some("Normal"), "<w:jc w:val=\"center\"/>", &caption);
            }
        }
        Ok(())
    }

    fn parse(&mut self, markdown: &str) -> Result<()> {
        let cleaned = comment_re().replace_all(markdown, "");
        let normalized = cleaned.replace("\r\n", "\n").replace('\r', "\n");
        let lines: Vec<&str> = normalized.split('\n').collect();
        let mut index = 0usize;
        let mut in_code = false;
        let mut code_lines: Vec<&str> = Vec::new();
        let mut code_language = String::new();
        while index < lines.len() {
            let line = lines[index];
            if line.trim_start().starts_with("```") {
                if in_code {
                    self.emit_fenced_block(&code_language, &code_lines)?;
                    code_lines.clear();
                    code_language.clear();
                    in_code = false;
                } else {
                    in_code = true;
                    code_language = line
                        .trim_start()
                        .trim_start_matches("```")
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    self.reset_list();
                }
                index += 1;
                continue;
            }
            if in_code {
                code_lines.push(line);
                index += 1;
                continue;
            }
            let trimmed = line.trim();
            if let Some(captures) = image_re().captures(trimmed) {
                let alt = captures.get(1).map(|m| m.as_str()).unwrap_or("");
                let raw = captures.get(2).map(|m| m.as_str()).unwrap_or("");
                self.emit_image(alt, raw)?;
                index += 1;
                continue;
            }
            if trimmed.starts_with('|')
                && index + 1 < lines.len()
                && is_table_separator(lines[index + 1])
            {
                let header = table_cells(line);
                let mut rows = Vec::new();
                index += 2;
                while index < lines.len() && lines[index].trim_start().starts_with('|') {
                    rows.push(table_cells(lines[index]));
                    index += 1;
                }
                self.emit_table(&header, &rows);
                continue;
            }
            if trimmed.is_empty() {
                index += 1;
                continue;
            }
            if is_horizontal_rule(line) {
                self.reset_list();
                index += 1;
                continue;
            }
            if let Some(captures) = heading_re().captures(line) {
                let level = captures.get(1).map(|m| m.as_str().len()).unwrap_or(1);
                let text = captures.get(2).map(|m| m.as_str().trim()).unwrap_or("");
                self.emit_heading(level, text);
                index += 1;
                continue;
            }
            if let Some(captures) = bullet_re().captures(line) {
                let runs = inline_runs(captures.get(1).map(|m| m.as_str()).unwrap_or(""));
                self.emit_list_item(false, &runs);
                index += 1;
                continue;
            }
            if let Some(captures) = numbered_re().captures(line) {
                let runs = inline_runs(captures.get(1).map(|m| m.as_str()).unwrap_or(""));
                self.emit_list_item(true, &runs);
                index += 1;
                continue;
            }
            if let Some(rest) = line.trim_start().strip_prefix("> ") {
                self.reset_list();
                let runs = inline_runs(rest);
                self.paragraph(Some("Quote"), "", &runs);
                index += 1;
                continue;
            }
            self.reset_list();
            let runs = inline_runs(line);
            self.paragraph(Some("Normal"), "", &runs);
            index += 1;
        }
        if in_code && !code_lines.is_empty() {
            self.emit_code(&code_lines);
        }
        Ok(())
    }

    fn finish(self) -> Result<RenderedDocx> {
        let title = self
            .title
            .clone()
            .unwrap_or_else(|| self.default_title.clone());
        let mut document = String::from(DOCUMENT_HEAD);
        document.push_str(&self.body);
        document.push_str(SECTION);
        let numbering = build_numbering(&self.numbered_nums);
        let mut rels = String::from("<Relationships xmlns=\"");
        rels.push_str(RELS_NS);
        rels.push_str("\"><Relationship Id=\"rId1\" Type=\"");
        rels.push_str(OFFICE_REL);
        rels.push_str("/styles\" Target=\"styles.xml\"/><Relationship Id=\"rId2\" Type=\"");
        rels.push_str(OFFICE_REL);
        rels.push_str("/numbering\" Target=\"numbering.xml\"/>");
        for (rid, target) in &self.image_rels {
            rels.push_str(&format!(
                "<Relationship Id=\"{rid}\" Type=\"{OFFICE_REL}/image\" Target=\"{target}\"/>"
            ));
        }
        rels.push_str("</Relationships>");
        let now = chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let core = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" xmlns:dc=\"http://purl.org/dc/elements/1.1/\" xmlns:dcterms=\"http://purl.org/dc/terms/\" xmlns:dcmitype=\"http://purl.org/dc/dcmitype/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><dc:title>{}</dc:title><dc:creator>ECO AIOps</dc:creator><cp:lastModifiedBy>ECO AIOps</cp:lastModifiedBy><dcterms:created xsi:type=\"dcterms:W3CDTF\">{now}</dcterms:created><dcterms:modified xsi:type=\"dcterms:W3CDTF\">{now}</dcterms:modified></cp:coreProperties>",
            escape_xml(&title)
        );
        let cursor = Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(cursor);
        add_file(&mut zip, "[Content_Types].xml", CONTENT_TYPES.as_bytes())?;
        add_file(&mut zip, "_rels/.rels", ROOT_RELS.as_bytes())?;
        add_file(&mut zip, "docProps/core.xml", core.as_bytes())?;
        add_file(&mut zip, "docProps/app.xml", APP_PROPS.as_bytes())?;
        add_file(&mut zip, "word/document.xml", document.as_bytes())?;
        add_file(&mut zip, "word/styles.xml", STYLES.as_bytes())?;
        add_file(&mut zip, "word/numbering.xml", numbering.as_bytes())?;
        add_file(&mut zip, "word/_rels/document.xml.rels", rels.as_bytes())?;
        for media in &self.media {
            add_file(
                &mut zip,
                &format!("word/media/{}", media.name),
                &media.bytes,
            )?;
        }
        let bytes = zip.finish()?.into_inner();
        let length = bytes.len();
        let stats = DocxStats {
            bytes: length,
            images: self.images,
            diagrams: self.diagrams,
            charts: self.charts,
            tables: self.tables,
            paragraphs: self.paragraphs,
            warnings: self.warnings,
        };
        Ok(RenderedDocx {
            bytes,
            stats,
            title,
        })
    }
}

fn add_file(zip: &mut zip::ZipWriter<Cursor<Vec<u8>>>, name: &str, bytes: &[u8]) -> Result<()> {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(name, options)?;
    zip.write_all(bytes)?;
    Ok(())
}

fn build_numbering(numbered_nums: &[u32]) -> String {
    let mut out = String::from(NUMBERING_ABSTRACT);
    out.push_str("<w:num w:numId=\"1\"><w:abstractNumId w:val=\"0\"/></w:num>");
    for id in numbered_nums {
        out.push_str(&format!(
            "<w:num w:numId=\"{id}\"><w:abstractNumId w:val=\"1\"/><w:lvlOverride w:ilvl=\"0\"><w:startOverride w:val=\"1\"/></w:lvlOverride></w:num>"
        ));
    }
    out.push_str("</w:numbering>");
    out
}

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Default Extension="png" ContentType="image/png"/><Default Extension="jpeg" ContentType="image/jpeg"/><Default Extension="gif" ContentType="image/gif"/><Default Extension="bmp" ContentType="image/bmp"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/><Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/><Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/><Override PartName="/docProps/app.xml" ContentType="application/vnd.openxmlformats-officedocument.extended-properties+xml"/></Types>"#;

const ROOT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties" Target="docProps/app.xml"/></Relationships>"#;

const APP_PROPS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties" xmlns:vt="http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes"><Application>ECO AIOps</Application></Properties>"#;

const DOCUMENT_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture"><w:body>"#;

const SECTION: &str = r#"<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134" w:header="720" w:footer="720" w:gutter="0"/><w:cols w:space="720"/><w:docGrid w:linePitch="360"/></w:sectPr></w:body></w:document>"#;

const NUMBERING_ABSTRACT: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:abstractNum w:abstractNumId="0"><w:multiLevelType w:val="singleLevel"/><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="bullet"/><w:lvlText w:val="&#xF0B7;"/><w:lvlJc w:val="left"/><w:pPr><w:tabs><w:tab w:val="num" w:pos="720"/></w:tabs><w:ind w:left="720" w:hanging="360"/></w:pPr><w:rPr><w:rFonts w:ascii="Symbol" w:hAnsi="Symbol" w:hint="default"/></w:rPr></w:lvl></w:abstractNum><w:abstractNum w:abstractNumId="1"><w:multiLevelType w:val="singleLevel"/><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/><w:lvlText w:val="%1."/><w:lvlJc w:val="left"/><w:pPr><w:tabs><w:tab w:val="num" w:pos="720"/></w:tabs><w:ind w:left="720" w:hanging="360"/></w:pPr></w:lvl></w:abstractNum>"#;

const STYLES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:sz w:val="22"/><w:szCs w:val="22"/><w:lang w:val="ru-RU" w:eastAsia="ru-RU" w:bidi="ar-SA"/></w:rPr></w:rPrDefault><w:pPrDefault><w:pPr><w:spacing w:after="200" w:line="276" w:lineRule="auto"/></w:pPr></w:pPrDefault></w:docDefaults><w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/><w:qFormat/><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:sz w:val="22"/><w:szCs w:val="22"/></w:rPr></w:style><w:style w:type="character" w:default="1" w:styleId="DefaultParagraphFont"><w:name w:val="Default Paragraph Font"/><w:uiPriority w:val="1"/><w:semiHidden/><w:unhideWhenUsed/></w:style><w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:uiPriority w:val="9"/><w:qFormat/><w:pPr><w:keepNext/><w:keepLines/><w:spacing w:before="360" w:after="120"/><w:outlineLvl w:val="0"/></w:pPr><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:b/><w:bCs/><w:color w:val="2F5496"/><w:sz w:val="32"/><w:szCs w:val="32"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:uiPriority w:val="9"/><w:qFormat/><w:pPr><w:keepNext/><w:keepLines/><w:spacing w:before="280" w:after="100"/><w:outlineLvl w:val="1"/></w:pPr><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:b/><w:bCs/><w:color w:val="2F5496"/><w:sz w:val="26"/><w:szCs w:val="26"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading3"><w:name w:val="heading 3"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:uiPriority w:val="9"/><w:qFormat/><w:pPr><w:keepNext/><w:keepLines/><w:spacing w:before="240" w:after="80"/><w:outlineLvl w:val="2"/></w:pPr><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:b/><w:bCs/><w:color w:val="1F3864"/><w:sz w:val="24"/><w:szCs w:val="24"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading4"><w:name w:val="heading 4"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:uiPriority w:val="9"/><w:qFormat/><w:pPr><w:keepNext/><w:keepLines/><w:spacing w:before="240" w:after="80"/><w:outlineLvl w:val="3"/></w:pPr><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:b/><w:bCs/><w:i/><w:iCs/><w:color w:val="1F3864"/><w:sz w:val="22"/><w:szCs w:val="22"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading5"><w:name w:val="heading 5"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:uiPriority w:val="9"/><w:qFormat/><w:pPr><w:keepNext/><w:keepLines/><w:spacing w:before="240" w:after="80"/><w:outlineLvl w:val="4"/></w:pPr><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:b/><w:bCs/><w:color w:val="1F3864"/><w:sz w:val="22"/><w:szCs w:val="22"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="Heading6"><w:name w:val="heading 6"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:uiPriority w:val="9"/><w:qFormat/><w:pPr><w:keepNext/><w:keepLines/><w:spacing w:before="240" w:after="80"/><w:outlineLvl w:val="5"/></w:pPr><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri" w:eastAsia="Calibri" w:cs="Calibri"/><w:b/><w:bCs/><w:i/><w:iCs/><w:color w:val="1F3864"/><w:sz w:val="22"/><w:szCs w:val="22"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="ListParagraph"><w:name w:val="List Paragraph"/><w:basedOn w:val="Normal"/><w:uiPriority w:val="34"/><w:qFormat/><w:pPr><w:spacing w:after="80"/><w:contextualSpacing/></w:pPr></w:style><w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/><w:basedOn w:val="Normal"/><w:next w:val="Normal"/><w:qFormat/><w:pPr><w:pBdr><w:left w:val="single" w:sz="18" w:space="8" w:color="4472C4"/></w:pBdr><w:spacing w:before="120" w:after="200"/><w:ind w:left="720" w:right="720"/></w:pPr><w:rPr><w:i/><w:iCs/><w:color w:val="404040"/></w:rPr></w:style><w:style w:type="paragraph" w:styleId="CodeBlock"><w:name w:val="Code Block"/><w:basedOn w:val="Normal"/><w:pPr><w:keepLines/><w:spacing w:before="0" w:after="160"/><w:shd w:val="clear" w:color="auto" w:fill="F2F2F2"/></w:pPr><w:rPr><w:rFonts w:ascii="Consolas" w:hAnsi="Consolas" w:cs="Consolas"/><w:sz w:val="18"/><w:szCs w:val="18"/></w:rPr></w:style><w:style w:type="table" w:styleId="TableGrid"><w:name w:val="Table Grid"/><w:uiPriority w:val="59"/><w:qFormat/><w:pPr><w:spacing w:after="0" w:line="240" w:lineRule="auto"/></w:pPr><w:tblPr><w:tblInd w:w="0" w:type="dxa"/><w:tblBorders><w:top w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:left w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:bottom w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:right w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:insideH w:val="single" w:sz="4" w:space="0" w:color="auto"/><w:insideV w:val="single" w:sz="4" w:space="0" w:color="auto"/></w:tblBorders><w:tblCellMar><w:top w:w="0" w:type="dxa"/><w:left w:w="108" w:type="dxa"/><w:bottom w:w="0" w:type="dxa"/><w:right w:w="108" w:type="dxa"/></w:tblCellMar></w:tblPr></w:style></w:styles>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eco-docx-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn render_text(dir: &Path, name: &str, markdown: &str) -> RenderedDocx {
        let path = dir.join(name);
        fs::write(&path, markdown).unwrap();
        render(&path, dir).unwrap()
    }

    fn part(rendered: &RenderedDocx, name: &str) -> String {
        let mut archive = zip::ZipArchive::new(Cursor::new(rendered.bytes.clone())).unwrap();
        let mut entry = archive.by_name(name).unwrap();
        let mut text = String::new();
        entry.read_to_string(&mut text).unwrap();
        text
    }

    fn assert_xml(text: &str) {
        let mut reader = quick_xml::Reader::from_str(text);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(error) => panic!("invalid XML: {error}"),
            }
        }
    }

    #[test]
    fn renders_markdown_blocks_and_inline_formatting() {
        let dir = workspace("blocks");
        let markdown = "# Отчёт & план 🚀\n\nАбзац с **жирным**, *курсивом*, `код <x>` и [ссылкой](https://example.com?a=1&b=2).\n\n- пункт один\n- пункт два\n\n1. первый\n\n1. второй\n\n> Цитата\n\n---\n\n```rust\nfn main() {\n    println!(\"привет\");\n}\n```\n\n| Столбец A | Столбец B |\n|---|---|\n| 1 | **не разметка** |\n| только одна |\n";
        let rendered = render_text(&dir, "report.md", markdown);
        assert_eq!(rendered.title, "Отчёт & план 🚀");
        assert_eq!(rendered.stats.tables, 1);
        assert_eq!(rendered.stats.images, 0);
        assert_eq!(rendered.stats.bytes, rendered.bytes.len());
        let document = part(&rendered, "word/document.xml");
        assert_xml(&document);
        assert!(document.contains("w:val=\"Heading1\""));
        assert!(document.contains("Отчёт &amp; план 🚀"));
        assert!(document.contains("<w:b/><w:bCs/>"));
        assert!(document.contains("<w:i/><w:iCs/>"));
        assert!(document.contains("Consolas"));
        assert!(document.contains("код &lt;x&gt;"));
        assert!(document.contains("<w:u w:val=\"single\"/>"));
        assert!(document.contains(" (https://example.com?a=1&amp;b=2)"));
        assert!(document.contains("<w:numId w:val=\"1\"/>"));
        assert!(document.contains("<w:numId w:val=\"2\"/>"));
        assert!(document.contains("w:val=\"Quote\""));
        assert!(document.contains("w:val=\"CodeBlock\""));
        assert!(document.contains("<w:br/>"));
        assert!(document.contains("<w:tbl>"));
        assert!(document.contains("<w:tblHeader/>"));
        assert!(document.contains("Столбец A"));
        assert!(document.contains("**не разметка**"));
        assert!(document.contains("только одна"));
        let numbering = part(&rendered, "word/numbering.xml");
        assert_xml(&numbering);
        assert!(numbering.contains("<w:num w:numId=\"1\">"));
        assert!(numbering.contains("<w:num w:numId=\"2\">"));
        for entry in [
            "[Content_Types].xml",
            "_rels/.rels",
            "docProps/core.xml",
            "docProps/app.xml",
            "word/styles.xml",
            "word/_rels/document.xml.rels",
        ] {
            assert_xml(&part(&rendered, entry));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restarts_numbering_for_a_new_list_and_strips_anchors() {
        let dir = workspace("lists");
        let markdown = "1. один\n2. два\n\nАбзац.\n\n1. снова один\n2. снова два\n\n<!-- id: intro -->\n<!--\nмногострочный комментарий\n-->\nХвост.\n";
        let rendered = render_text(&dir, "lists.md", markdown);
        let document = part(&rendered, "word/document.xml");
        assert!(document.contains("<w:numId w:val=\"2\"/>"));
        assert!(document.contains("<w:numId w:val=\"3\"/>"));
        let numbering = part(&rendered, "word/numbering.xml");
        assert!(numbering.contains("<w:num w:numId=\"3\">"));
        assert!(!document.contains("id: intro"));
        assert!(!document.contains("многострочный"));
        assert!(document.contains("Хвост."));
        assert!(!document.contains("1. один"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn embeds_images_inside_the_workspace_and_keeps_relationships_internal() {
        let dir = workspace("images");
        fs::create_dir_all(dir.join("assets")).unwrap();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        use base64::Engine as _;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(png)
            .unwrap();
        fs::write(dir.join("assets/chart.png"), &bytes).unwrap();
        let rendered = render_text(
            &dir,
            "report.md",
            "# Диаграмма\n\n![Динамика](assets/chart.png)\n\n![Динамика](assets/chart.png)\n\n![image](assets/chart.png)\n",
        );
        assert_eq!(rendered.stats.images, 3);
        let document = part(&rendered, "word/document.xml");
        assert_xml(&document);
        assert!(document.contains("<w:drawing>"));
        assert!(document.contains("r:embed=\"rId3\""));
        assert_eq!(document.matches("<w:drawing>").count(), 3);
        assert_eq!(document.matches("Динамика").count(), 6);
        assert!(document.contains("<wp:extent cx=\"9525\" cy=\"9525\"/>"));
        let rels = part(&rendered, "word/_rels/document.xml.rels");
        assert!(rels.contains("Id=\"rId3\""));
        assert!(rels.contains("Target=\"media/image1.png\""));
        assert!(!rels.contains("TargetMode=\"External\""));
        let mut archive = zip::ZipArchive::new(Cursor::new(rendered.bytes.clone())).unwrap();
        assert!(archive.by_name("word/media/image1.png").is_ok());
        assert_eq!(archive.len(), 9);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_image_paths_outside_the_workspace_and_bad_inputs() {
        let dir = workspace("image-errors");
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("outside.png"), b"not needed").unwrap();
        let source = dir.join("sub/doc.md");
        fs::write(&source, "![x](../outside.png)\n").unwrap();
        let error = render(&dir.join("sub/doc.md"), &dir.join("sub")).unwrap_err();
        assert!(error.to_string().contains("escapes the workspace"));

        fs::write(&source, "![x](missing.png)\n").unwrap();
        assert!(render(&source, &dir)
            .unwrap_err()
            .to_string()
            .contains("not found"));
        fs::write(&source, "![x](C:\\absolute.png)\n").unwrap();
        assert!(render(&source, &dir)
            .unwrap_err()
            .to_string()
            .contains("absolute"));
        fs::write(dir.join("bad.bin"), b"\xff\xfe").unwrap();
        fs::write(&source, "![x](../bad.bin)\n").unwrap();
        assert!(render(&source, &dir)
            .unwrap_err()
            .to_string()
            .contains("unsupported image"));
        fs::write(&source, b"\xff\xfe").unwrap();
        assert!(render(&source, &dir)
            .unwrap_err()
            .to_string()
            .contains("not UTF-8"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_document_and_unclosed_code_are_valid() {
        let dir = workspace("empty");
        let rendered = render_text(&dir, "empty.md", "");
        let document = part(&rendered, "word/document.xml");
        assert_xml(&document);
        assert!(document.contains("<w:sectPr>"));
        assert_eq!(rendered.stats.paragraphs, 0);
        let rendered = render_text(&dir, "code.md", "```\nстрока без закрытия\n");
        let document = part(&rendered, "word/document.xml");
        assert_xml(&document);
        assert!(document.contains("строка без закрытия"));
        assert!(document.contains("w:val=\"CodeBlock\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn renders_mermaid_and_chart_blocks_as_word_media() {
        let dir = workspace("diagrams");
        let markdown = "# Схема и график\n\nДо.\n\n```mermaid\nflowchart LR\n  A[Отчёт] --> B[Word]\n```\n\nМежду.\n\n```chart\n{\"type\":\"bar\",\"title\":\"Продажи\",\"labels\":[\"янв\",\"фев\"],\"datasets\":[{\"label\":\"факт\",\"data\":[1,2]}]}\n```\n\nПосле.\n";
        let rendered = render_text(&dir, "report.md", markdown);
        assert_eq!(rendered.stats.diagrams, 1);
        assert_eq!(rendered.stats.charts, 1);
        assert_eq!(rendered.stats.images, 2);
        assert!(rendered.stats.warnings.is_empty(), "{:?}", rendered.stats.warnings);
        let document = part(&rendered, "word/document.xml");
        assert_xml(&document);
        assert_eq!(document.matches("<w:drawing>").count(), 2);
        assert!(document.contains("Схема Mermaid"));
        assert!(document.contains("График"));
        assert!(!document.contains("flowchart LR"));
        let rels = part(&rendered, "word/_rels/document.xml.rels");
        assert!(rels.contains("Target=\"media/image1.png\""));
        assert!(rels.contains("Target=\"media/image2.png\""));
        let mut archive = zip::ZipArchive::new(Cursor::new(rendered.bytes.clone())).unwrap();
        for name in ["word/media/image1.png", "word/media/image2.png"] {
            let mut entry = archive.by_name(name).unwrap();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G']));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_diagram_falls_back_to_code_with_warning() {
        let dir = workspace("bad-diagrams");
        let markdown = "```chart\n{not valid json\n```\n\n```mermaid\nflowchart LR\n  A --> B\n```\n";
        let rendered = render_text(&dir, "report.md", markdown);
        assert_eq!(rendered.stats.charts, 0);
        assert_eq!(rendered.stats.diagrams, 1);
        assert_eq!(rendered.stats.warnings.len(), 1);
        assert!(rendered.stats.warnings[0].contains("chart"));
        let document = part(&rendered, "word/document.xml");
        assert!(document.contains("не отрендерен"));
        assert!(document.contains("{not valid json"));
        assert!(document.contains("w:val=\"CodeBlock\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn converts_svg_and_webp_images_to_png_media() {
        let dir = workspace("vector-webp");
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="60"><rect width="120" height="60" fill="#4472c4"/><text x="8" y="34" font-size="16" fill="white">Тест</text></svg>"##;
        fs::write(dir.join("diagram.svg"), svg).unwrap();
        let img = image::RgbaImage::from_pixel(20, 10, image::Rgba([200, 40, 40, 255]));
        img.save_with_format(dir.join("photo.webp"), image::ImageFormat::WebP).unwrap();
        let rendered = render_text(
            &dir,
            "report.md",
            "# Медиа\n\n![Вектор](diagram.svg)\n\n![Фото](photo.webp)\n",
        );
        assert_eq!(rendered.stats.images, 2);
        assert!(rendered.stats.warnings.is_empty());
        let rels = part(&rendered, "word/_rels/document.xml.rels");
        assert!(rels.contains("Target=\"media/image1.png\""));
        assert!(rels.contains("Target=\"media/image2.png\""));
        let mut archive = zip::ZipArchive::new(Cursor::new(rendered.bytes.clone())).unwrap();
        let mut image = Vec::new();
        archive.by_name("word/media/image1.png").unwrap().read_to_end(&mut image).unwrap();
        assert_eq!(u32::from_be_bytes(image[16..20].try_into().unwrap()), 120);
        assert_eq!(u32::from_be_bytes(image[20..24].try_into().unwrap()), 60);
        let _ = fs::remove_dir_all(&dir);
    }
}
