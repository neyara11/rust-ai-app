use crate::error::{msg, Error, Result};
use crate::proxy::{page_offset_limit, utf8_page};
use serde_json::{json, Value};
use std::fs;
use std::io::Read;
use std::path::Path;

const DEFAULT_LIST_ENTRIES: usize = 200;
const MAX_LIST_ENTRIES: usize = 500;
/// The declared size is checked before decompressing anything, and reads are
/// bounded by `take`, so a zip bomb cannot exhaust memory.
const MAX_ENTRY_BYTES: u64 = 16 * 1024 * 1024;

fn open(path: &Path) -> Result<zip::ZipArchive<fs::File>> {
    let file = fs::File::open(path)?;
    zip::ZipArchive::new(file).map_err(|e| Error::Msg(format!("not a ZIP archive: {e}")))
}

fn list_offset_limit(args: &Value) -> (u64, usize) {
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LIST_ENTRIES as u64)
        .clamp(1, MAX_LIST_ENTRIES as u64) as usize;
    (offset, limit)
}

/// Lists central-directory metadata without decompressing entries.
pub fn list(path: &Path, raw: &str, args: &Value) -> Result<Value> {
    let mut archive = open(path)?;
    let total = archive.len();
    let (offset, limit) = list_offset_limit(args);
    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
    if offset > total {
        return msg(format!(
            "offset {offset} is beyond the total entry count {total}"
        ));
    }
    let end = offset.saturating_add(limit).min(total);
    let mut entries = Vec::with_capacity(end - offset);
    for index in offset..end {
        let entry = archive
            .by_index(index)
            .map_err(|e| Error::Msg(format!("cannot list archive entry {index}: {e}")))?;
        entries.push(json!({
            "name": entry.name(),
            "type": if entry.is_dir() { "dir" } else { "file" },
            "bytes": entry.size(),
            "compressed_bytes": entry.compressed_size(),
            "encrypted": entry.encrypted()
        }));
    }
    let next_offset = end;
    Ok(json!({
        "path": raw,
        "entries": entries,
        "total_entries": total,
        "offset": offset,
        "next_offset": next_offset,
        "eof": next_offset >= total,
        "truncated": next_offset < total
    }))
}

/// Reads one UTF-8 text entry by name, one character-safe byte window at a time.
pub fn read(path: &Path, raw: &str, args: &Value) -> Result<Value> {
    let name = args
        .get("entry")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Msg("missing string argument entry".to_string()))?;
    let mut archive = open(path)?;
    let entry = match archive.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => {
            return msg(format!("entry '{name}' not found in archive"))
        }
        Err(e) => return msg(format!("cannot read archive entry '{name}': {e}")),
    };
    if entry.is_dir() {
        return msg(format!("entry '{name}' is a directory, not a text file"));
    }
    if entry.encrypted() {
        return msg(format!(
            "entry '{name}' is encrypted; encrypted archives are not supported"
        ));
    }
    let total = entry.size();
    if total > MAX_ENTRY_BYTES {
        return msg(format!(
            "archive entry '{name}' is too large to read ({total} bytes, limit {MAX_ENTRY_BYTES} bytes)"
        ));
    }
    let (offset, limit) = page_offset_limit(args);
    if offset > total {
        return msg(format!(
            "offset {offset} is beyond the entry size {total}"
        ));
    }
    let wanted = offset.saturating_add(limit as u64).saturating_add(4);
    let mut window = Vec::new();
    entry
        .take(wanted)
        .read_to_end(&mut window)
        .map_err(|e| Error::Msg(format!("cannot read archive entry '{name}': {e}")))?;
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    if start > window.len() {
        return msg(format!(
            "archive entry '{name}' is shorter than its declared size {total}"
        ));
    }
    let (text, next_offset) = utf8_page(&window[start..], offset, total, limit).map_err(|_| {
        Error::Msg(format!(
            "archive entry '{name}' is not UTF-8 text; zip_read reads text entries only"
        ))
    })?;
    Ok(json!({
        "path": raw,
        "entry": name,
        "text": text,
        "offset": offset,
        "next_offset": next_offset,
        "eof": next_offset >= total,
        "truncated": next_offset < total,
        "bytes": total
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::path::PathBuf;

    fn workspace(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eco-archive-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn archive_with(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let file = fs::File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("manifest.yaml", options).unwrap();
        zip.write_all("name: demo\nversion: 0.1.0\n".as_bytes()).unwrap();
        zip.add_directory("provider/", options).unwrap();
        zip.start_file("provider/demo.yaml", options).unwrap();
        zip.write_all("identity:\n  name: demo\n".as_bytes()).unwrap();
        zip.start_file("assets/logo.bin", options).unwrap();
        zip.write_all(&[0xff, 0xfe, 0x00, 0x01]).unwrap();
        zip.finish().unwrap();
        path
    }

    #[test]
    fn lists_entries_without_unpacking_and_pages_metadata() {
        let dir = workspace("list");
        let path = archive_with(&dir, "plugin.difypkg");
        let listed = list(&path, "plugin.difypkg", &json!({})).unwrap();
        assert_eq!(listed["total_entries"], 4);
        assert_eq!(listed["eof"], true);
        assert_eq!(listed["truncated"], false);
        let entries = listed["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 4);
        let manifest = entries.iter().find(|e| e["name"] == "manifest.yaml").unwrap();
        assert_eq!(manifest["type"], "file");
        assert_eq!(manifest["bytes"], "name: demo\nversion: 0.1.0\n".len());
        assert_eq!(manifest["encrypted"], false);
        let provider = entries.iter().find(|e| e["name"] == "provider/").unwrap();
        assert_eq!(provider["type"], "dir");

        let first = list(&path, "plugin.difypkg", &json!({ "limit": 2 })).unwrap();
        assert_eq!(first["entries"].as_array().unwrap().len(), 2);
        assert_eq!(first["next_offset"], 2);
        assert_eq!(first["eof"], false);
        assert_eq!(first["truncated"], true);
        let rest = list(
            &path,
            "plugin.difypkg",
            &json!({ "offset": 2, "limit": 10 }),
        )
        .unwrap();
        assert_eq!(rest["entries"].as_array().unwrap().len(), 2);
        assert_eq!(rest["eof"], true);
        assert!(list(&path, "plugin.difypkg", &json!({ "offset": 99 })).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_utf8_text_in_character_safe_pages() {
        let dir = workspace("read");
        let path = dir.join("sample.zip");
        let text = "Привет, мир!\nвторая строка — тире\nlast line\n";
        {
            let file = fs::File::create(&path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("docs/readme.txt", options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let mut offset = 0u64;
        let mut collected = String::new();
        let mut pages = 0;
        loop {
            let page = read(
                &path,
                "sample.zip",
                &json!({ "entry": "docs/readme.txt", "offset": offset, "limit": 7 }),
            )
            .unwrap();
            let chunk = page["text"].as_str().unwrap();
            assert!(chunk.len() <= 7);
            collected.push_str(chunk);
            pages += 1;
            if page["eof"].as_bool().unwrap() {
                assert_eq!(page["truncated"], false);
                break;
            }
            let next = page["next_offset"].as_u64().unwrap();
            assert!(next > offset, "pagination must advance");
            offset = next;
            assert!(pages < 100, "pagination did not converge");
        }
        assert!(pages > 3);
        assert_eq!(collected, text);
        let full = read(&path, "sample.zip", &json!({ "entry": "docs/readme.txt" })).unwrap();
        assert_eq!(full["text"], text);
        assert_eq!(full["bytes"], text.len() as u64);
        assert_eq!(
            read(
                &path,
                "sample.zip",
                &json!({ "entry": "docs/readme.txt", "offset": full["bytes"] })
            )
            .unwrap()["text"],
            ""
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_binary_directories_missing_entries_and_non_zip_files() {
        let dir = workspace("errors");
        let path = archive_with(&dir, "plugin.difypkg");
        let binary =
            read(&path, "plugin.difypkg", &json!({ "entry": "assets/logo.bin" })).unwrap_err();
        assert!(binary.to_string().contains("not UTF-8 text"));
        assert!(read(&path, "plugin.difypkg", &json!({ "entry": "provider/" })).is_err());
        assert!(read(&path, "plugin.difypkg", &json!({ "entry": "missing.yaml" })).is_err());
        assert!(read(&path, "plugin.difypkg", &json!({})).is_err());
        assert!(read(
            &path,
            "plugin.difypkg",
            &json!({ "entry": "manifest.yaml", "offset": 999 })
        )
        .is_err());

        let not_zip = dir.join("plain.zip");
        fs::write(&not_zip, b"not an archive").unwrap();
        let error = list(&not_zip, "plain.zip", &json!({})).unwrap_err();
        assert!(error.to_string().contains("not a ZIP archive"));
        let _ = fs::remove_dir_all(&dir);
    }
}
