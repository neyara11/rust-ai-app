use crate::error::{msg, Error, Result};
use crate::manifest::{self, Manifest, ToolDef};
use crate::mcp::{self, McpSession};
use crate::registry;
use crate::secrets::SecretStore;
use quick_xml::{events::Event, XmlVersion};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Name of the single local MCP server that opencode sees. Every tool the
/// model can call is exposed by the platform gateway under this name.
pub const SERVER_NAME: &str = "platform";

/// Inline cap for text read into the model context (`read_file`, skill read).
/// 256 KiB is roughly 64k tokens, a sensible single-tool share of a 256k-token
/// context window. Larger files are reported as `truncated`.
pub(crate) const MAX_READ_BYTES: usize = 256 * 1024;
/// Default page for text-like reads. Kept below the agent engine's inline
/// tool-output cut (~50k chars) so a page arrives whole; callers page with
/// `offset`/`limit` (bytes) and may ask for up to `MAX_READ_BYTES`.
pub(crate) const READ_PAGE_DEFAULT: usize = 40 * 1024;
/// File and artifact results are already bounded by `MAX_READ_BYTES`; this
/// margin covers the JSON envelope (pretty printing, escaping) so the gateway
/// wrapper does not cut them a second time.
const RESULT_ENVELOPE_MARGIN: usize = 16 * 1024;
const MAX_WRITE_BYTES: usize = 1024 * 1024;
const MAX_LIST_ENTRIES: usize = 200;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PACKAGE_OUTPUT: usize = 64 * 1024;
/// Platform default for one package tool call. A real converter or API client
/// often needs minutes, so the floor is 5 minutes; longer tools declare
/// `tools[].timeout_secs` instead of relying on this value.
const PACKAGE_TOOL_TIMEOUT_SECS: u64 = 300;
/// Hard ceiling for a manifest-declared tool timeout (2 hours).
const MAX_PACKAGE_TOOL_TIMEOUT_SECS: u64 = 7200;
/// Results at least this large are also dumped to the artifact NDJSON.
const DUMP_MIN_BYTES: usize = 8 * 1024;

const FILE_TOOLS: &[&str] = &[
    "list_files",
    "search_files",
    "read_file",
    "write_file",
    "append_file",
    "edit_file",
    "copy_file",
    "delete_file",
    "json_get",
    "csv_read",
    "zip_list",
    "zip_read",
    "markdown_to_docx",
    "pdf_info",
    "pdf_read",
    "pdf_render_pages",
];
/// Platform-owned, read-only access to the app's own artifact dumps, so the
/// agent can read a truncated tool result instead of asking the user to grep
/// the Artifacts panel by hand.
const ARTIFACT_TOOLS: &[&str] = &["artifact_list", "artifact_search", "artifact_read"];
/// Platform-owned, always-on arithmetic. No package files or workspace access.
const CALCULATE_TOOL: &str = "calculate";
/// Platform-owned question form for the operator. Available to every app with a chat.
const ASK_USER_TOOL: &str = "ask_user";
/// Platform-owned fact memory, enabled per app. Scope is bound by the gateway.
const MEMORY_TOOLS: &[&str] = &[
    "memory_save",
    "memory_search",
    "memory_recent",
    "memory_forget",
];

const INSTRUCTIONS: &str = "Р’СЃРµ РёРЅСЃС‚СЂСѓРјРµРЅС‚С‹ РїСЂРѕС…РѕРґСЏС‚ С‡РµСЂРµР· С€Р»СЋР· РїР»Р°С‚С„РѕСЂРјС‹: РІРЅРµ allow-list \
РїСЂРёР»РѕР¶РµРЅРёСЏ РІС‹Р·РѕРІ РЅРµРІРѕР·РјРѕР¶РµРЅ. Р¤Р°Р№Р»РѕРІС‹Рµ РёРЅСЃС‚СЂСѓРјРµРЅС‚С‹ СЂР°Р±РѕС‚Р°СЋС‚ С‚РѕР»СЊРєРѕ РІ СЂР°Р±РѕС‡РµР№ РїР°РїРєРµ \
РїСЂРёР»РѕР¶РµРЅРёСЏ; Р°Р±СЃРѕР»СЋС‚РЅС‹Рµ РїСѓС‚Рё Рё РІС‹С…РѕРґ Р·Р° РЅРµС‘ Р·Р°РїСЂРµС‰РµРЅС‹. Р”Р»СЏ Word РёСЃРїРѕР»СЊР·СѓР№С‚Рµ РёРЅСЃС‚СЂСѓРјРµРЅС‚ \
docx_export СЃ РѕС‚РЅРѕСЃРёС‚РµР»СЊРЅС‹РјРё РїСѓС‚СЏРјРё input Рё output.";

/// opencode normalizes tool names to letters, numbers, `_` and `-`. Do the same
/// so permission entries in the generated config match exactly.
fn env_name_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Platform secrets (the LLM gateway key and remote MCP definitions, which
/// contain bearer tokens) must never be handed to package code.
fn secret_allowed_for_package(value: &str) -> bool {
    !manifest::is_reserved_secret(value)
}

/// Guards against zip bombs and huge Word documents: `word/document.xml` is
/// parsed in memory before the text cap applies.
const MAX_DOCX_XML_BYTES: u64 = 8 * 1024 * 1024;

fn is_docx_path(path: &Path) -> bool {
    path.extension()
        .map(|ext| ext.eq_ignore_ascii_case("docx"))
        .unwrap_or(false)
}

fn is_xlsx_path(path: &Path) -> bool {
    path.extension()
        .map(|ext| ext.eq_ignore_ascii_case("xlsx"))
        .unwrap_or(false)
}

const XLSX_PAGE_ROWS: usize = 200;
const XLSX_MAX_PAGE_ROWS: usize = 500;
const MAX_XLSX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
const XLSX_MAX_COLS: usize = 100;
const XLSX_MAX_ROWS: usize = 100_000;
const XLSX_CELL_CHARS: usize = 4000;

fn truncate_utf8(mut value: String, cap: usize) -> (String, bool) {
    if value.len() <= cap {
        return (value, false);
    }
    let mut end = cap;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    (value, true)
}

/// Extracts plain text from `.docx`: paragraphs become newlines, `<w:tab/>`
/// becomes a tab. Other Office formats are left to package tools. The whole
/// text is returned; paging happens on the extracted text bytes.
fn docx_text(path: &Path) -> Result<String> {
    let file = fs::File::open(path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let entry = archive
        .by_name("word/document.xml")
        .map_err(|_| Error::Msg("not a .docx: missing word/document.xml".to_string()))?;
    if entry.size() > MAX_DOCX_XML_BYTES {
        return msg(".docx is too large to read");
    }
    let mut xml = Vec::new();
    entry
        .take(MAX_DOCX_XML_BYTES + 1)
        .read_to_end(&mut xml)?;
    if xml.len() as u64 > MAX_DOCX_XML_BYTES {
        return msg(".docx is too large to read");
    }
    let xml = String::from_utf8(xml)
        .map_err(|_| Error::Msg(".docx text is not UTF-8".to_string()))?;

    let mut reader = quick_xml::Reader::from_str(&xml);
    let mut out = String::new();
    let mut text_depth = 0usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                if event.name().as_ref() == "w:t" {
                    text_depth += 1;
                }
            }
            Ok(Event::End(event)) => {
                if event.name().as_ref() == "w:t" {
                    text_depth = text_depth.saturating_sub(1);
                }
                if event.name().as_ref() == "w:p" {
                    out.push('\n');
                }
            }
            Ok(Event::Empty(event)) => match event.name().as_ref() {
                "w:tab" => out.push('\t'),
                "w:br" | "w:cr" => out.push('\n'),
                _ => {}
            },
            Ok(Event::Text(text)) if text_depth > 0 => {
                let value = text.xml_content(XmlVersion::Implicit1_0);
                out.push_str(&value);
            }
            Ok(Event::Eof) => break,
            Err(e) => return msg(format!(".docx text is not valid XML: {e}")),
            _ => {}
        }
    }
    Ok(out)
}

fn zip_text(
    archive: &mut zip::ZipArchive<fs::File>,
    name: &str,
) -> Result<Option<String>> {
    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(Error::Zip(e)),
    };
    if entry.size() > MAX_XLSX_ENTRY_BYTES {
        return msg(format!("{name} is too large to read"));
    }
    let mut xml = Vec::new();
    entry
        .take(MAX_XLSX_ENTRY_BYTES + 1)
        .read_to_end(&mut xml)?;
    if xml.len() as u64 > MAX_XLSX_ENTRY_BYTES {
        return msg(format!("{name} is too large to read"));
    }
    String::from_utf8(xml)
        .map(Some)
        .map_err(|_| Error::Msg(format!("{name} is not UTF-8")))
}

fn zip_target(target: &str) -> String {
    let target = target.trim_start_matches('/');
    if target.starts_with("xl/") {
        target.to_string()
    } else {
        format!("xl/{target}")
    }
}

#[derive(Debug, Clone)]
struct XlsxSheet {
    name: String,
    path: String,
}

fn xlsx_sheets(archive: &mut zip::ZipArchive<fs::File>) -> Result<Vec<XlsxSheet>> {
    let Some(workbook) = zip_text(archive, "xl/workbook.xml")? else {
        return msg("not an .xlsx: missing xl/workbook.xml");
    };
    let rels = zip_text(archive, "xl/_rels/workbook.xml.rels")?
        .map(|xml| {
            let mut map = std::collections::HashMap::new();
            let mut reader = quick_xml::Reader::from_str(&xml);
            loop {
                match reader.read_event() {
                    Ok(Event::Start(event)) | Ok(Event::Empty(event))
                        if event.name().as_ref() == "Relationship" =>
                    {
                        let mut id = None;
                        let mut target = None;
                        for attr in event.attributes().flatten() {
                            let key = attr.key.as_ref();
                            let value = attr.normalized_value(XmlVersion::Implicit1_0).unwrap_or_default().into_owned();
                            match key {
                                "Id" => id = Some(value),
                                "Target" => target = Some(value),
                                _ => {}
                            }
                        }
                        if let (Some(id), Some(target)) = (id, target) {
                            map.insert(id, target);
                        }
                    }
                    Ok(Event::Eof) => break,
                    Err(_) => break,
                    _ => {}
                }
            }
            map
        })
        .unwrap_or_default();

    let mut sheets = Vec::new();
    let mut reader = quick_xml::Reader::from_str(&workbook);
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) | Ok(Event::Empty(event))
                if event.name().as_ref() == "sheet" =>
            {
                let mut name = None;
                let mut rel_id = None;
                for attr in event.attributes().flatten() {
                    let key = attr.key.as_ref();
                    let value = attr.normalized_value(XmlVersion::Implicit1_0).unwrap_or_default().into_owned();
                    match key {
                        "name" => name = Some(value),
                        "r:id" | "id" => rel_id = Some(value),
                        _ => {}
                    }
                }
                if let Some(name) = name {
                    let path = rel_id
                        .and_then(|id| rels.get(&id).cloned())
                        .map(|target| zip_target(&target))
                        .unwrap_or_else(|| {
                            format!("xl/worksheets/sheet{}.xml", sheets.len() + 1)
                        });
                    sheets.push(XlsxSheet { name, path });
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return msg(format!(".xlsx workbook XML is invalid: {e}")),
            _ => {}
        }
    }
    if sheets.is_empty() {
        return msg(".xlsx has no sheets");
    }
    Ok(sheets)
}

fn xlsx_shared_strings(archive: &mut zip::ZipArchive<fs::File>) -> Result<Vec<String>> {
    let Some(xml) = zip_text(archive, "xl/sharedStrings.xml")? else {
        return Ok(Vec::new());
    };
    let mut strings = Vec::new();
    let mut reader = quick_xml::Reader::from_str(&xml);
    let mut current: Option<String> = None;
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => match event.name().as_ref() {
                "si" => current = Some(String::new()),
                "t" => in_text = true,
                _ => {}
            },
            Ok(Event::End(event)) => match event.name().as_ref() {
                "si" => strings.push(current.take().unwrap_or_default()),
                "t" => in_text = false,
                _ => {}
            },
            Ok(Event::Text(text)) if in_text && current.is_some() => {
                if let Some(current) = current.as_mut() {
                    current.push_str(&text.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return msg(format!(".xlsx shared strings are invalid: {e}")),
            _ => {}
        }
    }
    Ok(strings)
}

fn column_index(reference: &str) -> Option<usize> {
    let mut value = 0usize;
    let mut seen = false;
    for ch in reference.chars() {
        if ch.is_ascii_alphabetic() {
            seen = true;
            value = value * 26 + (ch.to_ascii_uppercase() as u8 - b'A' + 1) as usize;
        } else {
            break;
        }
    }
    seen.then(|| value.saturating_sub(1))
}

/// Parses one worksheet into a dense grid of string cells. Formulas keep their
/// cached values (Excel does not recalculate them here).
fn xlsx_rows(
    archive: &mut zip::ZipArchive<fs::File>,
    sheet: &XlsxSheet,
    shared: &[String],
) -> Result<Vec<Vec<String>>> {
    let xml = zip_text(archive, &sheet.path)?
        .ok_or_else(|| Error::Msg(format!("missing worksheet {}", sheet.path)))?;
    let mut rows: std::collections::BTreeMap<usize, std::collections::BTreeMap<usize, String>> =
        std::collections::BTreeMap::new();
    let mut reader = quick_xml::Reader::from_str(&xml);
    let mut row_number = 0usize;
    let mut row: std::collections::BTreeMap<usize, String> = std::collections::BTreeMap::new();
    let mut in_row = false;
    let mut cell_col = 0usize;
    let mut cell_type = String::new();
    let mut cell_value = String::new();
    let mut in_value = false;
    let mut in_text = false;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => match event.name().as_ref() {
                "row" => {
                    in_row = true;
                    row_number = event
                        .attributes()
                        .flatten()
                        .find(|attr| attr.key.as_ref() == "r")
                        .and_then(|attr| {
                            attr.normalized_value(XmlVersion::Implicit1_0)
                                .ok()
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .map(|value| value.saturating_sub(1))
                        .unwrap_or(row_number);
                    row = std::collections::BTreeMap::new();
                }
                "c" => {
                    cell_col = event
                        .attributes()
                        .flatten()
                        .find(|attr| attr.key.as_ref() == "r")
                        .and_then(|attr| attr.normalized_value(XmlVersion::Implicit1_0).ok())
                        .and_then(|value| column_index(&value))
                        .unwrap_or(cell_col);
                    cell_type = event
                        .attributes()
                        .flatten()
                        .find(|attr| attr.key.as_ref() == "t")
                        .and_then(|attr| attr.normalized_value(XmlVersion::Implicit1_0).ok())
                        .map(|value| value.into_owned())
                        .unwrap_or_default();
                    cell_value.clear();
                }
                "v" => in_value = true,
                "t" => in_text = true,
                _ => {}
            },
            Ok(Event::End(event)) => match event.name().as_ref() {
                "row" => {
                    if rows.len() >= XLSX_MAX_ROWS {
                        return msg(".xlsx has too many rows to read");
                    }
                    rows.insert(row_number, std::mem::take(&mut row));
                    row_number = row_number.saturating_add(1);
                    in_row = false;
                }
                "c" => {
                    let value = match cell_type.as_str() {
                        "s" => cell_value
                            .trim()
                            .parse::<usize>()
                            .ok()
                            .and_then(|index| shared.get(index).cloned())
                            .unwrap_or_default(),
                        "b" => {
                            if cell_value.trim() == "1" {
                                "true".to_string()
                            } else {
                                "false".to_string()
                            }
                        }
                        _ => cell_value.clone(),
                    };
                    let value: String = value
                        .chars()
                        .map(|ch| if ch == '\t' || ch == '\r' || ch == '\n' { ' ' } else { ch })
                        .take(XLSX_CELL_CHARS)
                        .collect();
                    if in_row {
                        row.insert(cell_col, value);
                    }
                    cell_col = cell_col.saturating_add(1);
                }
                "v" => in_value = false,
                "t" => in_text = false,
                _ => {}
            },
            Ok(Event::Text(text)) if in_value || in_text => {
                cell_value.push_str(&text.xml_content(XmlVersion::Implicit1_0));
            }
            Ok(Event::Eof) => break,
            Err(e) => return msg(format!(".xlsx sheet XML is invalid: {e}")),
            _ => {}
        }
    }

    let Some(max_row) = rows.keys().next_back().copied() else {
        return Ok(Vec::new());
    };
    let mut max_col = 0usize;
    for cells in rows.values() {
        if let Some(col) = cells.keys().next_back() {
            max_col = max_col.max(*col);
        }
    }
    let max_col = max_col.min(XLSX_MAX_COLS.saturating_sub(1));
    let mut grid = Vec::with_capacity(max_row + 1);
    for index in 0..=max_row {
        let cells = rows.remove(&index).unwrap_or_default();
        let mut line = vec![String::new(); max_col + 1];
        for (col, value) in cells {
            if col <= max_col {
                line[col] = value;
            }
        }
        grid.push(line);
    }
    Ok(grid)
}

fn xlsx_page(
    raw: &str,
    sheet: &str,
    sheets: &[XlsxSheet],
    rows: &[Vec<String>],
    args: &Value,
) -> Value {
    let offset = args
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(XLSX_PAGE_ROWS as u64)
        .clamp(1, XLSX_MAX_PAGE_ROWS as u64) as usize;

    let headers = rows.first().cloned().unwrap_or_default();
    let data = if rows.len() > 1 { &rows[1..] } else { &[] };
    let total_rows = data.len();
    let total_cols = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    let offset = offset.min(total_rows);
    let mut header_cells = headers;
    header_cells.resize(total_cols, String::new());
    let mut text = format!(
        "#\t{}",
        header_cells
            .iter()
            .map(|value| value.replace('\t', " "))
            .collect::<Vec<_>>()
            .join("\t")
    );
    let mut emitted = 0usize;
    let mut truncated = false;
    for (index, row) in data.iter().skip(offset).take(limit).enumerate() {
        let excel_row = offset + index + 2;
        let mut line = format!("\n{excel_row}");
        for value in row {
            line.push('\t');
            line.push_str(&value.replace('\t', " "));
        }
        if !text.is_empty() && text.len() + line.len() > MAX_READ_BYTES {
            truncated = true;
            break;
        }
        text.push_str(&line);
        emitted += 1;
    }
    let (text, cut) = truncate_utf8(text, MAX_READ_BYTES);
    truncated = truncated || cut;
    let next_offset = offset + emitted;
    json!({
        "path": raw,
        "format": "xlsx",
        "sheet": sheet,
        "sheets": sheets.iter().map(|sheet| sheet.name.clone()).collect::<Vec<_>>(),
        "offset": offset,
        "limit": limit,
        "next_offset": next_offset,
        "eof": next_offset >= total_rows,
        "total_rows": total_rows,
        "total_cols": total_cols,
        "truncated": truncated,
        "text": text
    })
}

/// Decodes at most `cap` bytes of UTF-8 text. A cut inside a multi-byte
/// character shortens the text to the last full character instead of failing;
/// genuinely invalid UTF-8 is still an error.
fn utf8_prefix(bytes: &[u8], cap: usize) -> Result<String> {
    let end = cap.min(bytes.len());
    match std::str::from_utf8(&bytes[..end]) {
        Ok(text) => Ok(text.to_string()),
        Err(e) if e.error_len().is_none() => {
            Ok(String::from_utf8_lossy(&bytes[..e.valid_up_to()]).into_owned())
        }
        Err(_) => msg("file is not UTF-8 text"),
    }
}

/// Byte paging for text-like content: `offset` and `limit` are bytes, and a
/// page never starts or ends inside a multi-byte character.
pub(crate) fn page_offset_limit(args: &Value) -> (u64, usize) {
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(READ_PAGE_DEFAULT as u64)
        .clamp(1, MAX_READ_BYTES as u64) as usize;
    (offset, limit)
}

/// Cuts one page out of `window`, which must hold bytes starting at `offset`.
/// Returns the page text and the absolute offset to continue from. If `offset`
/// lands inside a character, the partial character is skipped.
pub(crate) fn utf8_page(window: &[u8], offset: u64, size: u64, limit: usize) -> Result<(String, u64)> {
    if offset > size {
        return msg(format!("offset {offset} is beyond the content size {size}"));
    }
    let mut skip = 0usize;
    while skip < window.len() && skip < 4 && window[skip] & 0xC0 == 0x80 {
        skip += 1;
    }
    let text = utf8_prefix(&window[skip..], limit)?;
    let next = offset
        .saturating_add(skip as u64)
        .saturating_add(text.len() as u64);
    Ok((text, next))
}

/// Reads `limit + 4` bytes starting at `offset` (the extra bytes cover a
/// character split across the page boundary) together with the file size.
fn read_text_window(path: &Path, offset: u64, limit: usize) -> Result<(Vec<u8>, u64)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    if offset > size {
        return msg(format!("offset {offset} is beyond the file size {size}"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut window = Vec::new();
    file.take(limit as u64 + 4).read_to_end(&mut window)?;
    Ok((window, size))
}

fn secret_name_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

pub fn normalize_tool_name(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn has_file_scope(app: &Manifest) -> bool {
    app.capabilities
        .file_scopes
        .iter()
        .any(|scope| scope == "workspace")
}

/// True when the package ships one or more skills covered by the signed
/// manifest. A `skills/<name>/SKILL.md` added after install is not in `hashes`
/// and does not count, so the gateway neither lists nor exposes it.
pub fn has_skills(app: &Manifest, package_dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(package_dir.join("skills")) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name().to_string_lossy().to_string();
        app.covers_skill(&name) && entry.path().join("SKILL.md").is_file()
    })
}

/// Names (without the `platform_` prefix) that the gateway exposes for an app.
/// Shared by the engine config (permission entries) and the proxy.
pub fn gateway_tool_names(
    app: &Manifest,
    package_dir: &Path,
    memory_enabled: bool,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();

    if has_skills(app, package_dir) {
        out.push("skill".to_string());
    }

    for connection in &app.connections {
        if connection.kind != "http-mcp" {
            continue;
        }
        let writes_allowed = manifest::external_write_allowed(app, &connection.id);
        for tool in &app.tools {
            if tool.bin.is_some() {
                continue;
            }
            if tool.stream == "write" && !writes_allowed {
                continue;
            }
            out.push(normalize_tool_name(&format!(
                "{}_{}",
                connection.id, tool.tool
            )));
        }
    }

    if has_file_scope(app) {
        for name in FILE_TOOLS {
            out.push((*name).to_string());
        }
    }

    // Dumps are the app's own tool output: available regardless of file scope.
    for name in ARTIFACT_TOOLS {
        out.push((*name).to_string());
    }

    // A stateless built-in: every app gets it without declaring a capability.
    out.push(CALCULATE_TOOL.to_string());
    out.push(ASK_USER_TOOL.to_string());

    if memory_enabled {
        for name in MEMORY_TOOLS {
            out.push((*name).to_string());
        }
    }

    for tool in &app.tools {
        if tool.bin.is_some() {
            out.push(normalize_tool_name(&tool.tool));
        }
    }

    out.sort();
    out.dedup();
    out
}

#[derive(Clone)]
enum Route {
    Files,
    Artifacts,
    Calculate,
    AskUser,
    Memory,
    /// Platform-owned skill loader: reads `skills/<name>/SKILL.md` from the
    /// signed package. Exposed only when the package ships skills.
    Skill,
    Remote { server: String, tool: String },
    Package {
        tool: String,
        bin: String,
        argv: Vec<String>,
        io: String,
        secrets: std::collections::BTreeMap<String, String>,
        timeout_secs: Option<u64>,
    },
}

#[derive(Clone)]
struct ProxyIdentity {
    agent_id: String,
    user: String,
    token_id: String,
    /// Raw token, kept only in memory to re-check revocation on every call.
    raw: String,
}

/// Shared per-app tool-call counters. The platform writes a new turn id before
/// each prompt; the gateway resets the turn counter when the id changes.
const LIMITS_FILE: &str = "tool-limits.json";
const TURN_MARKER_FILE: &str = "engine.turn";
const RATE_WINDOW_SECS: u64 = 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ToolLimitState {
    #[serde(default)]
    turn: String,
    #[serde(default)]
    calls: u32,
    #[serde(default)]
    window: u64,
    #[serde(default)]
    window_calls: u32,
}

/// Applies per-turn and per-minute limits to `state`. Counting the attempt
/// happens only when the call is allowed; the caller persists the state.
fn enforce_tool_limits(
    state: &mut ToolLimitState,
    turn: Option<&str>,
    max_calls: Option<u32>,
    rate_per_min: Option<u32>,
    now: u64,
) -> Result<()> {
    if let Some(turn) = turn {
        if state.turn != turn {
            state.turn = turn.to_string();
            state.calls = 0;
        }
    }
    if now.saturating_sub(state.window) >= RATE_WINDOW_SECS {
        state.window = now;
        state.window_calls = 0;
    }
    if let (Some(limit), Some(_)) = (max_calls, turn) {
        if state.calls >= limit {
            return Err(Error::Msg(format!(
                "tool-call limit for this turn reached ({limit}); start a new turn or raise profile.max_tool_calls"
            )));
        }
    }
    if let Some(limit) = rate_per_min {
        if state.window_calls >= limit {
            return Err(Error::Msg(format!(
                "tool-call rate limit reached ({limit} per minute); retry later"
            )));
        }
    }
    state.calls = state.calls.saturating_add(1);
    state.window_calls = state.window_calls.saturating_add(1);
    Ok(())
}

pub struct Proxy {
    home: PathBuf,
    app: Manifest,
    package_dir: PathBuf,
    workspace: PathBuf,
    artifact_dir: Option<PathBuf>,
    servers: HashMap<String, McpSession>,
    routes: HashMap<String, Route>,
    tools: Vec<Value>,
    built: bool,
    identity: ProxyIdentity,
    call_seq: u64,
    /// Last successful allowlist check, cached briefly to keep the per-call
    /// path from re-reading and re-verifying the signed document every time.
    allow_checked: Option<(Instant, String)>,
}

/// Resolves the agent identity passed by the engine. A missing token is a hard
/// error outside dev mode: the gateway never runs unauthenticated.
fn resolve_identity(home: &Path, app: &Manifest) -> Result<ProxyIdentity> {
    let agent_id = format!("{}/{}", app.app_id, app.version);
    let token = std::env::var("ECO_AGENT_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| {
            crate::error::Error::Msg(
                "agent token is missing: the tool gateway refuses to start".to_string(),
            )
        })?;
    // The engine passes its token once, at start, and a reconnect can spawn this
    // gateway hours later. Extend the existing record (revocation still wins)
    // instead of minting a new token, so the engine, keeper and gateway keep one
    // identity; otherwise every spawn after a long idle dies here and the tools
    // stay down until the engine itself is restarted.
    let _ = crate::identity::extend_raw(home, &token, crate::identity::DEFAULT_TTL_SECS)?;
    let record = crate::identity::validate(home, &token)?;
    if record.app_id != app.app_id {
        return msg(format!(
            "agent token belongs to {}, not {}",
            record.app_id, app.app_id
        ));
    }
    if record.app_version != app.version {
        return msg(format!(
            "agent token was issued for version {}, not {}",
            record.app_version, app.version
        ));
    }
    let user = std::env::var("ECO_AGENT_USER")
        .ok()
        .map(|user| user.trim().to_string())
        .filter(|user| !user.is_empty())
        .unwrap_or_else(|| crate::identity::user_pseudonym(home));
    Ok(ProxyIdentity {
        agent_id,
        user,
        token_id: record.token_id,
        raw: token,
    })
}

impl Proxy {
    pub fn new(app_id: &str, workspace: &Path, artifact_dir: Option<&Path>) -> Result<Self> {
        let home = registry::home();
        let app = registry::verified_manifest(&home, app_id)?;
        let package_dir = registry::apps_dir(&home).join(app_id);
        if !workspace.is_dir() {
            fs::create_dir_all(workspace)?;
        }
        let workspace = fs::canonicalize(workspace)?;
        let artifact_dir = artifact_dir.filter(|dir| dir.is_dir());
        let identity = resolve_identity(&home, &app)?;
        Ok(Self {
            home,
            app,
            package_dir,
            workspace,
            artifact_dir: artifact_dir.map(Path::to_path_buf),
            servers: HashMap::new(),
            routes: HashMap::new(),
            tools: Vec::new(),
            built: false,
            identity,
            call_seq: 0,
            allow_checked: None,
        })
    }

    /// Builds routes and tool metadata on first tools/list. Remote schemas are
    /// best effort: a server that is down does not hide its declared tools,
    /// the call simply fails with a clear error.
    fn ensure_tools(&mut self) {
        if self.built {
            return;
        }
        self.built = true;

        let mut tools = Vec::new();

        // Platform-owned skill loader is reserved before app tools.
        if has_skills(&self.app, &self.package_dir) {
            self.routes.insert("skill".to_string(), Route::Skill);
            tools.push(json!({
                "name": "skill",
                "description": "Скилы (навыки) приложения. action=list возвращает список. action=read с именем name читает SKILL.md постранично: offset и limit задаются в байтах, по умолчанию 0 и 40 КиБ. Ответ содержит text, next_offset, eof и bytes; продолжай с offset=next_offset, пока eof не станет true. Загрузи и дочитай нужный скил целиком перед выполнением задачи.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": { "enum": ["list", "read"] },
                        "name": { "type": "string", "description": "Имя скила из action=list" },
                        "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Байтовое смещение в SKILL.md для action=read" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 40960, "default": 40960, "description": "Размер страницы в байтах; максимум 40 КиБ, чтобы ответ не обрезался движком" }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            }));
        }

        // Platform-owned file tools are reserved next.
        if has_file_scope(&self.app) {
            for name in FILE_TOOLS {
                self.routes.insert((*name).to_string(), Route::Files);
            }
            tools.extend(file_specs());
        }

        // Fact memory is per app and per workspace; the scope is never a
        // tool argument.
        if crate::config::memory_enabled(&self.home, &self.app.app_id) {
            for name in MEMORY_TOOLS {
                self.routes.insert((*name).to_string(), Route::Memory);
            }
            tools.extend(memory_specs());
        }

        // Artifact dumps are always available: they hold this app's own tool
        // output, including results too large to inline.
        for name in ARTIFACT_TOOLS {
            self.routes.insert((*name).to_string(), Route::Artifacts);
        }
        tools.extend(artifact_specs());

        // The calculator is reserved too: a package cannot shadow the
        // platform-owned implementation with an executable of the same name.
        self.routes.insert(CALCULATE_TOOL.to_string(), Route::Calculate);
        tools.push(calculate_spec());
        self.routes.insert(ASK_USER_TOOL.to_string(), Route::AskUser);
        tools.push(ask_user_spec());

        // App-provided executables (the package owns them).
        for tool in self.app.tools.clone() {
            let Some(bin) = tool.bin.clone() else {
                continue;
            };
            let exposed = normalize_tool_name(&tool.tool);
            if self.routes.contains_key(&exposed) {
                eprintln!("eco-platform mcp proxy: duplicate tool {exposed}, skipped");
                continue;
            }
            if tool.argv.len() > 16 || tool.argv.iter().any(|arg| arg.is_empty() || arg.len() > 512) {
                eprintln!("eco-platform mcp proxy: invalid argv for {exposed}, skipped");
                continue;
            }
            if tool.secrets.len() > 16
                || tool.secrets.iter().any(|(env, secret)| {
                    !env_name_ok(env)
                        || !secret_name_ok(secret)
                        || !secret_allowed_for_package(secret)
                })
            {
                eprintln!("eco-platform mcp proxy: invalid secrets mapping for {exposed}, skipped");
                continue;
            }
            let io = tool.io.to_lowercase();
            if io != "files" && io != "json" {
                eprintln!("eco-platform mcp proxy: invalid io mode for {exposed}, skipped");
                continue;
            }
            if io == "json" && tool.argv.iter().any(|arg| arg.contains("{input}") || arg.contains("{output}")) {
                eprintln!("eco-platform mcp proxy: json tool {exposed} must not use {{input}}/{{output}} argv");
                continue;
            }
            self.routes.insert(
                exposed,
                Route::Package {
                    tool: tool.tool.clone(),
                    bin,
                    argv: tool.argv.clone(),
                    io,
                    secrets: tool.secrets.clone(),
                    timeout_secs: tool.timeout_secs,
                },
            );
            tools.push(package_spec(&tool));
        }

        let secrets = SecretStore::new(&self.home);
        for connection in self.app.connections.clone() {
            if connection.kind != "http-mcp" {
                continue;
            }
            let writes_allowed = manifest::external_write_allowed(&self.app, &connection.id);
            let schemas = self.load_schemas(&secrets, &connection.id);
            for tool in self.app.tools.clone() {
                if tool.bin.is_some() {
                    continue;
                }
                if tool.stream == "write" && !writes_allowed {
                    continue;
                }
                let exposed = normalize_tool_name(&format!("{}_{}", connection.id, tool.tool));
                if self.routes.contains_key(&exposed) {
                    eprintln!("eco-platform mcp proxy: duplicate tool {exposed}, skipped");
                    continue;
                }
                let spec = match schemas.get(&tool.tool) {
                    Some(remote) => {
                        let mut spec = remote.clone();
                        spec["name"] = json!(exposed);
                        spec
                    }
                    None => json!({
                        "name": exposed,
                        "description": format!(
                            "РРЅСЃС‚СЂСѓРјРµРЅС‚ {} СЃРµСЂРІРµСЂР° {}.",
                            tool.tool, connection.id
                        ),
                        "inputSchema": { "type": "object" }
                    }),
                };
                self.routes.insert(
                    exposed,
                    Route::Remote {
                        server: connection.id.clone(),
                        tool: tool.tool.clone(),
                    },
                );
                tools.push(spec);
            }
        }

        self.tools = tools;
    }

    fn load_schemas(&mut self, secrets: &SecretStore, server: &str) -> HashMap<String, Value> {
        let def = match mcp::get_for_app(secrets, &self.app.app_id, server) {
            Ok(def) => def,
            Err(e) => {
                eprintln!("eco-platform mcp proxy: {server} is not configured: {e}");
                return HashMap::new();
            }
        };
        if !self.servers.contains_key(server) {
            match McpSession::connect(def) {
                Ok(session) => {
                    self.servers.insert(server.to_string(), session);
                }
                Err(e) => {
                    eprintln!("eco-platform mcp proxy: cannot connect {server}: {e}");
                    return HashMap::new();
                }
            }
        }
        let list = match self.servers.get(server) {
            Some(session) => session.list_tools(),
            None => return HashMap::new(),
        };
        match list {
            Ok(items) => items
                .into_iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_string();
                    Some((name, item))
                })
                .collect(),
            Err(e) => {
                eprintln!("eco-platform mcp proxy: cannot list tools of {server}: {e}");
                HashMap::new()
            }
        }
    }

    fn identity_headers(&self, request_id: &str) -> Vec<(String, String)> {
        vec![
            ("X-Agent-Id".to_string(), self.identity.agent_id.clone()),
            ("X-Agent-Version".to_string(), self.app.version.clone()),
            ("X-User".to_string(), self.identity.user.clone()),
            ("X-Request-Id".to_string(), request_id.to_string()),
            ("X-Agent-Token-Id".to_string(), self.identity.token_id.clone()),
        ]
    }

    fn remote_call(
        &mut self,
        server: &str,
        tool: &str,
        arguments: Value,
        request_id: &str,
    ) -> Result<Value> {
        let secrets = SecretStore::new(&self.home);
        if !self.servers.contains_key(server) {
            let def = mcp::get_for_app(&secrets, &self.app.app_id, server)?;
            let session = McpSession::connect(def)?;
            self.servers.insert(server.to_string(), session);
        }
        let headers = self.identity_headers(request_id);
        let result = match self.servers.get(server) {
            Some(session) => session.call_with_headers(tool, arguments, &headers),
            None => return msg(format!("mcp server {server} is not connected")),
        };
        if result.is_err() {
            self.servers.remove(server);
        }
        result
    }

    /// Canonical Rust paths on Windows carry a `\\?\` prefix. Package tools
    /// (especially Python converters) compare argument paths with their normal
    /// working directory, so hand them a display-form path instead.
    fn package_path_arg(path: &Path) -> String {
        let text = path.to_string_lossy();
        #[cfg(windows)]
        {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return format!(r"\\{rest}");
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                return rest.to_string();
            }
        }
        text.into_owned()
    }

    fn package_call(
        &self,
        tool: &str,
        bin: &str,
        argv: &[String],
        io: &str,
        secrets: &std::collections::BTreeMap<String, String>,
        timeout_secs: Option<u64>,
        request_id: &str,
        arguments: &Value,
    ) -> Result<Value> {
        let files_mode = io != "json";
        let (input, output) = if files_mode {
            let input = text_arg(arguments, "input")?;
            let output = text_arg(arguments, "output")?;
            let input = resolve_path(&self.workspace, input, false)?;
            let output = resolve_path(&self.workspace, output, true)?;
            if !input.is_file() {
                return msg(format!("input file does not exist: {}", input.display()));
            }
            (Some(input), Some(output))
        } else {
            (None, None)
        };

        let converter = package_bin(&self.package_dir, bin)?;
        let mut command = Command::new(&converter);
        let mut stdin_payload: Option<Vec<u8>> = None;

        if files_mode {
            let input = input.as_ref().unwrap();
            let output = output.as_ref().unwrap();
            let input_arg = Self::package_path_arg(input);
            let output_arg = Self::package_path_arg(output);
            if argv.is_empty() {
                command
                    .arg("--input")
                    .arg(&input_arg)
                    .arg("--output")
                    .arg(&output_arg);
            } else {
                let mut uses_input = false;
                let mut uses_output = false;
                for raw in argv {
                    if raw.contains("{input}") {
                        uses_input = true;
                    }
                    if raw.contains("{output}") {
                        uses_output = true;
                    }
                    command.arg(
                        raw.replace("{input}", &input_arg)
                            .replace("{output}", &output_arg),
                    );
                }
                if !uses_input || !uses_output {
                    return msg(format!(
                        "package tool {tool} argv must reference both {{input}} and {{output}}"
                    ));
                }
            }
            command.stdin(Stdio::null());
        } else {
            for raw in argv {
                command.arg(raw);
            }
            let payload = serde_json::to_vec(arguments)
                .map_err(|e| Error::Msg(format!("cannot serialize tool arguments: {e}")))?;
            if payload.len() > 256 * 1024 {
                return msg(format!(
                    "package tool {tool} arguments exceed 256 KiB"
                ));
            }
            stdin_payload = Some(payload);
            command.stdin(Stdio::piped());
        }

        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // The package tool is untrusted app code: it must not inherit the
            // engine env (LLM key, agent token) or run in an unexpected cwd.
            .env_clear()
            .current_dir(&self.workspace);
        for key in ["SystemRoot", "windir", "TEMP", "TMP"] {
            if let Ok(value) = std::env::var(key) {
                command.env(key, value);
            }
        }
        if !secrets.is_empty() {
            let store = SecretStore::new(&self.home);
            for (env_name, secret_name) in secrets {
                match store.load_for_app(&self.app.app_id, secret_name)? {
                    Some(value) if !value.is_empty() => {
                        command.env(env_name, value);
                    }
                    _ => {
                        return msg(format!(
                            "package tool {tool} needs secret '{secret_name}' for {env_name}; add it in the application settings"
                        ));
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }

        let timeout = timeout_secs
            .map(|secs| Duration::from_secs(secs.clamp(1, MAX_PACKAGE_TOOL_TIMEOUT_SECS)))
            .unwrap_or_else(package_timeout);
        let cancel_path = self
            .home
            .join("apps")
            .join(&self.app.app_id)
            .join("engine")
            .join("tool.pid");
        let spool_dir = self
            .artifact_dir
            .as_ref()
            .map(|dir| dir.join(crate::artifacts::TOOL_OUTPUT_DIR));
        let run = run_with_limits(
            &mut command,
            timeout,
            MAX_PACKAGE_OUTPUT,
            stdin_payload.as_deref(),
            Some(&cancel_path),
            spool_dir
                .as_deref()
                .map(|dir| (dir, request_id)),
        )?;
        let spill = self.record_spill(tool, request_id, &run);
        if run.timed_out {
            let mut message = format!(
                "package tool {tool} timed out after {}s; process killed",
                timeout.as_secs()
            );
            if let Some((stdout, _)) = &spill {
                message.push_str(&format!(
                    ". Output so far: artifact_read file={stdout}"
                ));
            }
            return msg(message);
        }
        if run.overflowed && (!files_mode || !run.status.success()) {
            let spill_hint = spill
                .as_ref()
                .map(|(stdout, _)| format!(" Full output: artifact_read file={stdout}"))
                .unwrap_or_default();
            if files_mode {
                // A killed converter may have produced a partial file; never
                // report success for it.
                return msg(format!(
                    "package tool {tool} output exceeded {} KiB per stream; process killed.{spill_hint}",
                    MAX_PACKAGE_OUTPUT / 1024
                ));
            }
            let preview = String::from_utf8_lossy(&run.stdout)
                .chars()
                .take(2000)
                .collect::<String>();
            let mut result = json!({
                "ok": true,
                "truncated": true,
                "preview": preview,
                "hint": "Вывод инструмента усечён. Полный текст доступен через artifact_read (file и offset), поиск — artifact_search."
            });
            if let Some((stdout, stderr)) = &spill {
                result["stdout_file"] = json!(stdout);
                result["stderr_file"] = json!(stderr);
            }
            return Ok(result);
        }
        if !run.status.success() {
            let stderr = String::from_utf8_lossy(&run.stderr);
            let stdout = String::from_utf8_lossy(&run.stdout);
            let detail = if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            let snippet: String = detail.trim().chars().take(400).collect();
            let code = run
                .status
                .code()
                .map(|code| code.to_string())
                .unwrap_or_else(|| "?".to_string());
            let tail = spill
                .as_ref()
                .map(|(stdout, _)| format!(" (full output: artifact_read file={stdout})"))
                .unwrap_or_default();
            if snippet.is_empty() {
                return msg(format!("package tool {tool} failed (exit {code}){tail}"));
            }
            return msg(format!(
                "package tool {tool} failed (exit {code}): {snippet}{tail}"
            ));
        }

        if !files_mode {
            let text = String::from_utf8_lossy(&run.stdout).trim().to_string();
            if text.is_empty() {
                return Ok(json!({ "ok": true }));
            }
            return Ok(serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!(text)));
        }

        let input = input.unwrap();
        let output = output.unwrap();
        if !output.is_file() {
            return msg(format!("package tool {tool} finished without creating the output file"));
        }
        let mut result = json!({
            "input": input.display().to_string(),
            "output": output.display().to_string(),
            "bytes": fs::metadata(&output).map(|m| m.len()).unwrap_or(0)
        });
        if run.overflowed {
            result["stdout_truncated"] = json!(true);
            if let Some((stdout, stderr)) = &spill {
                result["stdout_file"] = json!(stdout);
                result["stderr_file"] = json!(stderr);
                result["hint"] = json!(
                    "Логи инструмента усечены в ответе; полный текст доступен через artifact_read."
                );
            }
        }
        Ok(result)
    }

    /// Diagnostic entry point: runs one tool through the same permission,
    /// allowlist and routing path the engine uses, without MCP framing.
    pub fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.call(name, arguments).map(|(value, _, _)| value)
    }

    /// Read-only access to the app's artifact dumps and saved full tool output.
    fn artifact_call(&self, name: &str, args: &Value) -> Result<Value> {
        let Some(current) = &self.artifact_dir else {
            return msg("artifact dumps are not enabled for this app");
        };
        let root = current
            .parent()
            .ok_or_else(|| Error::Msg("invalid artifact session path".to_string()))?;
        let current_session = current
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();

        match name {
            "artifact_list" => {
                let dumps: Vec<Value> = crate::artifacts::list_dumps(root)
                    .into_iter()
                    .map(|dump| {
                        json!({
                            "session": dump.session,
                            "bytes": dump.bytes,
                            "modified": dump.modified
                        })
                    })
                    .collect();
                Ok(json!({ "dumps": dumps, "current_session": current_session }))
            }
            "artifact_search" => {
                let query = text_arg(args, "query")?;
                let session = args.get("session").and_then(Value::as_str);
                if let Some(session) = session {
                    crate::artifacts::session_dir(root, session)?;
                }
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(20)
                    .clamp(1, 50) as usize;
                let hits: Vec<Value> = crate::artifacts::grep(root, query, session, limit)?
                    .into_iter()
                    .map(|hit| {
                        json!({
                            "session": hit.session,
                            "line": hit.line,
                            "text": hit.text
                        })
                    })
                    .collect();
                Ok(json!({ "query": query, "hits": hits }))
            }
            "artifact_read" => {
                let session = args
                    .get("session")
                    .and_then(Value::as_str)
                    .unwrap_or(&current_session);
                let session_path = crate::artifacts::session_dir(root, session)?;
                let file = args
                    .get("file")
                    .and_then(Value::as_str)
                    .unwrap_or(crate::artifacts::DUMP_FILE);
                if !artifact_file_ok(file) {
                    return msg("file must be dumps.ndjson or tool-output/<name>");
                }
                let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(32 * 1024)
                    .clamp(1, crate::artifacts::MAX_READ_BYTES as u64)
                    as usize;
                let path = session_path.join(file);
                if !path.is_file() {
                    return msg(format!("artifact file not found: {file}"));
                }
                let mut value =
                    crate::artifacts::read_range(&path, offset, limit)?;
                value["session"] = json!(session);
                value["file"] = json!(file);
                Ok(value)
            }
            other => msg(format!("unknown artifact tool {other}")),
        }
    }

    /// Enforces manifest tool limits. State lives in the engine directory so
    /// every proxy process serving the app shares the same counters.
    fn check_call_limits(&self) -> Result<()> {
        let profile = &self.app.profile;
        let max_calls = profile.max_tool_calls;
        let rate = profile.rate_limit_per_min;
        if max_calls.is_none() && rate.is_none() {
            return Ok(());
        }
        let dir = registry::apps_dir(&self.home)
            .join(&self.app.app_id)
            .join("engine");
        fs::create_dir_all(&dir)?;
        let _guard = crate::sync::named_lock("tool-limits", &dir);
        let path = dir.join(LIMITS_FILE);
        let turn = fs::read_to_string(dir.join(TURN_MARKER_FILE))
            .ok()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        let mut state = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<ToolLimitState>(&text).ok())
            .unwrap_or_default();
        enforce_tool_limits(
            &mut state,
            turn.as_deref(),
            max_calls,
            rate,
            crate::artifacts::now_secs(),
        )?;
        let tmp = path.with_extension("tmp");
        if let Ok(bytes) = serde_json::to_vec(&state) {
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &path);
            }
        }
        Ok(())
    }

    /// Returns the MCP `tools/call` result object and the audit metadata.
    fn call(&mut self, name: &str, arguments: Value) -> Result<(Value, usize, bool)> {
        // Long-lived gateway: a token revoked or expired after start must not
        // keep working. Revocation fails closed; expiry is extended in place
        // only when it actually lapsed. Extending on every call rewrote the
        // token store and appended an audit record under a cross-process lock,
        // which adds a disk flush to every tool call and stalls slow machines.
        if crate::identity::validate(&self.home, &self.identity.raw).is_err() {
            let _ = crate::identity::extend_raw(
                &self.home,
                &self.identity.raw,
                crate::identity::DEFAULT_TTL_SECS,
            );
        }
        // Re-check the (possibly extended) raw token on every tool call.
        if let Err(e) = crate::identity::validate(&self.home, &self.identity.raw) {
            crate::commands::audit(
                &self.home,
                &self.app.app_id,
                json!({
                    "ts": crate::artifacts::now_secs(),
                    "app_id": self.app.app_id,
                    "app_version": self.app.version,
                    "source": "agent",
                    "action": "tool_denied",
                    "token_id": self.identity.token_id,
                    "reason": e.to_string()
                }),
            );
            return Err(e);
        }
        // Allowlist/CRL may change while the gateway is running; re-check on
        // every call instead of trusting the decision made at startup.
        let policy = crate::config::policy_for(&self.home);
        if policy.enforce_allowlist() {
            let fresh = self
                .allow_checked
                .as_ref()
                .map(|(checked, version)| {
                    version == &self.app.version
                        && checked.elapsed() < Duration::from_secs(5)
                })
                .unwrap_or(false);
            if !fresh {
                let trusted = registry::load_trusted_keys(&self.home);
                let allow = crate::allowlist::guard(&self.home, &trusted);
                if let Err(e) = allow.decision(&self.app.app_id, &self.app.version) {
                    crate::commands::audit(
                        &self.home,
                        &self.app.app_id,
                        json!({
                            "ts": crate::artifacts::now_secs(),
                            "app_id": self.app.app_id,
                            "app_version": self.app.version,
                            "source": "agent",
                            "action": "tool_denied",
                            "token_id": self.identity.token_id,
                            "reason": e.to_string()
                        }),
                    );
                    return Err(e);
                }
                self.allow_checked = Some((Instant::now(), self.app.version.clone()));
            }
        }
        self.ensure_tools();
        let route = match self.routes.get(name).cloned() {
            Some(route) => route,
            None => {
                return msg(format!(
                    "tool {name} is not allowed for {}",
                    self.app.app_id
                ))
            }
        };

        self.call_seq = self.call_seq.saturating_add(1);
        let request_id = format!("{}-{}", self.identity.token_id, self.call_seq);
        if let Err(e) = self.check_call_limits() {
            crate::commands::audit(
                &self.home,
                &self.app.app_id,
                json!({
                    "ts": crate::artifacts::now_secs(),
                    "app_id": self.app.app_id,
                    "app_version": self.app.version,
                    "source": "agent",
                    "action": "tool_denied",
                    "request_id": request_id,
                    "token_id": self.identity.token_id,
                    "tool": name,
                    "reason": e.to_string()
                }),
            );
            return Err(e);
        }
        let started = Instant::now();
        let result_limit = match &route {
            Route::Files | Route::Skill | Route::Artifacts | Route::Calculate | Route::AskUser | Route::Memory => {
                MAX_READ_BYTES + RESULT_ENVELOPE_MARGIN
            }
            _ => mcp::MAX_RESPONSE_BYTES,
        };
        let raw = match &route {
            Route::Files => file_call(&self.workspace, name, &arguments),
            Route::Artifacts => self.artifact_call(name, &arguments),
            Route::Memory => {
                crate::memory::call(&self.home, &self.app.app_id, &self.workspace, name, &arguments)
            }
            Route::Skill => skill_call(&self.app, &self.package_dir, &arguments),
            Route::Calculate => calculate_call(&arguments),
            Route::AskUser => crate::ask_user::ask(&self.home, &self.app.app_id, &self.app.version, &arguments),
            Route::Remote { server, tool } => {
                self.remote_call(server, tool, arguments.clone(), &request_id)
            }
            Route::Package {
                tool,
                bin,
                argv,
                io,
                secrets,
                timeout_secs,
            } => self.package_call(tool, bin, argv, io, secrets, *timeout_secs, &request_id, &arguments),
        };

        let (value, bytes, truncated) = match raw {
            Ok(value) => wrap_result(value, result_limit),
            Err(e) => {
                let problem = e.to_string();
                self.audit(
                    &route,
                    name,
                    &request_id,
                    0,
                    false,
                    started.elapsed().as_millis() as u64,
                    true,
                    Some(&problem),
                );
                return Err(e);
            }
        };
        self.audit(
            &route,
            name,
            &request_id,
            bytes,
            truncated,
            started.elapsed().as_millis() as u64,
            false,
            None,
        );
        self.dump_result(&route, name, &request_id, &value, bytes, truncated);
        Ok((value, bytes, truncated))
    }

    /// Keeps large tool results for later grep/query. Quota overflow is not a
    /// tool failure: the model already has the capped response.
    /// Registers spooled stdout/stderr in the session dump and returns their
    /// names relative to the session directory, as accepted by `artifact_read`.
    fn record_spill(
        &self,
        tool: &str,
        request_id: &str,
        run: &BoundedRun,
    ) -> Option<(String, String)> {
        let dir = self.artifact_dir.as_ref()?;
        let stdout_path = run.stdout_path.as_ref()?;
        let stderr_path = run.stderr_path.as_ref()?;
        let rel = |path: &PathBuf| {
            format!(
                "{}/{}",
                crate::artifacts::TOOL_OUTPUT_DIR,
                path.file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_default()
            )
        };
        let stdout_file = rel(stdout_path);
        let stderr_file = rel(stderr_path);
        let record = json!({
            "ts": crate::artifacts::now_secs(),
            "app_id": self.app.app_id,
            "app_version": self.app.version,
            "request_id": request_id,
            "source": "package",
            "tool": tool,
            "truncated": run.overflowed,
            "timed_out": run.timed_out,
            "exit": run.status.code(),
            "stdout_file": stdout_file,
            "stderr_file": stderr_file,
            "stdout_bytes": fs::metadata(stdout_path).map(|m| m.len()).unwrap_or(0),
            "stderr_bytes": fs::metadata(stderr_path).map(|m| m.len()).unwrap_or(0),
            "preview": String::from_utf8_lossy(&run.stdout).chars().take(500).collect::<String>()
        });
        let policy = crate::config::policy(&self.home);
        if let Err(e) = crate::artifacts::append_dump(dir, &record, &policy) {
            eprintln!("eco-platform mcp proxy: cannot write spill record: {e}");
        }
        Some((stdout_file, stderr_file))
    }

    fn dump_result(
        &self,
        route: &Route,
        name: &str,
        request_id: &str,
        value: &Value,
        bytes: usize,
        truncated: bool,
    ) {
        let Some(dir) = &self.artifact_dir else {
            return;
        };
        if bytes < DUMP_MIN_BYTES && !truncated {
            return;
        }
        if value
            .get("content")
            .and_then(Value::as_array)
            .map(|items| items.iter().any(|item| item.get("type").and_then(Value::as_str) != Some("text")))
            .unwrap_or(false)
        {
            // Image payloads are for the model context only; never copy base64
            // pages into the NDJSON artifact dump.
            return;
        }
        let (source, tool) = match route {
            Route::Files => ("files".to_string(), name.to_string()),
            Route::Memory => ("memory".to_string(), name.to_string()),
            Route::Skill => ("skills".to_string(), name.to_string()),
            Route::Artifacts => ("artifacts".to_string(), name.to_string()),
            Route::Calculate => ("calculator".to_string(), name.to_string()),
            Route::AskUser => ("ask_user".to_string(), name.to_string()),
            Route::Package { tool, .. } => ("package".to_string(), tool.clone()),
            Route::Remote { server, tool } => (server.clone(), tool.clone()),
        };
        let record = json!({
            "ts": crate::artifacts::now_secs(),
            "app_id": self.app.app_id,
            "app_version": self.app.version,
            "request_id": request_id,
            "source": source,
            "tool": tool,
            "bytes": bytes,
            "truncated": truncated,
            "result": value
        });
        let policy = crate::config::policy(&self.home);
        match crate::artifacts::append_dump(dir, &record, &policy) {
            Ok(true) => {}
            Ok(false) => eprintln!(
                "eco-platform mcp proxy: artifact quota exceeded, dump for {name} skipped"
            ),
            Err(e) => eprintln!("eco-platform mcp proxy: cannot write artifact dump: {e}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn audit(
        &self,
        route: &Route,
        name: &str,
        request_id: &str,
        bytes: usize,
        truncated: bool,
        took_ms: u64,
        failed: bool,
        problem: Option<&str>,
    ) {
        let (server, tool) = match route {
            Route::Files => ("files".to_string(), name.to_string()),
            Route::Memory => ("memory".to_string(), name.to_string()),
            Route::Skill => ("skills".to_string(), name.to_string()),
            Route::Artifacts => ("artifacts".to_string(), name.to_string()),
            Route::Calculate => ("calculator".to_string(), name.to_string()),
            Route::AskUser => ("ask_user".to_string(), name.to_string()),
            Route::Package { tool, .. } => ("package".to_string(), tool.clone()),
            Route::Remote { server, tool } => (server.clone(), tool.clone()),
        };
        crate::commands::audit(
            &self.home,
            &self.app.app_id,
            json!({
                "ts": crate::artifacts::now_secs(),
                "app_id": self.app.app_id,
                "app_version": self.app.version,
                "source": "agent",
                "action": "tool",
                "request_id": request_id,
                "token_id": self.identity.token_id,
                "agent_id": self.identity.agent_id,
                "server_id": server,
                "tool": tool,
                "bytes": bytes,
                "truncated": truncated,
                "failed": failed,
                "problem": problem.map(|value| value.chars().take(400).collect::<String>()),
                "took_ms": took_ms
            }),
        );
    }
}

struct BoundedRun {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
    overflowed: bool,
    /// Kept only when the full output is worth reading later (overflow or a
    /// failed/timed-out run): the caller exposes them through artifact_read.
    stdout_path: Option<PathBuf>,
    stderr_path: Option<PathBuf>,
}

fn package_timeout() -> Duration {
    std::env::var("ECO_PACKAGE_TOOL_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(|secs| Duration::from_secs(secs.clamp(1, MAX_PACKAGE_TOOL_TIMEOUT_SECS)))
        .unwrap_or_else(|| Duration::from_secs(PACKAGE_TOOL_TIMEOUT_SECS))
}

/// Reads a pipe while keeping at most `cap` bytes and draining the rest so a
/// chatty child cannot deadlock on a full pipe.
fn read_capped<R: Read>(mut reader: R, cap: usize, overflow: Arc<AtomicBool>) -> (Vec<u8>, usize) {
    let mut stored = Vec::new();
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(n);
                if stored.len() < cap {
                    let take = (cap - stored.len()).min(n);
                    stored.extend_from_slice(&buf[..take]);
                }
                if total > cap {
                    overflow.store(true, Ordering::Relaxed);
                }
            }
            Err(_) => break,
        }
    }
    (stored, total)
}

fn kill_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut kill = Command::new("taskkill");
        kill.args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        kill.creation_flags(0x0800_0000);
        let _ = kill.status();
    }
    let _ = child.kill();
}

/// Runs a package-provided executable with a hard timeout and bounded output.
/// The caller interprets `timed_out` / `overflowed` and `status`.
/// Marks the package tool that is currently running, so `chat_abort` can kill
/// its process tree even though the proxy lives in another process. The marker
/// is removed as soon as the call returns to avoid killing an unrelated reuse
/// of the same pid later.
struct ToolPidFile(Option<PathBuf>);

impl ToolPidFile {
    fn create(path: Option<&Path>, pid: u32) -> Self {
        let Some(path) = path else {
            return Self(None);
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::write(path, pid.to_string()) {
            Ok(()) => Self(Some(path.to_path_buf())),
            Err(_) => Self(None),
        }
    }
}

impl Drop for ToolPidFile {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn read_capped_path(path: &Path, cap: usize) -> (Vec<u8>, u64) {
    let Ok(file) = fs::File::open(path) else {
        return (Vec::new(), 0);
    };
    let size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
    let mut bytes = Vec::new();
    let _ = file.take(cap as u64).read_to_end(&mut bytes);
    (bytes, size)
}

fn run_with_limits(
    command: &mut Command,
    timeout: Duration,
    cap: usize,
    input: Option<&[u8]>,
    cancel_path: Option<&Path>,
    spool: Option<(&Path, &str)>,
) -> Result<BoundedRun> {
    // Oversized output is spooled to the artifact session instead of being
    // discarded: the model can then read the full text through artifact_read.
    let spool_files = match spool {
        Some((dir, request_id)) => {
            fs::create_dir_all(dir)?;
            let stdout_path = dir.join(format!("{request_id}-stdout.txt"));
            let stderr_path = dir.join(format!("{request_id}-stderr.txt"));
            command.stdout(Stdio::from(fs::File::create(&stdout_path)?));
            command.stderr(Stdio::from(fs::File::create(&stderr_path)?));
            Some((stdout_path, stderr_path))
        }
        None => None,
    };

    let mut child = command
        .spawn()
        .map_err(|e| Error::Msg(format!("cannot start package tool: {e}")))?;
    // Record the running tool so the platform can kill it when the user presses
    // Stop: the proxy is a separate process from the UI command handler.
    let _cancel_file = ToolPidFile::create(cancel_path, child.id());
    let overflow = Arc::new(AtomicBool::new(false));

    let stdin_handle = match (input, child.stdin.take()) {
        (Some(data), Some(mut stdin)) => {
            let data = data.to_vec();
            Some(std::thread::spawn(move || {
                let _ = stdin.write_all(&data);
                let _ = stdin.flush();
            }))
        }
        _ => None,
    };

    let stdout_handle = child.stdout.take().map(|stdout| {
        let flag = overflow.clone();
        std::thread::spawn(move || read_capped(stdout, cap, flag))
    });
    let stderr_handle = child.stderr.take().map(|stderr| {
        let flag = overflow.clone();
        std::thread::spawn(move || read_capped(stderr, cap, flag))
    });

    let timeout = timeout.max(Duration::from_millis(100));
    let deadline = Instant::now() + timeout;
    let (status, timed_out) = loop {
        match child.try_wait()? {
            Some(status) => break (status, false),
            None => {
                // Output size is not a reason to kill the tool: the file is
                // spooled to disk, and the model receives a small preview with
                // a reference. Only the timeout stops the process.
                if Instant::now() >= deadline {
                    kill_tree(&mut child);
                    let status = child.wait()?;
                    break (status, true);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    };

    if let Some(handle) = stdin_handle {
        let _ = handle.join();
    }

    let (stdout, stderr, overflowed, stdout_path, stderr_path) =
        if let Some((out_path, err_path)) = spool_files {
            let (stdout, out_size) = read_capped_path(&out_path, cap);
            let (stderr, err_size) = read_capped_path(&err_path, cap);
            let overflowed = out_size > cap as u64 || err_size > cap as u64;
            let keep = overflowed || timed_out || !status.success();
            if keep {
                (stdout, stderr, overflowed, Some(out_path), Some(err_path))
            } else {
                let _ = fs::remove_file(&out_path);
                let _ = fs::remove_file(&err_path);
                (stdout, stderr, overflowed, None, None)
            }
        } else {
            let (stdout, _) = stdout_handle
                .and_then(|handle| handle.join().ok())
                .unwrap_or_default();
            let (stderr, _) = stderr_handle
                .and_then(|handle| handle.join().ok())
                .unwrap_or_default();
            let overflowed = overflow.load(Ordering::Relaxed);
            (stdout, stderr, overflowed, None, None)
        };

    Ok(BoundedRun {
        status,
        stdout,
        stderr,
        timed_out,
        overflowed,
        stdout_path,
        stderr_path,
    })
}

fn text_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Msg(format!("missing string argument {key}")))
}

fn memory_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "memory_save",
            "description": "Сохранить один durable-факт (предпочтение, цель, решение, договорённость, параметр проекта) для этого приложения и рабочей папки. Не сохраняй временные детали и саммари. Если факт исправлен, сначала удали старый через memory_forget.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "Формулировка факта" },
                    "keywords": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "2–5 ключевых слов для поиска"
                    }
                },
                "required": ["text"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "memory_search",
            "description": "Найти сохранённые факты по теме. Вызывай в начале разговора, когда тема понятна, и перед ответом, если факты могут повлиять на решение.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20, "default": 5 }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "memory_recent",
            "description": "Последние сохранённые факты.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "memory_forget",
            "description": "Удалить факт по id (id можно найти через memory_search/memory_recent). Вызывай по просьбе пользователя или при замене устаревшего факта.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
    ]
}

fn file_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "list_files",
            "description": "Список файлов и папок в рабочей папке. path — относительный путь, по умолчанию корень.",
            "inputSchema": {
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "search_files",
            "description": "Найти строки в текстовых файлах рабочей папки. По умолчанию query — буквальная подстрока; regex=true включает линейный синтаксис Rust regex. Возвращает совпадения path, line (с 1), column (символ с 1), text. Большие файлы читаются потоково; ограничение на размер файла отсутствует, но строки длиннее 1 МиБ пропускаются (lines_skipped), а общий бюджет сканирования — 128 МиБ на вызов. При обходе папок скрытые элементы, node_modules, target, __pycache__, бинарные файлы и символические ссылки пропускаются; явно указанный через path скрытый файл ищется. Проверяй truncated: true означает, что совпадений может быть больше или часть данных не просканирована.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Непустая искомая строка или регулярное выражение; совпадения ищутся в пределах строки" },
                    "regex": { "type": "boolean", "default": false, "description": "true — трактовать query как регулярное выражение Rust regex; false — искать буквальную подстроку" },
                    "case_sensitive": { "type": "boolean", "default": true, "description": "Учитывать регистр; false включает регистронезависимый поиск" },
                    "path": { "type": "string", "description": "Относительный путь к файлу или папке внутри рабочей папки; по умолчанию вся рабочая папка" },
                    "file_glob": { "type": "string", "description": "Необязательный фильтр имени файла с * и ?, например *.md или report?.txt; путь не поддерживается" },
                    "max_results": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50, "description": "Максимальное число совпадающих строк" }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "read_file",
            "description": "Read one page of a text file, a .docx, or an .xlsx from the workspace. For text/.docx use offset/limit in bytes and continue from next_offset while eof is false. For .xlsx pass sheet/offset/limit (rows) and continue the same way.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "sheet": { "type": "string", "description": ".xlsx sheet name; the first sheet by default" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Byte offset for text/.docx content, or zero-based data row offset for .xlsx (the header row is not counted)" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 262144, "description": "Page size in bytes for text/.docx (default 40 KiB, max 256 KiB), or rows per page for .xlsx (1..500, default 200)" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "write_file",
            "description": "Создать или перезаписать текстовый UTF-8 файл в рабочей папке. Путь относительный. Возвращает bytes — фактический размер файла в байтах.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "append_file",
            "description": "Дописать текст в конец файла в рабочей папке; создаёт файл, если его нет. Для больших файлов передавай offset — ожидаемый текущий размер файла в байтах (из file_bytes предыдущего ответа). Если этот чанк уже записан по указанному смещению, повтор возвращает appended:false, duplicate:true без изменения файла; при другом расхождении размера возвращается ошибка. В ответе bytes — длина дописанного фрагмента, file_bytes — новый размер файла.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "offset": { "type": "integer", "minimum": 0, "description": "Ожидаемый текущий размер файла в байтах перед дописыванием; обязателен для идемпотентной чанковой записи" }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "edit_file",
            "description": "Точечно изменить текстовый UTF-8 файл внутри рабочей папки: заменить old_string на new_string. По умолчанию old_string должен встречаться ровно один раз; replace_all=true заменяет все вхождения. Предпочитай этот инструмент полной перезаписи файла. Изменение проходит политику подтверждения записи; файл и результат ограничены 1 МиБ.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Относительный путь к существующему текстовому файлу" },
                    "old_string": { "type": "string", "description": "Непустой точный фрагмент, который нужно заменить; учитывает пробелы и переводы строк" },
                    "new_string": { "type": "string", "description": "Замена; пустая строка удаляет найденный фрагмент" },
                    "replace_all": { "type": "boolean", "default": false, "description": "true — заменить все вхождения old_string; false — только единственное вхождение" }
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "copy_file",
            "description": "Побайтово скопировать обычный файл внутри рабочей папки без генерации содержимого моделью: source и target — относительные пути, при overwrite: true существующий target заменяется. Без overwrite уже существующий файл не перезаписывается. Запись проходит подтверждение и аудит; возвращает bytes и file_bytes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "Относительный путь к исходному файлу" },
                    "target": { "type": "string", "description": "Относительный путь к копии" },
                    "overwrite": { "type": "boolean", "default": false, "description": "true — разрешить замену существующего target" }
                },
                "required": ["source", "target"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "json_get",
            "description": "Прочитать выбранное значение из JSON-файла рабочей папки по RFC 6901 JSON Pointer без загрузки всего документа в ответ. Для массива возвращает страницу элементов: offset (по умолчанию 0), limit (1–200, по умолчанию 50), next_offset, total_items, eof, truncated. Для объекта/скаляра верни value; если оно слишком велико, используй более точный pointer. Файл до 16 МиБ, ответ до 40 КиБ.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Относительный путь к JSON-файлу в рабочей папке" },
                    "pointer": { "type": "string", "default": "", "description": "RFC 6901 JSON Pointer, например /items/0/name; пустое значение — весь корень" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Смещение в выбранном массиве; только если выбранный value — массив" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50, "description": "Максимум элементов массива на страницу" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "csv_read",
            "description": "Прочитать CSV-файл рабочей папки структурированно: первая строка по умолчанию заголовок, поддерживаются кавычки, удвоенные кавычки и переводы строк внутри полей. Возвращает columns, all_columns, rows (массивы значений в порядке columns), offset, next_offset, total_rows, eof, truncated. Можно выбрать columns и страницу offset/limit (1–500, по умолчанию 50); ответ ограничен 40 КиБ, поэтому при больших ячейках вернётся меньше строк и next_offset для продолжения.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Относительный путь к CSV-файлу в рабочей папке (UTF-8, до 16 МиБ)" },
                    "delimiter": { "type": "string", "default": ",", "description": "Один символ-разделитель, например , или ; или табуляция" },
                    "has_header": { "type": "boolean", "default": true, "description": "false — считать первую строку данными и сгенерировать column_1, column_2…" },
                    "columns": { "type": "array", "items": { "type": "string" }, "description": "Необязательный список имён столбцов для проекции в нужном порядке" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Нулевое смещение по строкам данных" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50, "description": "Максимум строк данных на страницу" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "delete_file",
            "description": "Удалить один обычный файл внутри рабочей папки. Операция необратима и проходит через политику подтверждения записи. Каталоги и символические ссылки не удаляются; абсолютные пути и выход за рабочую папку запрещены.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Относительный путь к удаляемому файлу внутри рабочей папки" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "zip_list",
            "description": "Показать содержимое ZIP-архива из рабочей папки без распаковки (подходит для .zip, .difypkg и других ZIP-контейнеров). path — относительный путь к архиву; offset и limit задают страницу списка записей (по умолчанию 200, максимум 500). Возвращает entries (name, type, bytes, compressed_bytes, encrypted), total_entries, offset, next_offset, eof, truncated. Только чтение.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Относительный путь к ZIP-архиву в рабочей папке" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Нулевое смещение по списку записей" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 200, "description": "Максимум записей на страницу" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "zip_read",
            "description": "Прочитать одну текстовую запись UTF-8 из ZIP-архива рабочей папки по точному имени entry из platform_zip_list. Чтение постраничное: offset и limit задаются в байтах (по умолчанию 0 и 40 КиБ, максимум 256 КиБ), возвращаются text, offset, next_offset, eof, truncated и bytes. Только чтение, без распаковки на диск; бинарные записи, шифрованные записи и записи больше 16 МиБ не поддерживаются.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Относительный путь к ZIP-архиву в рабочей папке" },
                    "entry": { "type": "string", "description": "Точное имя записи из platform_zip_list, например manifest.yaml" },
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Байтовое смещение в тексте записи" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 262144, "default": 40960, "description": "Размер страницы в байтах" }
                },
                "required": ["path", "entry"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "markdown_to_docx",
            "description": "Платформенный экспорт markdown в Word (.docx), независимый от пакетных конвертеров приложений. input — относительный путь к исходному markdown, output — относительный путь результата с расширением .docx. Поддерживаются заголовки, абзацы, **жирный**, *курсив*, inline-код, ссылки, маркированные и нумерованные списки, цитаты, блоки кода, GFM-таблицы, картинки отдельной строкой ![Подпись](путь) (PNG, JPEG, GIF, BMP, WebP, SVG; путь относительно входного файла внутри рабочей папки), а также блоки ```mermaid и ```chart — они рендерятся в картинки Word встроенным офлайн-рендерером. Возвращает images, diagrams, charts, warnings: невалидная или неподдерживаемая схема/график не теряются — исходный код остаётся в документе, а предупреждение приходит в warnings. Существующий output заменяется только при overwrite: true. Запись проходит подтверждение и аудит.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "input": { "type": "string", "description": "Относительный путь к исходному markdown-файлу" },
                    "output": { "type": "string", "description": "Относительный путь к создаваемому .docx" },
                    "overwrite": { "type": "boolean", "default": false, "description": "true — разрешить замену существующего файла output" }
                },
                "required": ["input", "output"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "pdf_info",
            "description": "Сведения о PDF из рабочей папки без рендера: число страниц, размеры страниц в пунктах, число текстовых страниц, номера страниц без текстового слоя (needs_vision_pages), метаданные. path — относительный путь к PDF; password — необязательный пароль. Если в документе только сканы, для просмотра используй platform_pdf_render_pages.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Относительный путь к PDF внутри рабочей папки" },
                    "password": { "type": "string", "description": "Необязательный пароль PDF" }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "pdf_read",
            "description": "Читает текстовый слой выбранных страниц PDF (не сканы). path — относительный путь; pages — строка вроде \"1-3,5\" или массив номеров (по умолчанию все, не более 40 страниц за вызов); password — необязательный пароль. Возвращает pages[{page,width_pt,height_pt,text,text_chars,has_text,needs_vision,text_truncated}], truncated. max_chars ограничивает суммарный текст (по умолчанию 40000, максимум 120000). geometry: true добавляет glyphs — массив [символ, x, y, ширина, высота, размер_шрифта] в пунктах страницы с началом координат в левом верхнем углу; это позволяет восстановить колонки и строки таблиц. max_glyphs (по умолчанию 3000) ограничивает объём геометрии. Страницы с needs_vision: true нужно рендерить в картинки и смотреть vision-моделью.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "pages": { "description": "Номера страниц с 1: \"1-3,5\", \"all\" или массив чисел" },
                    "password": { "type": "string" },
                    "geometry": { "type": "boolean", "default": false, "description": "Вернуть координаты символов (glyphs) для разбора таблиц" },
                    "max_chars": { "type": "integer", "minimum": 1000, "maximum": 120000, "default": 40000 },
                    "max_glyphs": { "type": "integer", "minimum": 100, "maximum": 20000, "default": 3000 }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "pdf_render_pages",
            "description": "Рендерит выбранные страницы PDF в PNG/JPEG и возвращает их как изображения (MCP image content): модель с vision видит эти страницы в этом же ходе. Используй для сканов, страниц без текстового слоя и сложных визуальных таблиц. path — относительный путь; pages — обязательно, строка \"1-3,5\" или массив номеров, не более 8 страниц за вызов (большие документы — порциями); dpi — 72..200, по умолчанию 150; format — png (по умолчанию) или jpeg; password — необязательный пароль. Оригинал не изменяется, рендер кэшируется в .platform/pdf-cache по SHA-256 файла, номеру страницы, DPI и формату. Длинная сторона ограничена 2400 px, изображение — 8 МиБ. Перед вызовом убедись, что у модели включён vision; без vision изображения не дойдут.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "pages": { "description": "Номера страниц с 1: \"1-3,5\" или массив чисел; максимум 8 страниц за вызов" },
                    "dpi": { "type": "integer", "minimum": 72, "maximum": 200, "default": 150 },
                    "format": { "enum": ["png", "jpeg", "jpg"], "default": "png" },
                    "password": { "type": "string" }
                },
                "required": ["path", "pages"],
                "additionalProperties": false
            }
        }),
    ]
}

fn artifact_specs() -> Vec<Value> {
    vec![
        json!({
            "name": "artifact_list",
            "description": "Список артефакт-дампов сессий приложения (NDJSON с крупными результатами инструментов и полным выводом).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "artifact_search",
            "description": "Поиск по содержимому дампов артефактов (без учёта регистра). Возвращает сессию, файл, строку и фрагмент. Используйте, когда результат инструмента был усечён или нужно найти прошлый вывод.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "session": { "type": "string", "description": "Ограничить одной сессией из artifact_list" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "artifact_read",
            "description": "Чтение дампа или сохранённого полного вывода инструмента по диапазону байт. Возвращает text, next_offset, size, eof — продолжайте с next_offset, пока eof не станет true.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "Сессия из artifact_list; по умолчанию текущая" },
                    "file": { "type": "string", "description": "dumps.ndjson или tool-output/<имя>.txt; по умолчанию dumps.ndjson" },
                    "offset": { "type": "integer", "minimum": 0 },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 131072 }
                },
                "additionalProperties": false
            }
        }),
    ]
}

fn calculate_spec() -> Value {
    json!({
        "name": "calculate",
        "description": "Вычислить математическое выражение точно, без доступа к файлам, сети или рабочей папке. Поддерживаются числа (включая 1.5e3), операторы + - * / ^, скобки, унарный минус, постфиксный процент (15% = 0.15), константы pi и e и функции sqrt, abs, sin, cos, tan, asin, acos, atan, ln, log10, log2, exp, floor, ceil, trunc, round(x[, digits]), pow(a, b). Углы тригонометрических функций задаются в радианах. Базовые + - * / вычисляются в десятичной арифметике с точностью до 18 знаков после точки; нецелые степени и трансцендентные функции округляются до 15 значащих цифр. Вызывай инструмент для точных вычислений вместо счёта в уме. Десятичный разделитель — точка.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "expression": {
                    "type": "string",
                    "description": "Арифметическое выражение, например (1250 * 1.2 - 300) / 4"
                }
            },
            "required": ["expression"],
            "additionalProperties": false
        }
    })
}

fn ask_user_spec() -> Value {
    json!({
        "name": "ask_user",
        "description": "Задать пользователю структурированную форму с вопросами и дождаться ответа в этом же ходе. Используй, когда для продолжения не хватает решения человека: подтверждение карточки/связи, выбор варианта, уточнение нечитаемого поля. Вопросы приходят пользователю карточкой в чате; ответ возвращается как {\"status\":\"answered\",\"answers\":[{\"id\",\"selected\":[...],\"custom\":\"...\"}]} либо {\"status\":\"cancelled\"|\"timeout\"}. Сначала прочитай доступные данные сам и спрашивай только недостающее; не задавай вопросы пачками без необходимости и никогда не запрашивай пароли и секреты. Форма — не замена подтверждению опасных действий платформой.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 8,
                    "description": "От 1 до 8 вопросов; лучше объединять связанные уточнения в один вызов",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string", "description": "Необязательный идентификатор ответа (латиница, цифры, '-', '_', '.'); по умолчанию q1, q2…" },
                            "header": { "type": "string", "description": "Короткий заголовок вопроса, до 120 символов" },
                            "question": { "type": "string", "description": "Текст вопроса, до 2000 символов" },
                            "options": {
                                "type": "array",
                                "maxItems": 12,
                                "description": "Варианты выбора; пустой список — только свободный ввод",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string", "description": "Текст варианта, до 200 символов" },
                                        "description": { "type": "string", "description": "Необязательное пояснение, до 500 символов" }
                                    },
                                    "required": ["label"],
                                    "additionalProperties": false
                                }
                            },
                            "multi_select": { "type": "boolean", "default": false, "description": "true — можно выбрать несколько вариантов" },
                            "allow_custom": { "type": "boolean", "default": true, "description": "Разрешить свой текстовый ответ" },
                            "required": { "type": "boolean", "default": true, "description": "Обязателен ли ответ; false — вопрос можно пропустить" }
                        },
                        "required": ["question"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["questions"],
            "additionalProperties": false
        }
    })
}

fn calculate_call(args: &Value) -> Result<Value> {
    let expression = text_arg(args, "expression")?;
    let result = crate::calculator::evaluate(expression).map_err(Error::Msg)?;
    Ok(json!({
        "expression": expression,
        "result": result
    }))
}

fn package_spec(tool: &ToolDef) -> Value {
    let name = normalize_tool_name(&tool.tool);
    if tool.io.eq_ignore_ascii_case("json") {
        let schema = tool
            .parameters
            .clone()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({ "type": "object", "additionalProperties": true }));
        return json!({
            "name": name,
            "description": format!(
                "РРЅСЃС‚СЂСѓРјРµРЅС‚ РїСЂРёР»РѕР¶РµРЅРёСЏ {}. РђСЂРіСѓРјРµРЅС‚С‹ РїРµСЂРµРґР°СЋС‚СЃСЏ JSON-РѕР±СЉРµРєС‚РѕРј РїРѕ СЃС…РµРјРµ РёРЅСЃС‚СЂСѓРјРµРЅС‚Р°; СЃРµРєСЂРµС‚С‹ Рё СЃРµС‚СЊ РЅР°СЃС‚СЂР°РёРІР°СЋС‚СЃСЏ РїР»Р°С‚С„РѕСЂРјРѕР№.",
                tool.tool
            ),
            "inputSchema": schema
        });
    }
    if tool.tool == "docx_export" {
        return json!({
            "name": name,
            "description": "РљРѕРЅРІРµСЂС‚РёСЂРѕРІР°С‚СЊ markdown-С„Р°Р№Р» РёР· СЂР°Р±РѕС‡РµР№ РїР°РїРєРё РІ Word .docx. РџСѓС‚Рё input Рё output РѕС‚РЅРѕСЃРёС‚РµР»СЊРЅС‹Рµ, РІРЅРµ СЂР°Р±РѕС‡РµР№ РїР°РїРєРё Р·Р°РїСЂРµС‰РµРЅС‹.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "input": { "type": "string" },
                    "output": { "type": "string" }
                },
                "required": ["input", "output"],
                "additionalProperties": false
            }
        });
    }
    json!({
        "name": name,
        "description": format!(
            "РРЅСЃС‚СЂСѓРјРµРЅС‚ РїСЂРёР»РѕР¶РµРЅРёСЏ {}. РџСѓС‚Рё input Рё output РѕС‚РЅРѕСЃРёС‚РµР»СЊРЅС‹Рµ Рё РЅРµ РјРѕРіСѓС‚ РІС‹С…РѕРґРёС‚СЊ Р·Р° СЂР°Р±РѕС‡СѓСЋ РїР°РїРєСѓ.",
            tool.tool
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "input": { "type": "string" },
                "output": { "type": "string" }
            },
            "required": ["input", "output"],
            "additionalProperties": false
        }
    })
}

/// Resolves a model-supplied path against the workspace. Absolute paths,
/// parent components and symlink escapes are rejected.
pub(crate) fn resolve_path(workspace: &Path, raw: &str, for_write: bool) -> Result<PathBuf> {    let raw = raw.trim();
    if raw.is_empty() {
        return msg("path is empty");
    }
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return msg("absolute paths are not allowed");
    }
    for component in rel.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => return msg("path must stay inside the workspace"),
        }
    }

    let root = fs::canonicalize(workspace)?;
    let candidate = root.join(rel);
    if for_write {
        if let Some(parent) = candidate.parent() {
            fs::create_dir_all(parent)?;
            let parent = fs::canonicalize(parent)?;
            if !inside(&root, &parent) {
                return msg("path must stay inside the workspace");
            }
        }
        if candidate.exists() {
            let canon = fs::canonicalize(&candidate)?;
            if !inside(&root, &canon) {
                return msg("path must stay inside the workspace");
            }
        }
        Ok(candidate)
    } else {
        let canon = fs::canonicalize(&candidate)?;
        if !inside(&root, &canon) {
            return msg("path must stay inside the workspace");
        }
        Ok(canon)
    }
}

/// Only the dump itself and flat files under `tool-output/` are readable: a
/// model must not be able to walk the engine profile through an artifact path.
fn artifact_file_ok(file: &str) -> bool {
    if file == crate::artifacts::DUMP_FILE {
        return true;
    }
    let Some(rest) = file.strip_prefix("tool-output/") else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains(['/', '\\'])
        && rest
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._-".contains(ch))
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

/// Shared with `workspace`: opening or exporting an artifact obeys the same
/// containment rules as the agent's own file tools.
pub(crate) fn resolve_workspace_path(workspace: &Path, raw: &str) -> Result<PathBuf> {
    resolve_path(workspace, raw, false)
}

/// Resolves an executable inside the signed package.
fn package_bin(package_dir: &Path, raw: &str) -> Result<PathBuf> {
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return msg("package binary path must be relative");
    }
    for component in rel.components() {
        match component {
            Component::Normal(_) => {}
            _ => return msg("package binary path escapes the package"),
        }
    }
    let root = fs::canonicalize(package_dir)?;
    let path = fs::canonicalize(root.join(rel))?;
    if !inside(&root, &path) {
        return msg("package binary path escapes the package");
    }
    if !path.is_file() {
        return msg(format!("package binary not found: {raw}"));
    }
    Ok(path)
}

fn skill_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// A short human-readable title for `skill list`: frontmatter `description:`
/// when present, otherwise the first non-heading line.
fn skill_description(text: &str) -> String {
    let mut in_frontmatter = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "---" {
            in_frontmatter = !in_frontmatter;
            continue;
        }
        if in_frontmatter {
            if let Some(rest) = trimmed.strip_prefix("description:") {
                return rest
                    .trim()
                    .trim_matches('"')
                    .chars()
                    .take(160)
                    .collect();
            }
        }
    }
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        return trimmed.chars().take(160).collect();
    }
    String::new()
}

/// Lists or reads packaged skills. Skills stay separate files, so a package
/// can ship a whole group and the model loads only the one it needs.
fn skill_call(app: &Manifest, package_dir: &Path, args: &Value) -> Result<Value> {
    let action = text_arg(args, "action")?;
    let root = fs::canonicalize(package_dir.join("skills"))
        .map_err(|_| Error::Msg("package has no skills directory".to_string()))?;

    match action {
        "list" => {
            let mut skills = Vec::new();
            for entry in fs::read_dir(&root)?.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if !app.covers_skill(&name) {
                    continue;
                }
                let skill_md = path.join("SKILL.md");
                if !skill_md.is_file() {
                    continue;
                }
                let text = fs::read_to_string(&skill_md).unwrap_or_default();
                skills.push(json!({
                    "name": name,
                    "description": skill_description(&text)
                }));
                if skills.len() >= MAX_LIST_ENTRIES {
                    break;
                }
            }
            skills.sort_by(|a, b| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["name"].as_str().unwrap_or(""))
            });
            Ok(json!({ "skills": skills, "root": "skills" }))
        }
        "read" => {
            let name = text_arg(args, "name")?;
            if !skill_name_ok(name) {
                return msg("invalid skill name: use letters, digits, '-', '_' or '.'");
            }
            if !app.covers_skill(name) {
                return msg(format!("skill '{name}' not found"));
            }
            let path = fs::canonicalize(root.join(name).join("SKILL.md"))?;
            if !inside(&root, &path) {
                return msg("skill path escapes the package");
            }
            if !path.is_file() {
                return msg(format!("skill '{name}' not found"));
            }
            let (offset, limit) = page_offset_limit(args);
            let limit = limit.min(READ_PAGE_DEFAULT);
            let (window, total) = read_text_window(&path, offset, limit)?;
            let (text, next_offset) = utf8_page(&window, offset, total, limit)?;
            Ok(json!({
                "name": name,
                "text": text,
                "offset": offset,
                "next_offset": next_offset,
                "eof": next_offset >= total,
                "truncated": next_offset < total,
                "bytes": total
            }))
        }
        _ => msg("skill action must be 'list' or 'read'"),
    }
}

fn file_call(workspace: &Path, name: &str, args: &Value) -> Result<Value> {
    match name {
        "list_files" => {
            let raw = args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or(".");
            let dir = resolve_path(workspace, raw, false)?;
            if !dir.is_dir() {
                return msg(format!("not a directory: {}", dir.display()));
            }
            let mut entries = Vec::new();
            for entry in fs::read_dir(&dir)?.flatten().take(MAX_LIST_ENTRIES) {
                let file_type = entry.file_type()?;
                let kind = if file_type.is_dir() {
                    "dir"
                } else if file_type.is_file() {
                    "file"
                } else {
                    "other"
                };
                entries.push(json!({
                    "name": entry.file_name().to_string_lossy(),
                    "type": kind,
                    "bytes": entry.metadata().map(|m| m.len()).unwrap_or(0)
                }));
            }
            entries.sort_by(|a, b| {
                a["name"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["name"].as_str().unwrap_or(""))
            });
            Ok(json!({ "path": raw, "entries": entries }))
        }
        "search_files" => {
            let query = text_arg(args, "query")?;
            let regex = match args.get("regex") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return msg("regex must be a boolean"),
            };
            let case_sensitive = match args.get("case_sensitive") {
                None => true,
                Some(Value::Bool(value)) => *value,
                Some(_) => return msg("case_sensitive must be a boolean"),
            };
            let raw_path = match args.get("path") {
                None => ".",
                Some(Value::String(value)) => value.as_str(),
                Some(_) => return msg("path must be a string"),
            };
            let file_glob = match args.get("file_glob") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(value.as_str()),
                Some(_) => return msg("file_glob must be a string"),
            };
            let max_results = match args.get("max_results") {
                None => crate::workspace_search::DEFAULT_RESULTS,
                Some(value) => match value.as_u64() {
                    Some(count)
                        if (1..=crate::workspace_search::MAX_RESULTS as u64).contains(&count) =>
                    {
                        count as usize
                    }
                    _ => {
                        return msg(format!(
                            "max_results must be an integer between 1 and {}",
                            crate::workspace_search::MAX_RESULTS
                        ))
                    }
                },
            };
            let target = resolve_path(workspace, raw_path, false)?;
            let metadata = fs::metadata(&target)?;
            if !metadata.is_file() && !metadata.is_dir() {
                return msg("path is neither a file nor a directory");
            }
            let request = crate::workspace_search::SearchRequest {
                query,
                regex,
                case_sensitive,
                file_glob,
                max_results,
            };
            let outcome = crate::workspace_search::search(workspace, &target, &request)?;
            Ok(json!({
                "query": query,
                "path": raw_path,
                "regex": regex,
                "case_sensitive": case_sensitive,
                "matches": outcome.matches,
                "truncated": outcome.truncated,
                "files_scanned": outcome.files_scanned,
                "files_skipped": outcome.files_skipped,
                "lines_skipped": outcome.lines_skipped,
                "bytes_scanned": outcome.bytes_scanned
            }))
        }
        "read_file" => {
            let raw = text_arg(args, "path")?;
            let path = resolve_path(workspace, raw, false)?;
            if !path.is_file() {
                return msg(format!("not a file: {}", path.display()));
            }
            if is_docx_path(&path) {
                let file_bytes = fs::metadata(&path)?.len();
                let content = docx_text(&path)?;
                let size = content.len() as u64;
                let (offset, limit) = page_offset_limit(args);
                if offset > size {
                    return msg(format!("offset {offset} is beyond the content size {size}"));
                }
                let start = offset as usize;
                let end = start
                    .saturating_add(limit)
                    .saturating_add(4)
                    .min(content.len());
                let (text, next_offset) =
                    utf8_page(&content.as_bytes()[start..end], offset, size, limit)?;
                return Ok(json!({
                    "path": raw,
                    "text": text,
                    "format": "docx",
                    "offset": offset,
                    "next_offset": next_offset,
                    "eof": next_offset >= size,
                    "truncated": next_offset < size,
                    "text_bytes": size,
                    "bytes": file_bytes
                }));
            }
            if is_xlsx_path(&path) {
                let file = fs::File::open(&path)?;
                let mut archive = zip::ZipArchive::new(file)?;
                let sheets = xlsx_sheets(&mut archive)?;
                let wanted = args.get("sheet").and_then(Value::as_str);
                let index = match wanted {
                    Some(name) => sheets
                        .iter()
                        .position(|sheet| sheet.name == name)
                        .ok_or_else(|| {
                            Error::Msg(format!(
                                "sheet '{name}' not found; available: {}",
                                sheets
                                    .iter()
                                    .map(|sheet| sheet.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            ))
                        })?,
                    None => 0,
                };
                let shared = xlsx_shared_strings(&mut archive)?;
                let rows = xlsx_rows(&mut archive, &sheets[index], &shared)?;
                return Ok(xlsx_page(raw, &sheets[index].name, &sheets, &rows, args));
            }
            if path
                .extension()
                .map(|ext| ext.eq_ignore_ascii_case("xls"))
                .unwrap_or(false)
            {
                return msg("legacy .xls is not supported; save it as .xlsx or .csv");
            }
            let (offset, limit) = page_offset_limit(args);
            let (window, total) = read_text_window(&path, offset, limit)?;
            let (text, next_offset) = utf8_page(&window, offset, total, limit)?;
            Ok(json!({
                "path": raw,
                "text": text,
                "offset": offset,
                "next_offset": next_offset,
                "eof": next_offset >= total,
                "truncated": next_offset < total,
                "bytes": total
            }))
        }
        "write_file" => {
            let raw = text_arg(args, "path")?;
            let content = text_arg(args, "content")?;
            if content.len() > MAX_WRITE_BYTES {
                return msg(format!(
                    "content is too large: {} bytes (limit {})",
                    content.len(),
                    MAX_WRITE_BYTES
                ));
            }
            let path = resolve_path(workspace, raw, true)?;
            fs::write(&path, content)?;
            Ok(json!({ "path": raw, "bytes": content.len(), "file_bytes": content.len() }))
        }
        "append_file" => {
            let raw = text_arg(args, "path")?;
            let content = text_arg(args, "content")?;
            if content.len() > MAX_WRITE_BYTES {
                return msg(format!(
                    "content is too large: {} bytes (limit {})",
                    content.len(),
                    MAX_WRITE_BYTES
                ));
            }
            let expected_offset = match args.get("offset") {
                None | Some(Value::Null) => None,
                Some(value) => match value.as_u64() {
                    Some(offset) => Some(offset),
                    None => return msg("offset must be a non-negative integer"),
                },
            };
            let path = resolve_path(workspace, raw, true)?;
            let existed = path.exists();
            if existed && !path.is_file() {
                return msg(format!("not a regular file: {raw}"));
            }
            let current_len = if existed {
                fs::metadata(&path)?.len()
            } else {
                0
            };
            if let Some(expected) = expected_offset {
                if current_len != expected {
                    let already_written = expected <= current_len
                        && expected.saturating_add(content.len() as u64) <= current_len
                        && (content.is_empty() || {
                            use std::io::{Read as _, Seek as _, SeekFrom};
                            let mut file = fs::File::open(&path)?;
                            file.seek(SeekFrom::Start(expected))?;
                            let mut existing = vec![0u8; content.len()];
                            file.read_exact(&mut existing).is_ok() && existing == content.as_bytes()
                        });
                    if already_written {
                        return Ok(json!({
                            "path": raw,
                            "bytes": 0,
                            "file_bytes": current_len,
                            "offset": expected,
                            "appended": false,
                            "duplicate": true
                        }));
                    }
                    return msg(format!(
                        "append offset mismatch for {raw}: expected {expected} bytes, file is {current_len} bytes; pass the actual current size as offset (use file_bytes from the previous write_file/append_file response)"
                    ));
                }
            }
            use std::io::Write as _;
            let mut file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            file.write_all(content.as_bytes())?;
            drop(file);
            let file_bytes = fs::metadata(&path)?.len();
            Ok(json!({
                "path": raw,
                "bytes": content.len(),
                "file_bytes": file_bytes,
                "offset": expected_offset.unwrap_or(current_len),
                "appended": true,
                "duplicate": false
            }))
        }
        "edit_file" => {
            let raw = text_arg(args, "path")?;
            let old_string = text_arg(args, "old_string")?;
            let new_string = text_arg(args, "new_string")?;
            let replace_all = match args.get("replace_all") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return msg("replace_all must be a boolean"),
            };
            if old_string.is_empty() {
                return msg("old_string must not be empty");
            }
            let path = resolve_path(workspace, raw, false)?;
            if !path.is_file() {
                return msg(format!("not a file: {}", path.display()));
            }
            let metadata = fs::metadata(&path)?;
            if metadata.len() > MAX_WRITE_BYTES as u64 {
                return msg(format!(
                    "file is too large to edit ({} bytes, limit {} bytes); use search_files and a smaller file",
                    metadata.len(),
                    MAX_WRITE_BYTES
                ));
            }
            let original = fs::read_to_string(&path)
                .map_err(|_| Error::Msg("file is not UTF-8 text".to_string()))?;
            if original.contains('\0') {
                return msg("file is binary or contains NUL bytes");
            }
            let occurrences = original.matches(old_string).count();
            if occurrences == 0 {
                return msg("old_string was not found in the file");
            }
            if !replace_all && occurrences > 1 {
                return msg(format!(
                    "old_string occurs {occurrences} times; provide a longer unique fragment or set replace_all: true"
                ));
            }
            let replacements = if replace_all { occurrences } else { 1 };
            let updated = if replace_all {
                original.replace(old_string, new_string)
            } else {
                original.replacen(old_string, new_string, 1)
            };
            if updated.len() > MAX_WRITE_BYTES {
                return msg(format!(
                    "edited content is too large ({} bytes, limit {} bytes)",
                    updated.len(),
                    MAX_WRITE_BYTES
                ));
            }
            let changed = updated != original;
            if changed {
                fs::write(&path, updated.as_bytes())?;
            }
            Ok(json!({
                "path": raw,
                "replacements": replacements,
                "changed": changed,
                "bytes": updated.len()
            }))
        }
        "copy_file" => {
            let raw_source = text_arg(args, "source")?;
            let raw_target = text_arg(args, "target")?;
            let overwrite = match args.get("overwrite") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return msg("overwrite must be a boolean"),
            };
            let source = resolve_path(workspace, raw_source, false)?;
            if !source.is_file() {
                return msg(format!("source is not a regular file: {raw_source}"));
            }
            let target = resolve_path(workspace, raw_target, true)?;
            if target.is_dir() {
                return msg(format!("target is a directory: {raw_target}"));
            }
            let existed = target.exists();
            if existed {
                if fs::canonicalize(&target)? == source {
                    return msg("source and target must be different files");
                }
                if !overwrite {
                    return msg(format!(
                        "target already exists: {raw_target}; set overwrite: true to replace it"
                    ));
                }
            }
            let copied = fs::copy(&source, &target)?;
            Ok(json!({
                "source": raw_source,
                "target": raw_target,
                "bytes": copied,
                "file_bytes": copied,
                "overwritten": existed
            }))
        }
        "json_get" => {
            let raw = text_arg(args, "path")?;
            let path = resolve_path(workspace, raw, false)?;
            if !path.is_file() {
                return msg(format!("not a file: {}", path.display()));
            }
            crate::structured::json_get(&path, raw, args)
        }
        "csv_read" => {
            let raw = text_arg(args, "path")?;
            let path = resolve_path(workspace, raw, false)?;
            if !path.is_file() {
                return msg(format!("not a file: {}", path.display()));
            }
            crate::structured::csv_read(&path, raw, args)
        }
        "zip_list" => {
            let raw = text_arg(args, "path")?;
            let path = resolve_path(workspace, raw, false)?;
            if !path.is_file() {
                return msg(format!("not a file: {}", path.display()));
            }
            crate::archive::list(&path, raw, args)
        }
        "zip_read" => {
            let raw = text_arg(args, "path")?;
            let path = resolve_path(workspace, raw, false)?;
            if !path.is_file() {
                return msg(format!("not a file: {}", path.display()));
            }
            crate::archive::read(&path, raw, args)
        }
        "markdown_to_docx" => {
            let raw_input = text_arg(args, "input")?;
            let raw_output = text_arg(args, "output")?;
            let overwrite = match args.get("overwrite") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return msg("overwrite must be a boolean"),
            };
            let input = resolve_path(workspace, raw_input, false)?;
            if !input.is_file() {
                return msg(format!("not a file: {raw_input}"));
            }
            let output = resolve_path(workspace, raw_output, true)?;
            if !is_docx_path(&output) {
                return msg("output must have a .docx extension");
            }
            if output.is_dir() {
                return msg(format!("output is a directory: {raw_output}"));
            }
            let existed = output.exists();
            if existed {
                if fs::canonicalize(&output)? == input {
                    return msg("input and output must be different files");
                }
                if !overwrite {
                    return msg(format!(
                        "output already exists: {raw_output}; set overwrite: true to replace it"
                    ));
                }
            }
            let rendered = crate::docx::render(&input, workspace)?;
            fs::write(&output, &rendered.bytes)?;
            Ok(json!({
                "input": raw_input,
                "output": raw_output,
                "bytes": rendered.bytes.len(),
                "images": rendered.stats.images,
                "diagrams": rendered.stats.diagrams,
                "charts": rendered.stats.charts,
                "tables": rendered.stats.tables,
                "paragraphs": rendered.stats.paragraphs,
                "warnings": rendered.stats.warnings,
                "title": rendered.title,
                "overwritten": existed
            }))
        }
        "pdf_info" | "pdf_read" | "pdf_render_pages" => crate::pdf::call(workspace, name, args),
        "delete_file" => {
            let raw = text_arg(args, "path")?;
            let trimmed = raw.trim();
            let path = resolve_path(workspace, trimmed, false)?;
            let candidate = fs::canonicalize(workspace)?.join(trimmed);
            if fs::symlink_metadata(&candidate)?.file_type().is_symlink() {
                return msg("refusing to delete a symbolic link");
            }
            let metadata = fs::metadata(&path)?;
            if metadata.is_dir() {
                return msg("delete_file removes files only, not directories");
            }
            if !metadata.is_file() {
                return msg("delete_file removes regular files only");
            }
            fs::remove_file(&path)?;
            Ok(json!({ "path": raw, "deleted": true }))
        }
        _ => msg(format!("unknown file tool {name}")),
    }
}

/// Passes a well-formed remote MCP result through unchanged, otherwise wraps
/// the capped JSON in a single text content item. Results carrying images
/// (platform_pdf_render_pages) pass through as-is: their binary payload is
/// already bounded by the PDF layer and must reach the model as image content.
fn wrap_result(value: Value, limit: usize) -> (Value, usize, bool) {
    let compact_len = serde_json::to_string(&value)
        .map(|s| s.len())
        .unwrap_or(usize::MAX);
    let has_content = value.get("content").and_then(Value::as_array).is_some();
    let has_media = value
        .get("content")
        .and_then(Value::as_array)
        .map(|items| items.iter().any(|item| item.get("type").and_then(Value::as_str) != Some("text")))
        .unwrap_or(false);
    if has_content && (compact_len <= limit || has_media) {
        return (value, compact_len, false);
    }
    let is_error = value
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (text, truncated, bytes) = mcp::capped_with(&value, limit);
    (
        json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
        bytes,
        truncated,
    )
}

fn response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

fn handle(proxy: &mut Proxy, request: &Value) -> Option<Value> {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");

    match method {
        "initialize" => {
            let protocol = request
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(mcp::PROTOCOL_VERSION);
            Some(response(
                id,
                json!({
                    "protocolVersion": protocol,
                    "capabilities": { "tools": { "listChanged": false } },
                    "serverInfo": {
                        "name": "eco-platform-gateway",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": INSTRUCTIONS
                }),
            ))
        }
        "ping" => Some(response(id, json!({}))),
        "tools/list" => {
            proxy.ensure_tools();
            Some(response(id, json!({ "tools": proxy.tools })))
        }
        "tools/call" => {
            let name = request
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let arguments = request
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let result = match proxy.call(name, arguments) {
                Ok((value, _bytes, _truncated)) => value,
                Err(e) => json!({
                    "content": [{ "type": "text", "text": e.to_string() }],
                    "isError": true
                }),
            };
            Some(response(id, result))
        }
        m if m.starts_with("notifications/") => None,
        _ => {
            if request.get("id").is_some() {
                Some(error_response(id, -32601, "method not found"))
            } else {
                None
            }
        }
    }
}

/// Runs the stdio MCP gateway until the parent closes stdin. Never writes
/// anything but JSON-RPC to stdout; diagnostics go to stderr.
pub fn serve(app_id: &str, workspace: &Path, artifacts: Option<&Path>) -> i32 {
    let mut proxy = match Proxy::new(app_id, workspace, artifacts) {
        Ok(proxy) => proxy,
        Err(e) => {
            eprintln!("eco-platform mcp proxy: {e}");
            return 1;
        }
    };

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    let mut line = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("eco-platform mcp proxy: stdin read failed: {e}");
                break;
            }
        }
        if line.len() > MAX_LINE_BYTES {
            let _ = serde_json::to_writer(
                &mut writer,
                &error_response(Value::Null, -32600, "request line too large"),
            );
            let _ = writer.write_all(b"\n");
            let _ = writer.flush();
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let request: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(e) => {
                let _ = serde_json::to_writer(
                    &mut writer,
                    &error_response(Value::Null, -32700, &format!("parse error: {e}")),
                );
                let _ = writer.write_all(b"\n");
                let _ = writer.flush();
                continue;
            }
        };
        if let Some(answer) = handle(&mut proxy, &request) {
            let _ = serde_json::to_writer(&mut writer, &answer);
            let _ = writer.write_all(b"\n");
            let _ = writer.flush();
        }
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_manifest() -> Manifest {
        serde_json::from_value(json!({
            "schema_version": 2,
            "app_id": "demo",
            "name": "Demo",
            "version": "0.1.0",
            "profile": { "system_prompt": "" },
            "tools": [
                { "tool": "search", "stream": "read" },
                { "tool": "dump", "stream": "write" }
            ],
            "connections": [
                { "id": "ctx", "type": "http-mcp" }
            ],
            "capabilities": {
                "file_scopes": ["workspace"],
                "external_writes": []
            }
        }))
        .unwrap()
    }

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eco-proxy-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn tool_names_are_normalized_and_scoped() {
        assert_eq!(
            normalize_tool_name("resolve.library/id"),
            "resolve_library_id"
        );

        let empty = std::env::temp_dir().join(format!("eco-proxy-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&empty);
        let names = gateway_tool_names(&test_manifest(), &empty, false);
        assert!(names.contains(&"ctx_search".to_string()));
        assert!(!names.contains(&"ctx_dump".to_string()));
        assert!(names.contains(&"search_files".to_string()));
        assert!(names.contains(&"read_file".to_string()));
        assert!(names.contains(&"write_file".to_string()));
        assert!(names.contains(&"edit_file".to_string()));
        assert!(names.contains(&"copy_file".to_string()));
        assert!(names.contains(&"delete_file".to_string()));
        assert!(names.contains(&"json_get".to_string()));
        assert!(names.contains(&"csv_read".to_string()));
        assert!(names.contains(&"zip_list".to_string()));
        assert!(names.contains(&"zip_read".to_string()));
        assert!(names.contains(&"markdown_to_docx".to_string()));
        assert!(names.contains(&"artifact_read".to_string()));
        assert!(names.contains(&"artifact_search".to_string()));
        assert!(names.contains(&"calculate".to_string()));
        assert!(names.contains(&"ask_user".to_string()));

        let mut app = test_manifest();
        app.capabilities.file_scopes.clear();
        let names = gateway_tool_names(&app, &empty, false);
        assert!(!names.contains(&"search_files".to_string()));
        assert!(!names.contains(&"read_file".to_string()));
        assert!(!names.contains(&"edit_file".to_string()));
        assert!(!names.contains(&"copy_file".to_string()));
        assert!(!names.contains(&"delete_file".to_string()));
        assert!(!names.contains(&"json_get".to_string()));
        assert!(!names.contains(&"csv_read".to_string()));
        assert!(!names.contains(&"zip_list".to_string()));
        assert!(!names.contains(&"zip_read".to_string()));
        assert!(!names.contains(&"markdown_to_docx".to_string()));
        // Dumps are the app's own output, so they stay available without files.
        assert!(names.contains(&"artifact_read".to_string()));
        assert!(names.contains(&"calculate".to_string()));
        assert!(names.contains(&"ask_user".to_string()));
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn calculator_spec_and_call_are_platform_owned() {
        let spec = calculate_spec();
        assert_eq!(spec["name"], "calculate");
        assert_eq!(spec["inputSchema"]["required"], json!(["expression"]));

        let result = calculate_call(&json!({ "expression": "(1250 * 1.2 - 300) / 4" })).unwrap();
        assert_eq!(result["result"], "300");
        assert!(calculate_call(&json!({})).is_err());
        assert!(calculate_call(&json!({ "expression": "1 / 0" })).is_err());
    }

    #[test]
    fn memory_tools_are_optional_platform_tools() {
        let empty = std::env::temp_dir().join(format!("eco-proxy-mem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&empty);
        let disabled = gateway_tool_names(&test_manifest(), &empty, false);
        assert!(!disabled.contains(&"memory_save".to_string()));
        let enabled = gateway_tool_names(&test_manifest(), &empty, true);
        for name in ["memory_save", "memory_search", "memory_recent", "memory_forget"] {
            assert!(enabled.contains(&name.to_string()), "{name} missing");
        }
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn skills_are_exposed_and_loaded_by_name() {
        let dir = std::env::temp_dir().join(format!("eco-proxy-skills-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("skills/alpha")).unwrap();
        fs::create_dir_all(dir.join("skills/beta")).unwrap();
        fs::create_dir_all(dir.join("skills/evil")).unwrap();
        fs::write(
            dir.join("skills/alpha/SKILL.md"),
            "---\ndescription: Alpha skill\n---\n# Alpha\n",
        )
        .unwrap();
        fs::write(dir.join("skills/beta/SKILL.md"), "# Beta\nBeta body\n").unwrap();
        fs::write(dir.join("skills/evil/SKILL.md"), "# Evil\n").unwrap();

        let mut app = test_manifest();
        app.hashes
            .insert("skills/alpha/SKILL.md".to_string(), "sha256:a".to_string());
        app.hashes
            .insert("skills/beta/SKILL.md".to_string(), "sha256:b".to_string());

        let names = gateway_tool_names(&app, &dir, false);
        assert!(names.contains(&"skill".to_string()));

        let listed = skill_call(&app, &dir, &json!({ "action": "list" })).unwrap();
        assert_eq!(listed["skills"][0]["name"], "alpha");
        assert_eq!(listed["skills"][0]["description"], "Alpha skill");
        assert_eq!(listed["skills"][1]["name"], "beta");
        // `evil` exists on disk but is not covered by the signed hashes.
        assert_eq!(listed["skills"].as_array().unwrap().len(), 2);

        let read = skill_call(&app, &dir, &json!({ "action": "read", "name": "beta" })).unwrap();
        assert!(read["text"].as_str().unwrap().contains("Beta body"));
        assert_eq!(read["offset"], 0);
        assert_eq!(read["eof"], true);
        assert_eq!(read["truncated"], false);
        assert_eq!(read["next_offset"], read["bytes"]);
        assert!(skill_call(&app, &dir, &json!({ "action": "read", "name": "evil" })).is_err());
        assert!(skill_call(&app, &dir, &json!({ "action": "read", "name": "../x" })).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn large_skill_is_read_in_untruncated_pages() {
        let dir = temp_workspace("skill-pages");
        fs::create_dir_all(dir.join("skills/large")).unwrap();
        let body = format!("{}\nEND\n", "0123456789abcdef".repeat(6000));
        fs::write(dir.join("skills/large/SKILL.md"), &body).unwrap();
        let mut app = test_manifest();
        app.hashes.insert(
            "skills/large/SKILL.md".to_string(),
            "sha256:large".to_string(),
        );

        let first = skill_call(
            &app,
            &dir,
            &json!({ "action": "read", "name": "large", "limit": MAX_READ_BYTES }),
        )
        .unwrap();
        assert_eq!(first["offset"], 0);
        assert_eq!(first["text"].as_str().unwrap().len(), READ_PAGE_DEFAULT);
        assert_eq!(first["next_offset"], READ_PAGE_DEFAULT);
        assert_eq!(first["eof"], false);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["bytes"], body.len() as u64);

        let mut collected = first["text"].as_str().unwrap().to_string();
        let mut offset = first["next_offset"].as_u64().unwrap();
        let mut pages = 1;
        loop {
            let page =
                skill_call(&app, &dir, &json!({ "action": "read", "name": "large", "offset": offset }))
                    .unwrap();
            let text = page["text"].as_str().unwrap();
            assert!(text.len() <= READ_PAGE_DEFAULT);
            collected.push_str(text);
            pages += 1;
            if page["eof"].as_bool().unwrap() {
                assert_eq!(page["truncated"], false);
                break;
            }
            offset = page["next_offset"].as_u64().unwrap();
            assert!(pages < 10, "pagination did not converge");
        }
        assert_eq!(collected, body);
        assert_eq!(pages, 3);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn package_tools_are_exposed() {
        let mut app = test_manifest();
        app.tools.push(serde_json::from_value(json!({
            "tool": "docx_export",
            "stream": "write",
            "bin": "bin/docx-export.exe"
        }))
        .unwrap());
        let names = gateway_tool_names(&app, &std::env::temp_dir(), false);
        assert!(names.contains(&"docx_export".to_string()));
    }

    #[test]
    fn package_tool_specs_expose_input_and_output() {
        let tool: crate::manifest::ToolDef = serde_json::from_value(json!({
            "tool": "convert",
            "stream": "write",
            "bin": "bin/convert.exe",
            "argv": ["--in", "{input}", "--out", "{output}"]
        }))
        .unwrap();
        let spec = package_spec(&tool);
        assert_eq!(spec["inputSchema"]["required"], json!(["input", "output"]));
        assert_eq!(spec["name"], "convert");
    }

    #[test]
    fn package_tool_paths_drop_windows_verbatim_prefix() {
        #[cfg(windows)]
        {
            assert_eq!(
                Proxy::package_path_arg(Path::new(r"\\?\D:\work\office-pro\temp\report.md")),
                r"D:\work\office-pro\temp\report.md"
            );
            assert_eq!(
                Proxy::package_path_arg(Path::new(r"\\?\UNC\server\share\report.md")),
                r"\\server\share\report.md"
            );
            assert_eq!(
                Proxy::package_path_arg(Path::new(r"D:\work\report.md")),
                r"D:\work\report.md"
            );
        }
        #[cfg(not(windows))]
        assert_eq!(
            Proxy::package_path_arg(Path::new("/work/report.md")),
            "/work/report.md"
        );
    }

    #[test]
    fn read_file_extracts_docx_text() {
        use std::io::Write as _;
        let root = temp_workspace("docx");
        let path = root.join("offer.docx");
        let file = fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?>
            <w:document><w:body>
              <w:p><w:r><w:t>Привет</w:t></w:r><w:r><w:t xml:space="preserve"> мир</w:t></w:r></w:p>
              <w:p><w:r><w:t>Второй абзац</w:t></w:r></w:p>
            </w:body></w:document>"#
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();

        let value = file_call(&root, "read_file", &json!({ "path": "offer.docx" })).unwrap();
        assert_eq!(value["format"], "docx");
        assert_eq!(value["text"], "Привет мир\nВторой абзац\n");
        assert_eq!(value["truncated"], false);
        assert_eq!(value["eof"], true);

        // .docx text pages like any other text, offsets are bytes of extracted text.
        let mut paged = String::new();
        let mut offset = 0u64;
        loop {
            let page = file_call(
                &root,
                "read_file",
                &json!({ "path": "offer.docx", "offset": offset, "limit": 5 }),
            )
            .unwrap();
            assert_eq!(page["format"], "docx");
            paged.push_str(page["text"].as_str().unwrap());
            if page["eof"].as_bool().unwrap() {
                break;
            }
            offset = page["next_offset"].as_u64().unwrap();
        }
        assert_eq!(paged, "Привет мир\nВторой абзац\n");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_pages_xlsx_rows_and_sheets() {
        use std::io::Write as _;
        let root = temp_workspace("xlsx");
        let file = fs::File::create(root.join("data.xlsx")).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        let mut add = |name: &str, body: &str| {
            zip.start_file(name, options).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        };
        add(
            "xl/workbook.xml",
            r#"<workbook><sheets>
                <sheet name="Data" r:id="rId1"/>
                <sheet name="Other" r:id="rId2"/>
            </sheets></workbook>"#,
        );
        add(
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships>
                <Relationship Id="rId1" Target="worksheets/sheet1.xml"/>
                <Relationship Id="rId2" Target="worksheets/sheet2.xml"/>
            </Relationships>"#,
        );
        add(
            "xl/sharedStrings.xml",
            r#"<sst>
                <si><t>Name</t></si><si><t>Value</t></si>
                <si><t>Alpha</t></si><si><t>Beta</t></si><si><t>Gamma</t></si>
                <si><t>X</t></si><si><t>Y</t></si>
            </sst>"#,
        );
        add(
            "xl/worksheets/sheet1.xml",
            r#"<worksheet><sheetData>
                <row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>1</v></c></row>
                <row r="2"><c r="A2" t="s"><v>2</v></c><c r="B2"><v>10</v></c></row>
                <row r="3"><c r="A3" t="s"><v>3</v></c><c r="B3"><v>20</v></c></row>
                <row r="4"><c r="A4" t="s"><v>4</v></c><c r="B4"><v>30</v></c></row>
            </sheetData></worksheet>"#,
        );
        add(
            "xl/worksheets/sheet2.xml",
            r#"<worksheet><sheetData>
                <row r="1"><c r="A1" t="s"><v>5</v></c><c r="B1" t="s"><v>6</v></c></row>
            </sheetData></worksheet>"#,
        );
        zip.finish().unwrap();

        let all = file_call(&root, "read_file", &json!({ "path": "data.xlsx" })).unwrap();
        assert_eq!(all["format"], "xlsx");
        assert_eq!(all["sheet"], "Data");
        assert_eq!(all["total_rows"], 3);
        assert_eq!(all["total_cols"], 2);
        assert_eq!(all["next_offset"], 3);
        assert_eq!(all["eof"], true);
        let text = all["text"].as_str().unwrap();
        assert!(text.starts_with("#\tName\tValue"));
        assert!(text.contains("\n2\tAlpha\t10"));
        assert!(text.contains("\n4\tGamma\t30"));

        let first = file_call(
            &root,
            "read_file",
            &json!({ "path": "data.xlsx", "limit": 1 }),
        )
        .unwrap();
        assert_eq!(first["next_offset"], 1);
        assert_eq!(first["eof"], false);
        assert!(first["text"].as_str().unwrap().contains("Alpha"));
        assert!(!first["text"].as_str().unwrap().contains("Gamma"));

        let last = file_call(
            &root,
            "read_file",
            &json!({ "path": "data.xlsx", "offset": 2, "limit": 1 }),
        )
        .unwrap();
        assert_eq!(last["next_offset"], 3);
        assert_eq!(last["eof"], true);
        assert!(last["text"].as_str().unwrap().contains("Gamma"));

        let other = file_call(
            &root,
            "read_file",
            &json!({ "path": "data.xlsx", "sheet": "Other" }),
        )
        .unwrap();
        assert_eq!(other["sheet"], "Other");
        assert_eq!(other["total_rows"], 0);
        assert!(other["text"].as_str().unwrap().contains("#\tX\tY"));
        assert!(file_call(
            &root,
            "read_file",
            &json!({ "path": "data.xlsx", "sheet": "Nope" })
        )
        .is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_pages_a_1500_row_sheet() {
        use std::io::Write as _;
        let root = temp_workspace("xlsx-1500");
        let file = fs::File::create(root.join("big.xlsx")).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        let mut add = |name: &str, body: &str| {
            zip.start_file(name, options).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        };
        add(
            "xl/workbook.xml",
            r#"<workbook><sheets><sheet name="Data" r:id="rId1"/></sheets></workbook>"#,
        );
        add(
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#,
        );
        add(
            "xl/sharedStrings.xml",
            r#"<sst><si><t>N</t></si></sst>"#,
        );
        let mut sheet = String::from(
            r#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>N</t></is></c></row>"#,
        );
        for row in 2..=1501usize {
            sheet.push_str(&format!(
                r#"<row r="{row}"><c r="A{row}"><v>{}</v></c></row>"#,
                row - 1
            ));
        }
        sheet.push_str("</sheetData></worksheet>");
        add("xl/worksheets/sheet1.xml", &sheet);
        zip.finish().unwrap();

        let page = file_call(
            &root,
            "read_file",
            &json!({ "path": "big.xlsx", "limit": 200 }),
        )
        .unwrap();
        assert_eq!(page["total_rows"], 1500);
        assert_eq!(page["next_offset"], 200);
        assert_eq!(page["eof"], false);
        let text = page["text"].as_str().unwrap();
        assert!(text.contains("\n2\t1"));
        assert!(text.contains("\n201\t200"));
        assert!(!text.contains("\n202\t201"));

        let tail = file_call(
            &root,
            "read_file",
            &json!({ "path": "big.xlsx", "offset": 1400, "limit": 200 }),
        )
        .unwrap();
        assert_eq!(tail["next_offset"], 1500);
        assert_eq!(tail["eof"], true);
        let text = tail["text"].as_str().unwrap();
        assert!(text.contains("\n1501\t1500"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolve_path_blocks_escapes() {
        let root = temp_workspace("resolve");
        assert!(resolve_path(&root, "docs/a.md", true).is_ok());
        assert!(resolve_path(&root, "../secret.txt", true).is_err());
        assert!(resolve_path(&root, "a/../../secret.txt", true).is_err());
        assert!(resolve_path(&root, "C:\\Windows\\win.ini", true).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn file_tools_read_write_append() {
        let root = temp_workspace("files");
        file_call(
            &root,
            "write_file",
            &json!({ "path": "docs/a.md", "content": "hello" }),
        )
        .unwrap();
        file_call(
            &root,
            "append_file",
            &json!({ "path": "docs/a.md", "content": " world" }),
        )
        .unwrap();
        let read = file_call(&root, "read_file", &json!({ "path": "docs/a.md" })).unwrap();
        assert_eq!(read["text"], "hello world");
        let listed = file_call(&root, "list_files", &json!({ "path": "docs" })).unwrap();
        assert_eq!(listed["entries"][0]["name"], "a.md");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn append_with_offset_is_idempotent_for_repeated_chunks_and_rejects_conflicts() {
        let root = temp_workspace("append-chunks");
        let first = file_call(
            &root,
            "write_file",
            &json!({ "path": "big.yaml", "content": "part-1\n" }),
        )
        .unwrap();
        assert_eq!(first["bytes"], 7);
        assert_eq!(first["file_bytes"], 7);

        let second = file_call(
            &root,
            "append_file",
            &json!({ "path": "big.yaml", "content": "часть-2\n", "offset": 7 }),
        )
        .unwrap();
        assert_eq!(second["appended"], true);
        assert_eq!(second["duplicate"], false);
        assert_eq!(second["bytes"], "часть-2\n".len());
        assert_eq!(second["file_bytes"], 7 + "часть-2\n".len() as u64);
        let after_second = fs::read(root.join("big.yaml")).unwrap();
        assert_eq!(after_second, "part-1\nчасть-2\n".as_bytes());

        let retry = file_call(
            &root,
            "append_file",
            &json!({ "path": "big.yaml", "content": "часть-2\n", "offset": 7 }),
        )
        .unwrap();
        assert_eq!(retry["appended"], false);
        assert_eq!(retry["duplicate"], true);
        assert_eq!(retry["bytes"], 0);
        assert_eq!(retry["file_bytes"], after_second.len() as u64);
        assert_eq!(fs::read(root.join("big.yaml")).unwrap(), after_second);

        let conflict = file_call(
            &root,
            "append_file",
            &json!({ "path": "big.yaml", "content": "другой чанк", "offset": 7 }),
        )
        .unwrap_err()
        .to_string();
        assert!(conflict.contains("append offset mismatch"));
        assert_eq!(fs::read(root.join("big.yaml")).unwrap(), after_second);

        let stale = file_call(
            &root,
            "append_file",
            &json!({ "path": "big.yaml", "content": "x", "offset": 0 }),
        )
        .unwrap_err()
        .to_string();
        assert!(stale.contains("append offset mismatch"));
        assert_eq!(fs::read(root.join("big.yaml")).unwrap(), after_second);

        let bad = file_call(
            &root,
            "append_file",
            &json!({ "path": "big.yaml", "content": "x", "offset": -1 }),
        );
        assert!(bad.is_err());
        assert_eq!(fs::read(root.join("big.yaml")).unwrap(), after_second);

        let created = file_call(
            &root,
            "append_file",
            &json!({ "path": "new.txt", "content": "начало", "offset": 0 }),
        )
        .unwrap();
        assert_eq!(created["appended"], true);
        assert_eq!(fs::read_to_string(root.join("new.txt")).unwrap(), "начало");
        assert!(file_call(
            &root,
            "append_file",
            &json!({ "path": "new.txt", "content": "x", "offset": 100 })
        )
        .is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn copy_file_preserves_bytes_and_requires_overwrite_for_existing_target() {
        let root = temp_workspace("copy");
        let original: Vec<u8> = b"header\r\n\xd0\x9f\xd1\x80\xd0\xb8\xd0\xb2\xd0\xb5\xd1\x82\n\x00\xff trailing".to_vec();
        fs::write(root.join("source.bin"), &original).unwrap();

        let copied = file_call(
            &root,
            "copy_file",
            &json!({ "source": "source.bin", "target": "nested/copy.bin" }),
        )
        .unwrap();
        assert_eq!(copied["bytes"], original.len() as u64);
        assert_eq!(copied["overwritten"], false);
        assert_eq!(fs::read(root.join("nested/copy.bin")).unwrap(), original);
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), original);

        let refused = file_call(
            &root,
            "copy_file",
            &json!({ "source": "source.bin", "target": "nested/copy.bin" }),
        )
        .unwrap_err()
        .to_string();
        assert!(refused.contains("already exists"));
        fs::write(root.join("source.bin"), b"new content").unwrap();
        let replaced = file_call(
            &root,
            "copy_file",
            &json!({ "source": "source.bin", "target": "nested/copy.bin", "overwrite": true }),
        )
        .unwrap();
        assert_eq!(replaced["overwritten"], true);
        assert_eq!(fs::read(root.join("nested/copy.bin")).unwrap(), b"new content");
        assert!(file_call(
            &root,
            "copy_file",
            &json!({ "source": "source.bin", "target": "source.bin", "overwrite": true })
        )
        .is_err());
        assert!(file_call(
            &root,
            "copy_file",
            &json!({ "source": "source.bin", "target": "../escape.bin" })
        )
        .is_err());
        assert!(file_call(
            &root,
            "copy_file",
            &json!({ "source": "../outside.bin", "target": "x.bin" })
        )
        .is_err());
        assert!(file_call(
            &root,
            "copy_file",
            &json!({ "source": "source.bin", "target": "nested", "overwrite": true })
        )
        .is_err());
        assert_eq!(fs::read(root.join("source.bin")).unwrap(), b"new content");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn markdown_to_docx_is_a_workspace_write_tool_with_overwrite_guard() {
        let root = temp_workspace("md-docx");
        fs::write(root.join("report.md"), "# Отчёт\n\nПривет, **мир**!\n").unwrap();
        let created = file_call(
            &root,
            "markdown_to_docx",
            &json!({ "input": "report.md", "output": "out/report.docx" }),
        )
        .unwrap();
        assert_eq!(created["title"], "Отчёт");
        assert_eq!(created["overwritten"], false);
        assert!(created["bytes"].as_u64().unwrap() > 1000);
        assert!(root.join("out/report.docx").is_file());
        let refused = file_call(
            &root,
            "markdown_to_docx",
            &json!({ "input": "report.md", "output": "out/report.docx" }),
        )
        .unwrap_err()
        .to_string();
        assert!(refused.contains("already exists"));
        let replaced = file_call(
            &root,
            "markdown_to_docx",
            &json!({ "input": "report.md", "output": "out/report.docx", "overwrite": true }),
        )
        .unwrap();
        assert_eq!(replaced["overwritten"], true);
        assert!(file_call(
            &root,
            "markdown_to_docx",
            &json!({ "input": "report.md", "output": "report.txt" })
        )
        .is_err());
        assert!(file_call(
            &root,
            "markdown_to_docx",
            &json!({ "input": "report.md", "output": "report.md", "overwrite": true })
        )
        .is_err());
        assert_eq!(fs::read_to_string(root.join("report.md")).unwrap(), "# Отчёт\n\nПривет, **мир**!\n");
        assert!(file_call(
            &root,
            "markdown_to_docx",
            &json!({ "input": "../missing.md", "output": "x.docx" })
        )
        .is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn delete_file_removes_only_regular_files_in_workspace() {
        let root = temp_workspace("delete");
        fs::write(root.join("remove.txt"), "delete me").unwrap();
        fs::create_dir(root.join("folder")).unwrap();

        let deleted = file_call(
            &root,
            "delete_file",
            &json!({ "path": "remove.txt" }),
        )
        .unwrap();
        assert_eq!(deleted["deleted"], true);
        assert!(!root.join("remove.txt").exists());

        assert!(file_call(
            &root,
            "delete_file",
            &json!({ "path": "remove.txt" })
        )
        .is_err());
        assert!(file_call(&root, "delete_file", &json!({ "path": "folder" })).is_err());
        assert!(root.join("folder").is_dir());
        assert!(file_call(
            &root,
            "delete_file",
            &json!({ "path": "../outside.txt" })
        )
        .is_err());
        assert!(file_call(&root, "delete_file", &json!({})).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn edit_file_requires_a_unique_match_unless_replace_all_is_set() {
        let root = temp_workspace("edit");
        fs::write(root.join("notes.txt"), "alpha beta alpha\nsecond line\n").unwrap();
        fs::write(root.join("binary.dat"), b"alpha\0binary").unwrap();

        let ambiguous = file_call(
            &root,
            "edit_file",
            &json!({ "path": "notes.txt", "old_string": "alpha", "new_string": "A" }),
        )
        .unwrap_err()
        .to_string();
        assert!(ambiguous.contains("occurs 2 times"));
        assert_eq!(
            fs::read_to_string(root.join("notes.txt")).unwrap(),
            "alpha beta alpha\nsecond line\n"
        );

        let unique = file_call(
            &root,
            "edit_file",
            &json!({ "path": "notes.txt", "old_string": "beta", "new_string": "gamma" }),
        )
        .unwrap();
        assert_eq!(unique["replacements"], 1);
        assert_eq!(unique["changed"], true);
        assert_eq!(
            fs::read_to_string(root.join("notes.txt")).unwrap(),
            "alpha gamma alpha\nsecond line\n"
        );

        let all = file_call(
            &root,
            "edit_file",
            &json!({
                "path": "notes.txt",
                "old_string": "alpha",
                "new_string": "A",
                "replace_all": true
            }),
        )
        .unwrap();
        assert_eq!(all["replacements"], 2);
        assert_eq!(
            fs::read_to_string(root.join("notes.txt")).unwrap(),
            "A gamma A\nsecond line\n"
        );

        let deleted_fragment = file_call(
            &root,
            "edit_file",
            &json!({ "path": "notes.txt", "old_string": "\nsecond line", "new_string": "" }),
        )
        .unwrap();
        assert_eq!(deleted_fragment["changed"], true);
        assert_eq!(
            fs::read_to_string(root.join("notes.txt")).unwrap(),
            "A gamma A\n"
        );
        for args in [
            json!({ "path": "notes.txt", "old_string": "", "new_string": "x" }),
            json!({ "path": "notes.txt", "old_string": "missing", "new_string": "x" }),
            json!({ "path": "notes.txt", "old_string": "A", "new_string": "x", "replace_all": "yes" }),
            json!({ "path": "binary.dat", "old_string": "alpha", "new_string": "x" }),
            json!({ "path": "../outside.txt", "old_string": "a", "new_string": "b" }),
            json!({ "path": "notes.txt", "old_string": "A" }),
        ] {
            assert!(file_call(&root, "edit_file", &args).is_err(), "{args}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn structured_file_tools_read_json_and_csv_inside_workspace() {
        let root = temp_workspace("structured");
        fs::write(
            root.join("data.json"),
            r#"{"meta":{"name":"demo"},"items":[10,20,30]}"#,
        )
        .unwrap();
        fs::write(
            root.join("people.csv"),
            "name,city\nAlice,Paris\nBob,London\n",
        )
        .unwrap();

        let json_page = file_call(
            &root,
            "json_get",
            &json!({ "path": "data.json", "pointer": "/items", "offset": 1, "limit": 1 }),
        )
        .unwrap();
        assert_eq!(json_page["value"], json!([20]));
        assert_eq!(json_page["next_offset"], 2);
        assert_eq!(json_page["eof"], false);
        assert_eq!(json_page["truncated"], true);

        let csv_page = file_call(
            &root,
            "csv_read",
            &json!({ "path": "people.csv", "columns": ["city"], "offset": 0, "limit": 1 }),
        )
        .unwrap();
        assert_eq!(csv_page["columns"], json!(["city"]));
        assert_eq!(csv_page["rows"], json!([["Paris"]]));
        assert_eq!(csv_page["next_offset"], 1);
        assert_eq!(csv_page["eof"], false);

        for (tool, args) in [
            ("json_get", json!({ "path": "../data.json" })),
            ("csv_read", json!({ "path": "../people.csv" })),
            ("json_get", json!({ "path": "people.csv", "pointer": "/x" })),
            ("csv_read", json!({ "path": "data.json", "columns": ["missing"] })),
        ] {
            assert!(file_call(&root, tool, &args).is_err(), "{tool}: {args}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn file_search_is_literal_regex_filtered_and_bounded() {
        let root = temp_workspace("search");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/a.md"), "alpha beta\nGamma alpha\n").unwrap();
        fs::write(root.join("docs/notes.txt"), "no match here\n").unwrap();
        fs::write(root.join("docs/binary.dat"), b"alpha\0binary").unwrap();

        let found = file_call(&root, "search_files", &json!({ "query": "alpha" })).unwrap();
        assert_eq!(found["matches"].as_array().unwrap().len(), 2);
        assert_eq!(found["matches"][0]["path"], "docs/a.md");
        assert_eq!(found["matches"][0]["line"], 1);
        assert_eq!(found["matches"][0]["column"], 1);
        assert_eq!(found["matches"][0]["text"], "alpha beta");
        assert_eq!(found["matches"][1]["line"], 2);
        assert_eq!(found["matches"][1]["column"], 7);
        assert_eq!(found["truncated"], false);
        assert_eq!(found["files_scanned"], 2);
        assert_eq!(found["files_skipped"], 1);
        assert_eq!(found["lines_skipped"], 0);
        assert!(found["bytes_scanned"].as_u64().unwrap() > 0);

        let insensitive = file_call(
            &root,
            "search_files",
            &json!({ "query": "gamma", "case_sensitive": false }),
        )
        .unwrap();
        assert_eq!(insensitive["matches"].as_array().unwrap().len(), 1);
        assert_eq!(insensitive["matches"][0]["text"], "Gamma alpha");

        let regex = file_call(
            &root,
            "search_files",
            &json!({ "query": "alpha$", "regex": true }),
        )
        .unwrap();
        assert_eq!(regex["matches"].as_array().unwrap().len(), 1);
        assert_eq!(regex["matches"][0]["line"], 2);

        let filtered = file_call(
            &root,
            "search_files",
            &json!({
                "query": "a",
                "path": "docs",
                "file_glob": "*.md",
                "max_results": 1
            }),
        )
        .unwrap();
        assert_eq!(filtered["matches"].as_array().unwrap().len(), 1);
        assert_eq!(filtered["truncated"], true);
        let excluded = file_call(
            &root,
            "search_files",
            &json!({ "query": "alpha", "file_glob": "*.txt" }),
        )
        .unwrap();
        assert_eq!(excluded["matches"].as_array().unwrap().len(), 0);

        for args in [
            json!({}),
            json!({ "query": "" }),
            json!({ "query": "(", "regex": true }),
            json!({ "query": "alpha", "regex": "yes" }),
            json!({ "query": "alpha", "case_sensitive": "no" }),
            json!({ "query": "alpha", "path": "../outside" }),
            json!({ "query": "alpha", "path": 42 }),
            json!({ "query": "alpha", "file_glob": "docs/*.md" }),
            json!({ "query": "alpha", "max_results": 0 }),
            json!({ "query": "alpha", "max_results": 201 }),
        ] {
            assert!(file_call(&root, "search_files", &args).is_err(), "{args}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn read_file_pages_text_in_byte_ranges() {
        let root = temp_workspace("read-pages");
        // 120 000 bytes of three-byte characters: every page boundary needs care.
        let body = "€".repeat(40_000);
        fs::write(root.join("euro.txt"), &body).unwrap();

        let first = file_call(
            &root,
            "read_file",
            &json!({ "path": "euro.txt", "limit": 4096 }),
        )
        .unwrap();
        assert_eq!(first["offset"], 0);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["eof"], false);
        let mut text = first["text"].as_str().unwrap().to_string();
        // The cap lands inside a character, so the page stops one byte short.
        assert_eq!(text.len(), 4095);
        assert!(text.ends_with('€'));
        let mut next = first["next_offset"].as_u64().unwrap();
        assert_eq!(next, 4095);

        loop {
            let page = file_call(
                &root,
                "read_file",
                &json!({ "path": "euro.txt", "offset": next, "limit": 4096 }),
            )
            .unwrap();
            text.push_str(page["text"].as_str().unwrap());
            if page["eof"].as_bool().unwrap() {
                break;
            }
            next = page["next_offset"].as_u64().unwrap();
        }
        assert_eq!(text, body);

        // Files below the default page are returned whole.
        fs::write(root.join("small.txt"), "hello").unwrap();
        let small = file_call(&root, "read_file", &json!({ "path": "small.txt" })).unwrap();
        assert_eq!(small["text"], "hello");
        assert_eq!(small["eof"], true);
        assert_eq!(small["truncated"], false);

        // An explicit limit still stops at the platform maximum and reports the real size.
        fs::write(root.join("huge.txt"), "a".repeat(MAX_READ_BYTES + 5)).unwrap();
        let huge = file_call(
            &root,
            "read_file",
            &json!({ "path": "huge.txt", "limit": MAX_READ_BYTES }),
        )
        .unwrap();
        assert_eq!(huge["text"].as_str().unwrap().len(), MAX_READ_BYTES);
        assert_eq!(huge["bytes"], (MAX_READ_BYTES + 5) as u64);
        assert_eq!(huge["truncated"], true);

        assert!(file_call(
            &root,
            "read_file",
            &json!({ "path": "small.txt", "offset": 100 })
        )
        .is_err());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn gateway_does_not_cut_file_results_below_the_read_cap() {
        let root = temp_workspace("gateway-read");
        fs::write(root.join("big.txt"), "a".repeat(200 * 1024)).unwrap();
        let value = file_call(
            &root,
            "read_file",
            &json!({ "path": "big.txt", "limit": MAX_READ_BYTES }),
        )
        .unwrap();
        let (wrapped, _bytes, truncated) =
            wrap_result(value, MAX_READ_BYTES + RESULT_ENVELOPE_MARGIN);
        assert!(!truncated);
        let text = wrapped["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["truncated"], false);
        assert_eq!(parsed["text"].as_str().unwrap().len(), 200 * 1024);

        fs::write(root.join("huge.txt"), "a".repeat(300 * 1024)).unwrap();
        let value = file_call(
            &root,
            "read_file",
            &json!({ "path": "huge.txt", "limit": MAX_READ_BYTES }),
        )
        .unwrap();
        let (wrapped, _bytes, truncated) =
            wrap_result(value, MAX_READ_BYTES + RESULT_ENVELOPE_MARGIN);
        assert!(!truncated, "the read cap already reports truncation itself");
        let text = wrapped["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["truncated"], true);
        assert_eq!(parsed["text"].as_str().unwrap().len(), MAX_READ_BYTES);
        assert_eq!(parsed["bytes"], (300 * 1024) as u64);

        let _ = fs::remove_dir_all(root);
    }

    #[cfg(windows)]
    #[test]
    fn secret_env_mapping_rules() {
        assert!(env_name_ok("SERVICE_TOKEN"));
        assert!(env_name_ok("API_URL_2"));
        assert!(!env_name_ok("service_token"));
        assert!(!env_name_ok("SERVICE-TOKEN"));
        assert!(!env_name_ok(""));
        assert!(secret_name_ok("svc_token"));
        assert!(secret_name_ok("svc.token"));
        assert!(!secret_name_ok("svc token"));
        assert!(!secret_name_ok(""));
    }

    #[test]
    fn run_with_limits_feeds_stdin() {
        let mut command = Command::new("cmd");
        command
            .args(["/C", "findstr ."])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let run = run_with_limits(
            &mut command,
            Duration::from_secs(5),
            4096,
            Some(b"{\"query\":\"hello\"}\n"),
            None,
            None,
        )
        .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout);
        assert!(stdout.contains("hello"), "stdout was: {stdout}");
    }

    #[test]
    fn package_spec_uses_json_parameters() {
        let tool: ToolDef = serde_json::from_value(json!({
            "tool": "crm_lookup",
            "bin": "bin/crm.exe",
            "io": "json",
            "parameters": {
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"]
            }
        }))
        .unwrap();
        let spec = package_spec(&tool);
        assert_eq!(spec["inputSchema"]["properties"]["query"]["type"], "string");
        assert_eq!(spec["inputSchema"]["required"], json!(["query"]));

        let files: ToolDef = serde_json::from_value(json!({
            "tool": "docx_export",
            "bin": "bin/docx-export.exe"
        }))
        .unwrap();
        let spec = package_spec(&files);
        assert_eq!(spec["inputSchema"]["required"], json!(["input", "output"]));
    }

    #[test]
    fn cancel_marker_is_removed_after_the_call() {
        let dir = std::env::temp_dir().join(format!(
            "eco-proxy-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("tool.pid");
        let mut command = Command::new("cmd");
        command
            .args(["/C", "exit", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let run = run_with_limits(&mut command, Duration::from_secs(5), 1024, None, Some(&marker), None)
            .unwrap();
        assert!(run.status.success());
        assert!(!marker.exists(), "cancel marker must not outlive the tool call");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_output_is_spooled_for_later_reading() {
        let dir = std::env::temp_dir().join(format!("eco-spool-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut command = Command::new("cmd");
        command
            .args([
                "/C",
                "for /L %i in (1,1,4000) do @echo 0123456789012345678901234567890123456789",
            ])
            .stdin(Stdio::null());
        let run = run_with_limits(
            &mut command,
            Duration::from_secs(20),
            1024,
            None,
            None,
            Some((&dir, "req-1")),
        )
        .unwrap();
        assert!(run.overflowed, "output above the cap must be reported");
        let stdout_path = run.stdout_path.expect("spooled stdout must be kept");
        let size = fs::metadata(&stdout_path).unwrap().len();
        assert!(size > 100_000, "full output must stay on disk: {size}");
        let value = crate::artifacts::read_range(&stdout_path, 0, 64).unwrap();
        assert_eq!(value["text"].as_str().unwrap().len(), 64);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn package_runner_enforces_timeout_and_captures_output() {
        let mut ok = Command::new("cmd");
        ok.args(["/C", "echo", "hi"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let run = run_with_limits(&mut ok, Duration::from_secs(5), 1024, None, None, None).unwrap();
        assert!(run.status.success());
        assert!(String::from_utf8_lossy(&run.stdout).contains("hi"));

        let mut slow = Command::new("cmd");
        slow.args(["/C", "ping -n 20 127.0.0.1 >nul"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let run = run_with_limits(&mut slow, Duration::from_millis(200), 1024, None, None, None).unwrap();
        assert!(run.timed_out);
    }

    #[test]
    fn tool_limits_reset_per_turn_and_enforce_the_rate_window() {
        let mut state = ToolLimitState::default();
        enforce_tool_limits(&mut state, Some("t1"), Some(2), None, 100).unwrap();
        enforce_tool_limits(&mut state, Some("t1"), Some(2), None, 101).unwrap();
        assert!(enforce_tool_limits(&mut state, Some("t1"), Some(2), None, 102).is_err());
        // A new turn id resets the per-turn allowance.
        enforce_tool_limits(&mut state, Some("t2"), Some(2), None, 103).unwrap();
        assert_eq!(state.calls, 1);

        // The rate window spans turns and resets after a minute.
        let mut state = ToolLimitState::default();
        enforce_tool_limits(&mut state, Some("t1"), None, Some(2), 1000).unwrap();
        enforce_tool_limits(&mut state, Some("t2"), None, Some(2), 1001).unwrap();
        assert!(enforce_tool_limits(&mut state, Some("t3"), None, Some(2), 1002).is_err());
        enforce_tool_limits(&mut state, Some("t3"), None, Some(2), 1061).unwrap();
        assert_eq!(state.window_calls, 1);

        // Without a turn marker the per-turn limit cannot be evaluated, so
        // only the rate limit applies.
        let mut state = ToolLimitState::default();
        for now in 0..5 {
            enforce_tool_limits(&mut state, None, Some(1), None, now).unwrap();
        }
    }

    #[test]
    fn result_with_image_content_is_not_truncated_by_text_wrapper() {
        let result = json!({
            "content": [
                { "type": "text", "text": "{\"pages\":[1]}" },
                { "type": "image", "data": "A".repeat(400_000), "mimeType": "image/png" }
            ],
            "isError": false
        });
        let (wrapped, bytes, truncated) = wrap_result(result.clone(), 1024);
        assert_eq!(wrapped, result);
        assert!(!truncated);
        assert!(bytes > 400_000);
    }
}
