//! Structured, read-only views over JSON and CSV files in the workspace.
//!
//! JSON is traversed with RFC 6901 pointers; CSV is parsed locally (quoted
//! fields, escaped quotes, embedded line breaks). Results are bounded so a
//! single tool response stays below the engine's inline-output cutoff.

use crate::error::{msg, Error, Result};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

pub const MAX_RESULT_BYTES: usize = 40 * 1024;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_JSON_ITEMS: usize = 50;
pub const MAX_JSON_ITEMS: usize = 200;
pub const DEFAULT_CSV_ROWS: usize = 50;
pub const MAX_CSV_ROWS: usize = 500;

fn read_text(path: &Path) -> Result<String> {
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_FILE_BYTES {
        return msg(format!(
            "file is too large for structured reading ({} bytes, limit {MAX_FILE_BYTES})",
            metadata.len()
        ));
    }
    let bytes = fs::read(path)?;
    let text =
        String::from_utf8(bytes).map_err(|_| Error::Msg("file is not UTF-8 text".to_string()))?;
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEncoding {
    Utf8,
    Utf16Le,
    Utf16Be,
    Windows1251,
    Windows1252,
    Cp866,
}

impl TextEncoding {
    fn label(self) -> &'static str {
        match self {
            TextEncoding::Utf8 => "utf-8",
            TextEncoding::Utf16Le => "utf-16le",
            TextEncoding::Utf16Be => "utf-16be",
            TextEncoding::Windows1251 => "windows-1251",
            TextEncoding::Windows1252 => "windows-1252",
            TextEncoding::Cp866 => "cp866",
        }
    }

    fn parse(raw: &str) -> Result<Option<Self>> {
        let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "auto" => Ok(None),
            "utf-8" | "utf8" => Ok(Some(TextEncoding::Utf8)),
            "utf-16le" | "utf16le" | "utf-16-le" => Ok(Some(TextEncoding::Utf16Le)),
            "utf-16be" | "utf16be" | "utf-16-be" => Ok(Some(TextEncoding::Utf16Be)),
            "windows-1251" | "windows1251" | "cp1251" | "win1251" => {
                Ok(Some(TextEncoding::Windows1251))
            }
            "windows-1252" | "windows1252" | "cp1252" | "win1252" => {
                Ok(Some(TextEncoding::Windows1252))
            }
            "cp866" | "ibm866" | "866" | "oem866" => Ok(Some(TextEncoding::Cp866)),
            _ => msg(format!(
                "unsupported encoding '{raw}'; supported: auto, utf-8, utf-16le, utf-16be, windows-1251, windows-1252, cp866"
            )),
        }
    }
}

struct DecodedText {
    text: String,
    encoding: &'static str,
    auto: bool,
    source: &'static str,
    warning: Option<&'static str>,
}

fn decode_utf16(bytes: &[u8], little_endian: bool, label: &str) -> Result<String> {
    if bytes.len() % 2 != 0 {
        return msg(format!("input is not valid {label}: odd byte length"));
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    String::from_utf16(&units)
        .map_err(|_| Error::Msg(format!("input is not valid {label}: unpaired surrogate")))
}

#[cfg(windows)]
fn decode_codepage(bytes: &[u8], codepage: u32, label: &str) -> Result<String> {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, MB_ERR_INVALID_CHARS};
    if bytes.is_empty() {
        return Ok(String::new());
    }
    let length = i32::try_from(bytes.len())
        .map_err(|_| Error::Msg(format!("input is too large to decode as {label}")))?;
    let flags = MB_ERR_INVALID_CHARS;
    let required = unsafe {
        MultiByteToWideChar(
            codepage,
            flags,
            bytes.as_ptr(),
            length,
            std::ptr::null_mut(),
            0,
        )
    };
    if required <= 0 {
        return msg(format!("input is not valid {label} text"));
    }
    let mut wide = vec![0u16; required as usize];
    let written = unsafe {
        MultiByteToWideChar(
            codepage,
            flags,
            bytes.as_ptr(),
            length,
            wide.as_mut_ptr(),
            required,
        )
    };
    if written <= 0 {
        return msg(format!("input is not valid {label} text"));
    }
    wide.truncate(written as usize);
    String::from_utf16(&wide)
        .map_err(|_| Error::Msg(format!("input is not valid {label} text")))
}

#[cfg(not(windows))]
fn decode_codepage(_bytes: &[u8], _codepage: u32, label: &str) -> Result<String> {
    msg(format!(
        "decoding {label} requires Windows codepage support"
    ))
}

fn decode_explicit(bytes: &[u8], encoding: TextEncoding) -> Result<String> {
    match encoding {
        TextEncoding::Utf8 => {
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
            String::from_utf8(bytes.to_vec())
                .map_err(|_| Error::Msg("input is not valid utf-8 text".to_string()))
        }
        TextEncoding::Utf16Le => {
            let bytes = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
            decode_utf16(bytes, true, "utf-16le")
        }
        TextEncoding::Utf16Be => {
            let bytes = bytes.strip_prefix(&[0xfe, 0xff]).unwrap_or(bytes);
            decode_utf16(bytes, false, "utf-16be")
        }
        TextEncoding::Windows1251 => decode_codepage(bytes, 1251, "windows-1251"),
        TextEncoding::Windows1252 => decode_codepage(bytes, 1252, "windows-1252"),
        TextEncoding::Cp866 => decode_codepage(bytes, 866, "cp866"),
    }
}

fn decode_auto(bytes: &[u8]) -> Result<DecodedText> {
    if let Some(rest) = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]) {
        let text = String::from_utf8(rest.to_vec())
            .map_err(|_| Error::Msg("input has a UTF-8 BOM but is not valid UTF-8".to_string()))?;
        return Ok(DecodedText {
            text,
            encoding: "utf-8",
            auto: true,
            source: "bom",
            warning: None,
        });
    }
    if let Some(rest) = bytes.strip_prefix(&[0xff, 0xfe]) {
        return Ok(DecodedText {
            text: decode_utf16(rest, true, "utf-16le")?,
            encoding: "utf-16le",
            auto: true,
            source: "bom",
            warning: None,
        });
    }
    if let Some(rest) = bytes.strip_prefix(&[0xfe, 0xff]) {
        return Ok(DecodedText {
            text: decode_utf16(rest, false, "utf-16be")?,
            encoding: "utf-16be",
            auto: true,
            source: "bom",
            warning: None,
        });
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Ok(DecodedText {
            text: text.to_string(),
            encoding: "utf-8",
            auto: true,
            source: "utf-8",
            warning: None,
        });
    }
    match decode_codepage(bytes, 1251, "windows-1251") {
        Ok(text) => Ok(DecodedText {
            text,
            encoding: "windows-1251",
            auto: true,
            source: "fallback",
            warning: Some(
                "кодировка не указана: автоматически выбрана windows-1251; если файл в другой кодировке (например, cp866 или windows-1252), передай encoding явно",
            ),
        }),
        Err(_) => msg(
            "file is not valid UTF-8 and could not be decoded as windows-1251; pass encoding explicitly (supported: utf-8, utf-16le, utf-16be, windows-1251, windows-1252, cp866)",
        ),
    }
}

fn read_csv_text(path: &Path, args: &Value) -> Result<DecodedText> {
    let requested = match args.get("encoding") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => TextEncoding::parse(value)?,
        Some(_) => return msg("encoding must be a string"),
    };
    let metadata = fs::metadata(path)?;
    if metadata.len() > MAX_FILE_BYTES {
        return msg(format!(
            "file is too large for structured reading ({} bytes, limit {MAX_FILE_BYTES})",
            metadata.len()
        ));
    }
    let bytes = fs::read(path)?;
    let mut decoded = match requested {
        Some(encoding) => DecodedText {
            text: decode_explicit(&bytes, encoding)?,
            encoding: encoding.label(),
            auto: false,
            source: "explicit",
            warning: None,
        },
        None => decode_auto(&bytes)?,
    };
    if decoded.text.starts_with('\u{feff}') {
        decoded.text = decoded.text.trim_start_matches('\u{feff}').to_string();
    }
    Ok(decoded)
}

fn compact_len(value: &Value) -> usize {
    serde_json::to_string(value)
        .map(|text| text.len())
        .unwrap_or(usize::MAX)
}

fn optional_bool(args: &Value, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => msg(format!("{key} must be a boolean")),
    }
}

fn optional_usize(
    args: &Value,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize> {
    match args.get(key) {
        None => Ok(default),
        Some(value) => match value.as_u64() {
            Some(number) if number >= min as u64 && number <= max as u64 => Ok(number as usize),
            _ => msg(format!("{key} must be an integer between {min} and {max}")),
        },
    }
}

fn json_array_page(
    path: &str,
    pointer: &str,
    items: &[Value],
    offset: usize,
    limit: usize,
    total: usize,
) -> Value {
    let next_offset = offset + items.len();
    json!({
        "path": path,
        "pointer": pointer,
        "value": items,
        "offset": offset,
        "limit": limit,
        "next_offset": next_offset,
        "total_items": total,
        "eof": next_offset >= total,
        "truncated": next_offset < total
    })
}

/// Selects a JSON Pointer and pages arrays without returning an unbounded blob.
pub fn json_get(path: &Path, raw_path: &str, args: &Value) -> Result<Value> {
    let pointer = match args.get("pointer") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(_) => return msg("pointer must be a string"),
    };
    if !pointer.is_empty() && !pointer.starts_with('/') {
        return msg("JSON pointer must be empty for the root or start with '/'");
    }
    let text = read_text(path)?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|error| Error::Msg(format!("invalid JSON: {error}")))?;
    let selected = if pointer.is_empty() {
        &root
    } else {
        root.pointer(&pointer)
            .ok_or_else(|| Error::Msg(format!("JSON pointer '{pointer}' was not found")))?
    };

    let Some(array) = selected.as_array() else {
        if args.get("offset").is_some() || args.get("limit").is_some() {
            return msg("offset and limit apply only when the selected JSON value is an array");
        }
        let response = json!({
            "path": raw_path,
            "pointer": pointer,
            "value": selected
        });
        if compact_len(&response) > MAX_RESULT_BYTES {
            return msg(format!(
                "selected JSON value is too large (limit {MAX_RESULT_BYTES} bytes); use a more specific pointer"
            ));
        }
        return Ok(response);
    };

    let offset = optional_usize(args, "offset", 0, 0, usize::MAX)?;
    let limit = optional_usize(args, "limit", DEFAULT_JSON_ITEMS, 1, MAX_JSON_ITEMS)?;
    if offset > array.len() {
        return msg(format!(
            "offset {offset} is beyond array length {}",
            array.len()
        ));
    }
    let mut items: Vec<Value> = Vec::new();
    for item in array.iter().skip(offset).take(limit) {
        items.push(item.clone());
        let response = json_array_page(raw_path, &pointer, &items, offset, limit, array.len());
        if compact_len(&response) > MAX_RESULT_BYTES {
            items.pop();
            if items.is_empty() {
                return msg(format!(
                    "selected JSON item is too large (limit {MAX_RESULT_BYTES} bytes); use a more specific pointer"
                ));
            }
            break;
        }
    }
    Ok(json_array_page(
        raw_path,
        &pointer,
        &items,
        offset,
        limit,
        array.len(),
    ))
}

fn parse_csv(text: &str, delimiter: char) -> Result<Vec<Vec<String>>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;
    let mut after_quote = false;
    let mut field_started = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_quotes = false;
                    after_quote = true;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        if after_quote {
            if ch == delimiter {
                row.push(std::mem::take(&mut field));
                after_quote = false;
                field_started = false;
            } else if ch == '\r' || ch == '\n' {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                after_quote = false;
                field_started = false;
            } else {
                return msg(format!(
                    "invalid CSV: unexpected character after a closing quote (line {})",
                    rows.len() + 1
                ));
            }
            continue;
        }
        if ch == '"' {
            if field_started {
                return msg(format!(
                    "invalid CSV: unexpected quote inside an unquoted field (line {})",
                    rows.len() + 1
                ));
            }
            in_quotes = true;
            field_started = true;
        } else if ch == delimiter {
            row.push(std::mem::take(&mut field));
            field_started = false;
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            if !row.is_empty() || field_started || !field.is_empty() {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            field_started = false;
        } else {
            field.push(ch);
            field_started = true;
        }
    }
    if in_quotes {
        return msg(format!(
            "invalid CSV: unterminated quoted field (line {})",
            rows.len() + 1
        ));
    }
    if after_quote || !row.is_empty() || field_started || !field.is_empty() {
        row.push(std::mem::take(&mut field));
        rows.push(std::mem::take(&mut row));
    }
    Ok(rows)
}

struct CsvPageContext<'a> {
    raw_path: &'a str,
    delimiter: char,
    all_columns: &'a [String],
    columns: &'a [String],
    offset: usize,
    limit: usize,
    total_rows: usize,
    encoding: &'a str,
    encoding_auto: bool,
    encoding_source: &'a str,
    warning: Option<&'a str>,
}

fn csv_response(context: &CsvPageContext<'_>, rows: &[Vec<String>]) -> Value {
    let CsvPageContext {
        raw_path,
        delimiter,
        all_columns,
        columns,
        offset,
        limit,
        total_rows,
        encoding,
        encoding_auto,
        encoding_source,
        warning,
    } = context;
    let next_offset = offset + rows.len();
    let mut response = json!({
        "path": raw_path,
        "delimiter": delimiter.to_string(),
        "encoding": encoding,
        "encoding_auto": encoding_auto,
        "encoding_source": encoding_source,
        "columns": columns,
        "all_columns": all_columns,
        "offset": offset,
        "limit": limit,
        "next_offset": next_offset,
        "total_rows": total_rows,
        "eof": next_offset >= *total_rows,
        "truncated": next_offset < *total_rows,
        "rows": rows
    });
    if let Some(warning) = warning {
        response["warning"] = json!(warning);
    }
    response
}

/// Reads a bounded row page from a CSV in UTF-8, UTF-16 or an office codepage.
pub fn csv_read(path: &Path, raw_path: &str, args: &Value) -> Result<Value> {
    let delimiter = match args.get("delimiter") {
        None | Some(Value::Null) => ',',
        Some(Value::String(value)) if value.chars().count() == 1 => {
            let delimiter = value.chars().next().unwrap();
            if delimiter == '"' || delimiter == '\r' || delimiter == '\n' {
                return msg("delimiter cannot be a quote or a line break");
            }
            delimiter
        }
        Some(_) => return msg("delimiter must be a single character"),
    };
    let has_header = optional_bool(args, "has_header", true)?;
    let offset = optional_usize(args, "offset", 0, 0, usize::MAX)?;
    let limit = optional_usize(args, "limit", DEFAULT_CSV_ROWS, 1, MAX_CSV_ROWS)?;
    let decoded = read_csv_text(path, args)?;
    let mut rows = parse_csv(&decoded.text, delimiter)?;
    if rows.is_empty() {
        return msg("CSV is empty");
    }

    let header: Vec<String>;
    let data: Vec<Vec<String>>;
    if has_header {
        header = rows.remove(0);
        data = rows;
    } else {
        let width = rows.iter().map(Vec::len).max().unwrap_or(0);
        if width == 0 {
            return msg("CSV is empty");
        }
        header = (1..=width).map(|index| format!("column_{index}")).collect();
        data = rows;
    }
    if header.is_empty() {
        return msg("CSV header is empty");
    }
    for (index, row) in data.iter().enumerate() {
        if row.len() != header.len() {
            let physical_line = index + if has_header { 2 } else { 1 };
            return msg(format!(
                "CSV row {physical_line} has {} columns, expected {}",
                row.len(),
                header.len()
            ));
        }
    }
    let total_rows = data.len();
    if offset > total_rows {
        return msg(format!(
            "offset {offset} is beyond CSV row count {total_rows}"
        ));
    }

    let (columns, indices): (Vec<String>, Vec<usize>) = match args.get("columns") {
        None | Some(Value::Null) => (header.clone(), (0..header.len()).collect()),
        Some(Value::Array(requested)) if !requested.is_empty() => {
            let mut names = Vec::new();
            let mut indices = Vec::new();
            for value in requested {
                let Some(name) = value.as_str() else {
                    return msg("columns must contain strings");
                };
                let Some(index) = header.iter().position(|column| column == name) else {
                    return msg(format!(
                        "column '{name}' not found; available: {}",
                        header.join(", ")
                    ));
                };
                names.push(name.to_string());
                indices.push(index);
            }
            (names, indices)
        }
        Some(Value::Array(_)) => return msg("columns must not be empty"),
        Some(_) => return msg("columns must be an array of strings"),
    };

    let page = CsvPageContext {
        raw_path,
        delimiter,
        all_columns: &header,
        columns: &columns,
        offset,
        limit,
        total_rows,
        encoding: decoded.encoding,
        encoding_auto: decoded.auto,
        encoding_source: decoded.source,
        warning: decoded.warning,
    };
    let end = (offset + limit).min(total_rows);
    let mut emitted: Vec<Vec<String>> = Vec::new();
    for row in &data[offset..end] {
        let projected: Vec<String> = indices.iter().map(|index| row[*index].clone()).collect();
        emitted.push(projected);
        let response = csv_response(&page, &emitted);
        if compact_len(&response) > MAX_RESULT_BYTES {
            emitted.pop();
            if emitted.is_empty() {
                return msg(format!(
                    "selected CSV row is too large (limit {MAX_RESULT_BYTES} bytes); select fewer columns or reduce limit"
                ));
            }
            break;
        }
    }
    Ok(csv_response(&page, &emitted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_file(tag: &str, name: &str, content: &[u8]) -> (PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("eco-structured-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join(name);
        fs::write(&path, content).unwrap();
        (root, path)
    }

    #[test]
    fn parses_quoted_csv_fields_and_embedded_line_breaks() {
        let rows = parse_csv(
            "name,note,empty\r\n\"Alice\",\"a, b\",\"\"\r\nBob,\"line 1\nline 2 with \"\"quotes\"\"\",x\r\n",
            ',',
        )
        .unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0], ["name", "note", "empty"]);
        assert_eq!(rows[1], ["Alice", "a, b", ""]);
        assert_eq!(rows[2], ["Bob", "line 1\nline 2 with \"quotes\"", "x"]);
        let semicolon = parse_csv("a;b\n1;2\n", ';').unwrap();
        assert_eq!(semicolon, [["a", "b"], ["1", "2"]]);
        assert!(parse_csv("a\n\"unterminated", ',').is_err());
        assert!(parse_csv("a\nb\"c\n", ',').is_err());
    }

    #[test]
    fn json_pointer_and_array_paging() {
        let (root, path) = temp_file(
            "json",
            "data.json",
            br#"{"meta":{"name":"demo"},"items":[1,2,3,4,5]}"#,
        );
        let meta = json_get(&path, "data.json", &json!({"pointer":"/meta/name"})).unwrap();
        assert_eq!(meta["value"], "demo");
        let page = json_get(
            &path,
            "data.json",
            &json!({"pointer":"/items","offset":1,"limit":2}),
        )
        .unwrap();
        assert_eq!(page["value"], json!([2, 3]));
        assert_eq!(page["next_offset"], 3);
        assert_eq!(page["eof"], false);
        assert_eq!(page["truncated"], true);
        assert_eq!(page["total_items"], 5);
        assert!(json_get(&path, "data.json", &json!({"pointer":"/missing"})).is_err());
        assert!(json_get(&path, "data.json", &json!({"pointer":"items"})).is_err());
        assert!(json_get(
            &path,
            "data.json",
            &json!({"pointer":"/meta/name","limit":1})
        )
        .is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn json_output_is_bounded_by_items_or_single_value_limit() {
        let big = "x".repeat(MAX_RESULT_BYTES + 100);
        let (root, path) = temp_file(
            "json-bounds",
            "data.json",
            format!("{{\"big\":\"{big}\",\"items\":[\"{big}\",\"small\"]}}").as_bytes(),
        );
        let error = json_get(&path, "data.json", &json!({"pointer":"/big"})).unwrap_err();
        assert!(error.to_string().contains("too large"));
        let error =
            json_get(&path, "data.json", &json!({"pointer":"/items","limit":2})).unwrap_err();
        assert!(error.to_string().contains("too large"));
        let page = json_get(&path, "data.json", &json!({"pointer":"/items","offset":1})).unwrap();
        assert_eq!(page["value"], json!(["small"]));
        assert_eq!(page["eof"], true);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn csv_read_projects_columns_pages_and_reports_shape_errors() {
        let (root, path) = temp_file(
            "csv",
            "people.csv",
            b"name,age,city\nAlice,30,Paris\nBob,25,London\nCara,40,Rome\n",
        );
        let page = csv_read(
            &path,
            "people.csv",
            &json!({"columns":["city","name"],"offset":1,"limit":1}),
        )
        .unwrap();
        assert_eq!(page["columns"], json!(["city", "name"]));
        assert_eq!(page["all_columns"], json!(["name", "age", "city"]));
        assert_eq!(page["rows"], json!([["London", "Bob"]]));
        assert_eq!(page["offset"], 1);
        assert_eq!(page["next_offset"], 2);
        assert_eq!(page["total_rows"], 3);
        assert_eq!(page["eof"], false);
        assert_eq!(page["truncated"], true);

        let no_header =
            csv_read(&path, "people.csv", &json!({"has_header":false,"limit":1})).unwrap();
        assert_eq!(
            no_header["columns"],
            json!(["column_1", "column_2", "column_3"])
        );
        assert_eq!(no_header["rows"], json!([["name", "age", "city"]]));
        assert_eq!(no_header["total_rows"], 4);
        assert!(csv_read(&path, "people.csv", &json!({"columns":["missing"]})).is_err());
        assert!(csv_read(&path, "people.csv", &json!({"offset":9})).is_err());
        assert!(csv_read(&path, "people.csv", &json!({"delimiter":"::"})).is_err());
        assert!(csv_read(&path, "people.csv", &json!({"columns":[]})).is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn csv_bom_semicolon_and_ragged_rows() {
        let (root, path) = temp_file(
            "csv-bom",
            "data.csv",
            "\u{feff}name;value\r\nA;1\r\nB;2\r\n".as_bytes(),
        );
        let page = csv_read(&path, "data.csv", &json!({"delimiter":";"})).unwrap();
        assert_eq!(page["columns"], json!(["name", "value"]));
        assert_eq!(page["rows"], json!([["A", "1"], ["B", "2"]]));
        let (bad_root, bad_path) = temp_file("csv-bad", "bad.csv", b"a,b\n1\n");
        assert!(csv_read(&bad_path, "bad.csv", &json!({})).is_err());
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(bad_root);
    }

    #[test]
    fn csv_reads_windows1251_with_semicolon_and_comma_and_reports_encoding() {
        let cp1251: [u8; 38] = [
            200, 236, 255, 59, 195, 238, 240, 238, 228, 13, 10, 200, 226, 224, 237, 59, 204, 238,
            241, 234, 226, 224, 13, 10, 207, 184, 242, 240, 59, 202, 224, 231, 224, 237, 252, 13,
            10, 0,
        ];
        let bytes = &cp1251[..37];
        let (root, path) = temp_file("csv-1251", "report.csv", bytes);
        let auto = csv_read(
            &path,
            "report.csv",
            &json!({"delimiter":";","offset":1,"limit":1}),
        )
        .unwrap();
        assert_eq!(auto["encoding"], "windows-1251");
        assert_eq!(auto["encoding_auto"], true);
        assert_eq!(auto["encoding_source"], "fallback");
        assert!(auto["warning"].as_str().unwrap().contains("windows-1251"));
        assert_eq!(auto["columns"], json!(["Имя", "Город"]));
        assert_eq!(auto["rows"], json!([["Пётр", "Казань"]]));
        assert_eq!(auto["total_rows"], 2);
        assert_eq!(auto["next_offset"], 2);
        assert_eq!(auto["eof"], true);
        assert_eq!(fs::read(&path).unwrap(), bytes, "source file bytes must not change");

        let explicit = csv_read(
            &path,
            "report.csv",
            &json!({"delimiter":";","encoding":"windows-1251"}),
        )
        .unwrap();
        assert_eq!(explicit["encoding"], "windows-1251");
        assert_eq!(explicit["encoding_auto"], false);
        assert_eq!(explicit["encoding_source"], "explicit");
        assert!(explicit.get("warning").is_none());
        assert_eq!(
            explicit["rows"],
            json!([["Иван", "Москва"], ["Пётр", "Казань"]])
        );

        let comma: [u8; 36] = [
            227, 238, 240, 238, 228, 44, 237, 224, 241, 229, 235, 229, 237, 232, 229, 13, 10, 204,
            238, 241, 234, 226, 224, 44, 49, 51, 48, 48, 48, 48, 48, 48, 13, 10, 0, 0,
        ];
        let comma = &comma[..34];
        fs::write(&path, comma).unwrap();
        let page = csv_read(&path, "report.csv", &json!({})).unwrap();
        assert_eq!(page["encoding"], "windows-1251");
        assert_eq!(page["columns"], json!(["город", "население"]));
        assert_eq!(page["rows"], json!([["Москва", "13000000"]]));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn csv_decodes_utf16_boms_and_explicit_legacy_codepages() {
        let text = "name,note\r\nАнна,\"строка 1\nстрока 2\"\r\n";
        let mut le = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            le.extend_from_slice(&unit.to_le_bytes());
        }
        let (root, path) = temp_file("csv-utf16le", "data.csv", &le);
        let page = csv_read(&path, "data.csv", &json!({})).unwrap();
        assert_eq!(page["encoding"], "utf-16le");
        assert_eq!(page["encoding_auto"], true);
        assert_eq!(page["encoding_source"], "bom");
        assert_eq!(page["columns"], json!(["name", "note"]));
        assert_eq!(page["rows"], json!([["Анна", "строка 1\nстрока 2"]]));
        assert!(page.get("warning").is_none());
        assert_eq!(fs::read(&path).unwrap(), le);

        let mut be = vec![0xfe, 0xff];
        for unit in text.encode_utf16() {
            be.extend_from_slice(&unit.to_be_bytes());
        }
        fs::write(&path, &be).unwrap();
        let page = csv_read(&path, "data.csv", &json!({})).unwrap();
        assert_eq!(page["encoding"], "utf-16be");
        assert_eq!(page["encoding_source"], "bom");
        assert_eq!(page["rows"], json!([["Анна", "строка 1\nстрока 2"]]));

        let utf8_bom = b"\xef\xbb\xbfname,value\r\nA,1\r\n";
        fs::write(&path, utf8_bom).unwrap();
        let page = csv_read(&path, "data.csv", &json!({})).unwrap();
        assert_eq!(page["encoding"], "utf-8");
        assert_eq!(page["encoding_source"], "bom");
        assert_eq!(page["rows"], json!([["A", "1"]]));

        let plain = b"name,value\r\nA,1\r\n";
        fs::write(&path, plain).unwrap();
        let page = csv_read(&path, "data.csv", &json!({})).unwrap();
        assert_eq!(page["encoding"], "utf-8");
        assert_eq!(page["encoding_source"], "utf-8");
        assert_eq!(page["rows"], json!([["A", "1"]]));

        let cp1251 = [200, 236, 255, 59, 195, 238, 240, 238, 228, 13, 10];
        fs::write(&path, cp1251).unwrap();
        assert_eq!(
            decode_explicit(&cp1251, TextEncoding::Windows1251).unwrap(),
            "Имя;Город\r\n"
        );
        assert_eq!(
            decode_explicit(
                &[143, 224, 168, 162, 165, 226, 44, 32, 172, 168, 224],
                TextEncoding::Cp866
            )
            .unwrap(),
            "Привет, мир"
        );
        assert_eq!(
            decode_explicit(b"caf\xe9;na\xefve", TextEncoding::Windows1252).unwrap(),
            "café;naïve"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn csv_rejects_unknown_or_mismatched_encodings() {
        let cp1251 = [200, 236, 255, 59, 195, 238, 240, 238, 228, 13, 10];
        let (root, path) = temp_file("csv-encoding-errors", "data.csv", &cp1251);
        let unknown = csv_read(&path, "data.csv", &json!({"encoding":"klingon"}))
            .unwrap_err()
            .to_string();
        assert!(unknown.contains("unsupported encoding"));
        assert!(unknown.contains("windows-1251"));
        let wrong = csv_read(&path, "data.csv", &json!({"encoding":"utf-8"}))
            .unwrap_err()
            .to_string();
        assert!(wrong.contains("not valid utf-8"));
        fs::write(&path, [0xff, 0xfe, 0x41]).unwrap();
        assert!(csv_read(&path, "data.csv", &json!({})).is_err());
        assert!(csv_read(&path, "data.csv", &json!({"encoding":"utf-16le"})).is_err());
        assert!(csv_read(&path, "data.csv", &json!({"encoding":42})).is_err());
        assert_eq!(fs::read(&path).unwrap(), vec![0xff, 0xfe, 0x41]);
        let _ = fs::remove_dir_all(root);
    }
}
