//! Bounded, read-only content search inside the workspace.
//!
//! The search runs in-process with the linear-time `regex` crate: no external
//! ripgrep binary or user-supplied command-line flags are involved. Walking
//! never follows symlinks, skips hidden entries and common generated trees,
//! and caps files, bytes read, and returned matches.

use crate::error::{msg, Error, Result};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub const MAX_QUERY_BYTES: usize = 512;
pub const MAX_RESULTS: usize = 200;
pub const DEFAULT_RESULTS: usize = 50;
const MAX_MATCH_TEXT_CHARS: usize = 300;
const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_SCAN_BYTES: u64 = 128 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8192;
const READER_BUFFER_BYTES: usize = 64 * 1024;
const MAX_FILES: usize = 10_000;
const MAX_ENTRIES: usize = 50_000;
const MAX_DEPTH: usize = 32;
const REGEX_SIZE_LIMIT: usize = 4 * 1024 * 1024;
const REGEX_DFA_LIMIT: usize = 8 * 1024 * 1024;

pub struct SearchRequest<'a> {
    pub query: &'a str,
    pub regex: bool,
    pub case_sensitive: bool,
    pub file_glob: Option<&'a str>,
    pub max_results: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub path: String,
    pub line: usize,
    pub column: usize,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchOutcome {
    pub matches: Vec<SearchHit>,
    pub truncated: bool,
    pub files_scanned: usize,
    pub files_skipped: usize,
    pub lines_skipped: usize,
    pub bytes_scanned: u64,
}

fn compile_query(request: &SearchRequest<'_>) -> Result<Regex> {
    if request.query.is_empty() {
        return msg("query is empty");
    }
    if request.query.len() > MAX_QUERY_BYTES {
        return msg(format!(
            "query is too long ({} bytes, limit {MAX_QUERY_BYTES})",
            request.query.len()
        ));
    }
    let pattern = if request.regex {
        request.query.to_string()
    } else {
        regex::escape(request.query)
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(!request.case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_LIMIT)
        .build()
        .map_err(|error| Error::Msg(format!("invalid regular expression: {error}")))
}

fn compile_glob(pattern: &str) -> Result<Regex> {
    if pattern.is_empty() {
        return msg("file_glob is empty");
    }
    if pattern.len() > 128 {
        return msg("file_glob is too long (limit 128 bytes)");
    }
    if pattern.contains(['/', '\\']) {
        return msg("file_glob matches a file name only; use path to choose a directory");
    }
    let mut translated = String::from("^");
    for ch in pattern.chars() {
        match ch {
            '*' => translated.push_str("[\\s\\S]*"),
            '?' => translated.push_str("[\\s\\S]"),
            other => translated.push_str(&regex::escape(&other.to_string())),
        }
    }
    translated.push('$');
    RegexBuilder::new(&translated)
        .case_insensitive(true)
        .size_limit(64 * 1024)
        .dfa_size_limit(64 * 1024)
        .build()
        .map_err(|error| Error::Msg(format!("invalid file_glob: {error}")))
}

fn skipped_directory(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "node_modules" | "target" | "__pycache__")
}

fn collect_files(target: &Path, glob: Option<&Regex>) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut truncated = false;
    let Ok(metadata) = fs::metadata(target) else {
        return (files, false);
    };
    if metadata.is_file() {
        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();
        if glob.map(|regex| regex.is_match(&name)).unwrap_or(true) {
            files.push(target.to_path_buf());
        }
        return (files, false);
    }
    if !metadata.is_dir() {
        return (files, false);
    }

    let mut directories = vec![(target.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((directory, depth)) = directories.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if visited >= MAX_ENTRIES {
                return (files, true);
            }
            visited += 1;
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if file_type.is_dir() {
                if skipped_directory(&name) {
                    continue;
                }
                if depth >= MAX_DEPTH || files.len() >= MAX_FILES {
                    truncated = true;
                    continue;
                }
                directories.push((entry.path(), depth + 1));
            } else if file_type.is_file() && !name.starts_with('.') {
                if glob.is_some_and(|regex| !regex.is_match(&name)) {
                    continue;
                }
                if files.len() >= MAX_FILES {
                    truncated = true;
                    return (files, truncated);
                }
                files.push(entry.path());
            }
        }
    }
    (files, truncated)
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(BINARY_PROBE_BYTES).any(|byte| *byte == 0)
}

fn clipped_line(line: &str, match_start: usize) -> String {
    let total = line.chars().count();
    if total <= MAX_MATCH_TEXT_CHARS {
        return line.to_string();
    }
    let match_index = line[..match_start].chars().count();
    let mut start = match_index.saturating_sub(MAX_MATCH_TEXT_CHARS / 3);
    let end = (start + MAX_MATCH_TEXT_CHARS).min(total);
    if end == total {
        start = end.saturating_sub(MAX_MATCH_TEXT_CHARS);
    }
    let mut clipped = String::new();
    if start > 0 {
        clipped.push('…');
    }
    clipped.extend(line.chars().skip(start).take(end - start));
    if end < total {
        clipped.push('…');
    }
    clipped
}

fn discard_line(reader: &mut BufReader<fs::File>) -> std::io::Result<u64> {
    let mut discarded = 0u64;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(discarded);
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(buffer.len(), |index| index + 1);
        reader.consume(take);
        discarded += take as u64;
        if newline.is_some() {
            return Ok(discarded);
        }
    }
}

/// Searches `target` (a resolved file or directory inside `workspace`).
pub fn search(
    workspace: &Path,
    target: &Path,
    request: &SearchRequest<'_>,
) -> Result<SearchOutcome> {
    if request.max_results == 0 || request.max_results > MAX_RESULTS {
        return msg(format!("max_results must be between 1 and {MAX_RESULTS}"));
    }
    let matcher = compile_query(request)?;
    let glob = match request.file_glob {
        Some(pattern) => Some(compile_glob(pattern)?),
        None => None,
    };
    let root = fs::canonicalize(workspace)?;
    let target = fs::canonicalize(target)?;
    if !target.starts_with(&root) {
        return msg("path must stay inside the workspace");
    }

    let (mut candidates, truncated) = collect_files(&target, glob.as_ref());
    candidates.sort();
    let mut outcome = SearchOutcome {
        matches: Vec::new(),
        truncated,
        files_scanned: 0,
        files_skipped: 0,
        lines_skipped: 0,
        bytes_scanned: 0,
    };

    for file in candidates {
        if outcome.bytes_scanned >= MAX_SCAN_BYTES {
            outcome.truncated = true;
            break;
        }
        let Ok(handle) = fs::File::open(&file) else {
            outcome.files_skipped += 1;
            continue;
        };
        let Ok(metadata) = handle.metadata() else {
            outcome.files_skipped += 1;
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let mut reader = BufReader::with_capacity(READER_BUFFER_BYTES, handle);
        let binary = match reader.fill_buf() {
            Ok(buffer) => is_binary(buffer),
            Err(_) => true,
        };
        if binary {
            outcome.files_skipped += 1;
            continue;
        }
        outcome.files_scanned += 1;
        let relative = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        let mut line = Vec::new();
        let mut line_number = 0usize;
        loop {
            if outcome.bytes_scanned >= MAX_SCAN_BYTES {
                outcome.truncated = true;
                break;
            }
            line.clear();
            let read = {
                let mut limited = (&mut reader).take((MAX_LINE_BYTES + 1) as u64);
                match limited.read_until(b'\n', &mut line) {
                    Ok(read) => read,
                    Err(_) => {
                        outcome.files_skipped += 1;
                        break;
                    }
                }
            };
            if read == 0 {
                break;
            }
            outcome.bytes_scanned += read as u64;
            if outcome.bytes_scanned > MAX_SCAN_BYTES {
                outcome.bytes_scanned = MAX_SCAN_BYTES;
                outcome.truncated = true;
                break;
            }

            let complete = line.last() == Some(&b'\n');
            if !complete && read > MAX_LINE_BYTES {
                outcome.lines_skipped += 1;
                outcome.truncated = true;
                match discard_line(&mut reader) {
                    Ok(discarded) => {
                        outcome.bytes_scanned += discarded;
                        line_number += 1;
                        if outcome.bytes_scanned > MAX_SCAN_BYTES {
                            outcome.bytes_scanned = MAX_SCAN_BYTES;
                            break;
                        }
                        continue;
                    }
                    Err(_) => {
                        outcome.files_skipped += 1;
                        break;
                    }
                }
            }

            if complete {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            line_number += 1;
            let text = String::from_utf8_lossy(&line);
            let Some(found) = matcher.find(&text) else {
                if !complete {
                    break;
                }
                continue;
            };
            if outcome.matches.len() >= request.max_results {
                outcome.truncated = true;
                return Ok(outcome);
            }
            outcome.matches.push(SearchHit {
                path: relative.clone(),
                line: line_number,
                column: text[..found.start()].chars().count() + 1,
                text: clipped_line(&text, found.start()),
            });
            if !complete {
                break;
            }
        }
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eco-workspace-search-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn request<'a>(query: &'a str) -> SearchRequest<'a> {
        SearchRequest {
            query,
            regex: false,
            case_sensitive: true,
            file_glob: None,
            max_results: DEFAULT_RESULTS,
        }
    }

    #[test]
    fn literal_and_regex_search_return_path_line_column_and_text() {
        let root = temp_workspace("basic");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("notes.md"), "alpha\nbeta alpha\n").unwrap();
        fs::write(root.join("docs/info.txt"), "first\nAlpha gamma\n").unwrap();

        let target = root.clone();
        let found = search(&root, &target, &request("alpha")).unwrap();
        assert_eq!(found.matches.len(), 2);
        assert_eq!(
            found.matches[0],
            SearchHit {
                path: "notes.md".into(),
                line: 1,
                column: 1,
                text: "alpha".into(),
            }
        );
        assert_eq!(
            found.matches[1],
            SearchHit {
                path: "notes.md".into(),
                line: 2,
                column: 6,
                text: "beta alpha".into(),
            }
        );
        assert!(!found.truncated);
        assert_eq!(found.files_scanned, 2);

        let regex = SearchRequest {
            regex: true,
            case_sensitive: false,
            ..request("alpha\\s+\\w+")
        };
        let found = search(&root, &target, &regex).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].path, "docs/info.txt");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn supports_path_glob_and_bounded_results() {
        let root = temp_workspace("filters");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.md"), "needle\nneedle\n").unwrap();
        fs::write(root.join("b.rs"), "needle\n").unwrap();
        fs::write(root.join("sub/c.md"), "needle\n").unwrap();

        let only_markdown = SearchRequest {
            file_glob: Some("*.md"),
            ..request("needle")
        };
        let found = search(&root, &root, &only_markdown).unwrap();
        let paths: Vec<_> = found.matches.iter().map(|hit| hit.path.as_str()).collect();
        assert_eq!(paths, ["a.md", "a.md", "sub/c.md"]);

        let sub = root.join("sub");
        let found = search(&root, &sub, &request("needle")).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].path, "sub/c.md");

        let limited = SearchRequest {
            max_results: 1,
            ..request("needle")
        };
        let found = search(&root, &root, &limited).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert!(found.truncated);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn streams_large_files_and_skips_hidden_generated_binary_entries() {
        let root = temp_workspace("skip");
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join(".env"), "needle\n").unwrap();
        fs::write(root.join(".hidden/a.txt"), "needle\n").unwrap();
        fs::write(root.join("node_modules/pkg/a.js"), "needle\n").unwrap();
        fs::write(root.join("target/a.txt"), "needle\n").unwrap();
        fs::write(root.join("binary.dat"), b"needle\0binary\n").unwrap();
        let mut large = Vec::new();
        for _ in 0..2200 {
            large.extend_from_slice(&[b'a'; 1024]);
            large.push(b'\n');
        }
        large.extend_from_slice(b"needle\n");
        assert!(large.len() > 2 * 1024 * 1024);
        fs::write(root.join("large.txt"), &large).unwrap();
        fs::write(root.join("visible.txt"), "needle\n").unwrap();

        let found = search(&root, &root, &request("needle")).unwrap();
        assert_eq!(found.matches.len(), 2);
        assert_eq!(found.matches[0].path, "large.txt");
        assert_eq!(found.matches[0].line, 2201);
        assert_eq!(found.matches[1].path, "visible.txt");
        assert_eq!(found.files_skipped, 1);
        assert_eq!(found.files_scanned, 2);
        assert_eq!(found.lines_skipped, 0);
        assert!(found.bytes_scanned > 2 * 1024 * 1024);
        assert!(!found.truncated);

        // An explicitly selected hidden file is still searchable.
        let explicit = root.join(".env");
        let found = search(&root, &explicit, &request("needle")).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].path, ".env");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_single_lines_over_one_mib_and_keeps_scanning() {
        let root = temp_workspace("long-line");
        let mut content = vec![b'x'; MAX_LINE_BYTES + 50];
        content.push(b'\n');
        content.extend_from_slice(b"after\nneedle here\n");
        fs::write(root.join("huge-line.txt"), content).unwrap();

        let found = search(&root, &root, &request("needle")).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(found.matches[0].path, "huge-line.txt");
        assert_eq!(found.matches[0].line, 3);
        assert_eq!(found.matches[0].column, 1);
        assert_eq!(found.matches[0].text, "needle here");
        assert_eq!(found.lines_skipped, 1);
        assert!(found.truncated);
        assert!(found.bytes_scanned > MAX_LINE_BYTES as u64);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn clips_long_lines_and_reports_invalid_patterns() {
        let root = temp_workspace("lines");
        let line = format!("prefix {} needle", "x".repeat(500));
        fs::write(root.join("long.txt"), format!("{line}\n")).unwrap();
        let found = search(&root, &root, &request("needle")).unwrap();
        assert_eq!(found.matches.len(), 1);
        assert_eq!(
            found.matches[0].text.chars().count(),
            MAX_MATCH_TEXT_CHARS + 1
        );
        assert!(found.matches[0].text.starts_with('…'));
        assert!(found.matches[0].text.ends_with("needle"));

        let invalid = SearchRequest {
            regex: true,
            ..request("(")
        };
        assert!(search(&root, &root, &invalid).is_err());
        assert!(search(&root, &root, &request("")).is_err());
        let excessive = SearchRequest {
            max_results: MAX_RESULTS + 1,
            ..request("needle")
        };
        assert!(search(&root, &root, &excessive).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
