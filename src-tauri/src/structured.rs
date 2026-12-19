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
    } = context;
    let next_offset = offset + rows.len();
    json!({
        "path": raw_path,
        "delimiter": delimiter.to_string(),
        "columns": columns,
        "all_columns": all_columns,
        "offset": offset,
        "limit": limit,
        "next_offset": next_offset,
        "total_rows": total_rows,
        "eof": next_offset >= *total_rows,
        "truncated": next_offset < *total_rows,
        "rows": rows
    })
}

/// Reads a bounded row page from a UTF-8 CSV, optionally projecting columns.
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
    let text = read_text(path)?;
    let mut rows = parse_csv(&text, delimiter)?;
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
}
