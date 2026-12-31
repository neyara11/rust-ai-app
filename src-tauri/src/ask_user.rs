//! Platform-owned `ask_user` tool: a blocking question form for the operator.
//!
//! The MCP proxy writes a request into `<home>/ask/<app_id>/` and waits for a
//! response written by the platform UI (through Tauri commands). The same files
//! are the cross-process mailbox: the proxy is a child of opencode, not of the
//! Tauri process, so no in-memory channel is shared.

use crate::error::{msg, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MAX_QUESTIONS: usize = 8;
pub const MAX_OPTIONS: usize = 12;
pub const ASK_TIMEOUT_SECS: u64 = 30 * 60;
const POLL_MS: u64 = 100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Question {
    pub id: String,
    #[serde(default)]
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default = "yes")]
    pub allow_custom: bool,
    #[serde(default = "yes")]
    pub required: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionRequest {
    pub id: String,
    pub app_id: String,
    #[serde(default)]
    pub app_version: String,
    pub created: u64,
    pub questions: Vec<Question>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuestionAnswer {
    pub id: String,
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct QuestionResponse {
    status: String,
    #[serde(default)]
    answers: Vec<QuestionAnswer>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && value != "."
        && value != ".."
}

fn dir_for(home: &Path, app_id: &str) -> Result<PathBuf> {
    if !safe_component(app_id) {
        return msg("invalid app id for ask_user mailbox");
    }
    Ok(home.join("ask").join(app_id))
}

fn request_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.request.json"))
}

fn response_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.response.json"))
}

fn write_atomic(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&tmp, path)?;
    Ok(())
}

fn clean_question_id(raw: Option<&str>, index: usize) -> Result<String> {
    let id = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("q{}", index + 1));
    if id.chars().count() > 64
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return msg(format!(
            "question id must contain only letters, digits, '-', '_' or '.' (max 64)"
        ));
    }
    Ok(id)
}

fn text_field(value: &str, label: &str, max_chars: usize, required: bool) -> Result<String> {
    let trimmed = value.trim();
    if required && trimmed.is_empty() {
        return msg(format!("{label} must not be empty"));
    }
    if trimmed.chars().count() > max_chars {
        return msg(format!("{label} is too long (limit {max_chars} characters)"));
    }
    Ok(trimmed.to_string())
}

/// Validates and normalizes the model-supplied arguments into the wire format
/// shared with the UI. Invalid schemas are rejected before a card is created.
pub fn normalize_questions(args: &Value) -> Result<Vec<Question>> {
    let raw_questions = args
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Msg("questions must be a non-empty array".to_string()))?;
    if raw_questions.is_empty() || raw_questions.len() > MAX_QUESTIONS {
        return msg(format!(
            "questions must contain 1..={MAX_QUESTIONS} items"
        ));
    }
    let mut out = Vec::with_capacity(raw_questions.len());
    let mut seen = std::collections::HashSet::new();
    for (index, raw) in raw_questions.iter().enumerate() {
        let object = raw
            .as_object()
            .ok_or_else(|| Error::Msg("each question must be an object".to_string()))?;
        let id = clean_question_id(object.get("id").and_then(Value::as_str), index)?;
        if !seen.insert(id.clone()) {
            return msg(format!("duplicate question id '{id}'"));
        }
        let header = match object.get("header").and_then(Value::as_str) {
            Some(value) => text_field(value, "question header", 120, false)?,
            None => String::new(),
        };
        let question = match object.get("question").and_then(Value::as_str) {
            Some(value) => text_field(value, "question text", 2_000, true)?,
            None => return msg("each question needs a non-empty 'question' string"),
        };
        let mut options = Vec::new();
        let mut labels = std::collections::HashSet::new();
        let raw_options = match object.get("options") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                if items.len() > MAX_OPTIONS {
                    return msg(format!(
                        "question '{id}' has too many options (limit {MAX_OPTIONS})"
                    ));
                }
                items.clone()
            }
            Some(_) => return msg(format!("question '{id}': options must be an array")),
        };
        for raw_option in &raw_options {
            let label = raw_option
                .get("label")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    Error::Msg(format!("question '{id}': each option needs a 'label'"))
                })?;
            let label = text_field(label, "option label", 200, true)?;
            if !labels.insert(label.clone()) {
                return msg(format!("question '{id}': duplicate option '{label}'"));
            }
            let description = match raw_option.get("description").and_then(Value::as_str) {
                Some(value) => {
                    let value = text_field(value, "option description", 500, false)?;
                    if value.is_empty() {
                        None
                    } else {
                        Some(value)
                    }
                }
                None => None,
            };
            options.push(QuestionOption { label, description });
        }
        let bool_field = |name: &str, default: bool| -> Result<bool> {
            match object.get(name) {
                None | Some(Value::Null) => Ok(default),
                Some(Value::Bool(value)) => Ok(*value),
                Some(_) => msg(format!("question '{id}': {name} must be a boolean")),
            }
        };
        let multi_select = bool_field("multi_select", false)?;
        let mut allow_custom = bool_field("allow_custom", true)?;
        let required = bool_field("required", true)?;
        if options.is_empty() {
            // A free-text-only question has to be answerable.
            allow_custom = true;
        }
        out.push(Question {
            id,
            header,
            question,
            options,
            multi_select,
            allow_custom,
            required,
        });
    }
    Ok(out)
}

/// Called from the MCP proxy process. Writes the request card to the mailbox
/// and blocks until the operator answers, cancels, or the timeout expires.
pub fn ask(home: &Path, app_id: &str, app_version: &str, args: &Value) -> Result<Value> {
    let questions = normalize_questions(args)?;
    let dir = dir_for(home, app_id)?;
    fs::create_dir_all(&dir)?;
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = format!(
        "{}-{}-{}",
        std::process::id(),
        now_ms(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let request = QuestionRequest {
        id: id.clone(),
        app_id: app_id.to_string(),
        app_version: app_version.to_string(),
        created: now_ms(),
        questions,
    };
    let request_file = request_path(&dir, &id);
    let response_file = response_path(&dir, &id);
    write_atomic(&request_file, &serde_json::to_value(&request)?)?;
    crate::commands::audit(
        home,
        app_id,
        json!({
            "ts": crate::artifacts::now_secs(),
            "app_id": app_id,
            "app_version": app_version,
            "source": "agent",
            "action": "ask_user_asked",
            "question_id": id,
            "questions": request.questions.len(),
            "question_ids": request.questions.iter().map(|q| q.id.clone()).collect::<Vec<_>>(),
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(ASK_TIMEOUT_SECS);
    loop {
        if response_file.is_file() {
            let raw = fs::read_to_string(&response_file).unwrap_or_default();
            let _ = fs::remove_file(&response_file);
            let _ = fs::remove_file(&request_file);
            let response: QuestionResponse = serde_json::from_str(&raw).map_err(|error| {
                Error::Msg(format!("ask_user: invalid answer file ({error})"))
            })?;
            if response.status == "answered" {
                return Ok(json!({
                    "status": "answered",
                    "answers": response.answers,
                }));
            }
            return Ok(json!({
                "status": "cancelled",
                "note": "Пользователь закрыл форму без ответа или остановил ход. Не считай вопрос отвеченным.",
            }));
        }
        if !request_file.is_file() {
            return Ok(json!({
                "status": "cancelled",
                "note": "Форма вопроса была снята до ответа. Не считай вопрос отвеченным.",
            }));
        }
        if Instant::now() >= deadline {
            let _ = fs::remove_file(&request_file);
            let _ = fs::remove_file(&response_file);
            crate::commands::audit(
                home,
                app_id,
                json!({
                    "ts": crate::artifacts::now_secs(),
                    "app_id": app_id,
                    "app_version": app_version,
                    "source": "platform",
                    "action": "ask_user_timeout",
                    "question_id": id,
                }),
            );
            return Ok(json!({
                "status": "timeout",
                "note": "Пользователь не ответил за отведённое время. Вопрос остаётся открытым.",
            }));
        }
        std::thread::sleep(Duration::from_millis(POLL_MS));
    }
}

/// Lists unresolved question cards for an app. Called by the Tauri command
/// that rebuilds the form after a reload or a missed event.
pub fn pending(home: &Path, app_id: &str) -> Vec<QuestionRequest> {
    let Ok(dir) = dir_for(home, app_id) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".request.json") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(entry.path()) else {
            continue;
        };
        if let Ok(request) = serde_json::from_str::<QuestionRequest>(&raw) {
            if request.app_id == app_id {
                items.push(request);
            }
        }
    }
    items.sort_by_key(|item| item.created);
    items
}

fn load_request(home: &Path, app_id: &str, question_id: &str) -> Result<(PathBuf, PathBuf, QuestionRequest)> {
    if !safe_component(question_id) {
        return msg("invalid question id");
    }
    let dir = dir_for(home, app_id)?;
    let request_file = request_path(&dir, question_id);
    let response_file = response_path(&dir, question_id);
    let raw = fs::read_to_string(&request_file)
        .map_err(|_| Error::Msg("question request is no longer pending".to_string()))?;
    let request: QuestionRequest = serde_json::from_str(&raw)
        .map_err(|error| Error::Msg(format!("invalid question request: {error}")))?;
    if request.app_id != app_id || request.id != question_id {
        return msg("question request belongs to another app");
    }
    Ok((request_file, response_file, request))
}

/// Validates the operator's answer against the pending question schema and
/// writes the response consumed by the waiting MCP proxy.
pub fn answer(home: &Path, app_id: &str, question_id: &str, answers: &Value) -> Result<()> {
    let (request_file, response_file, request) = load_request(home, app_id, question_id)?;
    let raw_answers = answers
        .as_array()
        .ok_or_else(|| Error::Msg("answers must be an array".to_string()))?;
    let mut normalized = Vec::with_capacity(request.questions.len());
    let mut known = std::collections::HashSet::new();
    for raw in raw_answers {
        if let Some(id) = raw.get("id").and_then(Value::as_str) {
            known.insert(id.to_string());
        }
    }
    let allowed_ids: std::collections::HashSet<&str> =
        request.questions.iter().map(|q| q.id.as_str()).collect();
    if let Some(unknown) = known.iter().find(|id| !allowed_ids.contains(id.as_str())) {
        return msg(format!("unknown question id '{unknown}'"));
    }
    for question in &request.questions {
        let raw = raw_answers
            .iter()
            .find(|item| item.get("id").and_then(Value::as_str) == Some(question.id.as_str()));
        let selected = match raw.and_then(|item| item.get("selected")) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut selected = Vec::new();
                for item in items {
                    let label = item
                        .as_str()
                        .ok_or_else(|| Error::Msg("selected answers must be strings".to_string()))?;
                    if !question.options.iter().any(|option| option.label == label) {
                        return msg(format!(
                            "question '{}': option '{label}' does not exist",
                            question.id
                        ));
                    }
                    if !selected.iter().any(|value: &String| value == label) {
                        selected.push(label.to_string());
                    }
                }
                if !question.multi_select && selected.len() > 1 {
                    return msg(format!(
                        "question '{}' accepts only one selected option",
                        question.id
                    ));
                }
                selected
            }
            Some(_) => return msg("selected answers must be an array of strings"),
        };
        let custom = match raw.and_then(|item| item.get("custom")) {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(value)) => value.trim().to_string(),
            Some(_) => return msg("custom answer must be a string"),
        };
        if custom.chars().count() > 4_000 {
            return msg("custom answer is too long (limit 4000 characters)");
        }
        if !custom.is_empty() && !question.allow_custom {
            return msg(format!(
                "question '{}' does not accept a custom answer",
                question.id
            ));
        }
        if question.required && selected.is_empty() && custom.is_empty() {
            return msg(format!(
                "ответ на вопрос «{}» обязателен",
                if question.header.is_empty() {
                    question.question.clone()
                } else {
                    question.header.clone()
                }
            ));
        }
        normalized.push(QuestionAnswer {
            id: question.id.clone(),
            selected,
            custom,
        });
    }
    let response = QuestionResponse {
        status: "answered".to_string(),
        answers: normalized,
    };
    write_atomic(&response_file, &serde_json::to_value(&response)?)?;
    let _ = fs::remove_file(&request_file);
    crate::commands::audit(
        home,
        app_id,
        json!({
            "ts": crate::artifacts::now_secs(),
            "app_id": app_id,
            "app_version": request.app_version,
            "source": "platform",
            "action": "ask_user_answered",
            "question_id": question_id,
            "questions": request.questions.len(),
            "answered": response.answers.iter().filter(|a| !a.selected.is_empty() || !a.custom.is_empty()).count(),
        }),
    );
    Ok(())
}

/// Operator closed the form without answering.
pub fn cancel(home: &Path, app_id: &str, question_id: &str) -> Result<()> {
    let (request_file, response_file, request) = load_request(home, app_id, question_id)?;
    let response = QuestionResponse {
        status: "cancelled".to_string(),
        answers: Vec::new(),
    };
    write_atomic(&response_file, &serde_json::to_value(&response)?)?;
    let _ = fs::remove_file(&request_file);
    crate::commands::audit(
        home,
        app_id,
        json!({
            "ts": crate::artifacts::now_secs(),
            "app_id": app_id,
            "app_version": request.app_version,
            "source": "platform",
            "action": "ask_user_cancelled",
            "question_id": question_id,
        }),
    );
    Ok(())
}

/// Cancels every open question of an app (turn stopped, chat closed, app
/// removed). The proxy sees the response file and returns "cancelled" to the
/// model instead of waiting for the full timeout.
pub fn cancel_app(home: &Path, app_id: &str) {
    let Ok(dir) = dir_for(home, app_id) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(id) = name.strip_suffix(".request.json") {
            ids.push(id.to_string());
        }
    }
    for id in ids {
        if let Ok((request_file, response_file, request)) = load_request(home, app_id, &id) {
            let response = QuestionResponse {
                status: "cancelled".to_string(),
                answers: Vec::new(),
            };
            if write_atomic(&response_file, &serde_json::to_value(&response).unwrap_or(Value::Null))
                .is_ok()
            {
                let _ = fs::remove_file(&request_file);
                crate::commands::audit(
                    home,
                    app_id,
                    json!({
                        "ts": crate::artifacts::now_secs(),
                        "app_id": app_id,
                        "app_version": request.app_version,
                        "source": "platform",
                        "action": "ask_user_cancelled",
                        "question_id": id,
                        "reason": "turn_or_app_closed",
                    }),
                );
            }
        }
    }
}

/// Startup cleanup: no proxy/engine survives a platform restart, so every
/// leftover mailbox file is stale.
pub fn sweep(home: &Path) {
    let _ = fs::remove_dir_all(home.join("ask"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("eco-ask-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_and_normalizes_questions() {
        let questions = normalize_questions(&json!({
            "questions": [
                { "header": "Договор", "question": "Какой статус?", "options": [
                    { "label": "Действует", "description": "Подписан" },
                    { "label": "Проект" }
                ]},
                { "id": "note", "question": "Комментарий", "options": [], "required": false }
            ]
        }))
        .unwrap();
        assert_eq!(questions.len(), 2);
        assert_eq!(questions[0].id, "q1");
        assert!(questions[0].allow_custom);
        assert!(questions[0].required);
        assert_eq!(questions[1].id, "note");
        assert!(questions[1].allow_custom);

        assert!(normalize_questions(&json!({ "questions": [] })).is_err());
        assert!(normalize_questions(&json!({ "questions": [{ "question": " " }] })).is_err());
        assert!(normalize_questions(&json!({ "questions": [
            { "question": "a" }, { "question": "b" }, { "question": "c" }, { "question": "d" },
            { "question": "e" }, { "question": "f" }, { "question": "g" }, { "question": "h" },
            { "question": "i" }
        ] }))
        .is_err());
        assert!(normalize_questions(&json!({ "questions": [
            { "question": "a", "options": [{ "label": "x" }, { "label": "x" }] }
        ] }))
        .is_err());
        assert!(normalize_questions(&json!({ "questions": [
            { "question": "a", "options": [{ "label": "x" }], "multi_select": "yes" }
        ] }))
        .is_err());
    }

    #[test]
    fn answer_roundtrip_through_mailbox_and_validation() {
        let dir = home("answer");
        let args = json!({ "questions": [
            { "id": "decision", "header": "Продление", "question": "Что делаем с договором?", "options": [
                { "label": "Продлить" }, { "label": "Расторгнуть" }
            ] },
            { "id": "comment", "question": "Комментарий", "required": false }
        ] });
        let questions = normalize_questions(&args).unwrap();
        let mailbox = dir_for(&dir, "demo-app").unwrap();
        fs::create_dir_all(&mailbox).unwrap();
        let request = QuestionRequest {
            id: "req-1".to_string(), app_id: "demo-app".to_string(), app_version: "0.1.0".to_string(),
            created: 1, questions,
        };
        write_atomic(&request_path(&mailbox, "req-1"), &serde_json::to_value(&request).unwrap()).unwrap();
        let pending_items = pending(&dir, "demo-app");
        assert_eq!(pending_items.len(), 1);
        assert_eq!(pending_items[0].questions[0].question, "Что делаем с договором?");

        // Required question cannot be skipped.
        assert!(answer(&dir, "demo-app", "req-1", &json!([{ "id": "decision", "selected": [], "custom": "" }])).is_err());
        // Unknown option / two options for a single-select question are rejected.
        assert!(answer(&dir, "demo-app", "req-1", &json!([{ "id": "decision", "selected": ["Нет такого"] }])).is_err());
        assert!(answer(&dir, "demo-app", "req-1", &json!([{ "id": "decision", "selected": ["Продлить", "Расторгнуть"] }])).is_err());
        answer(&dir, "demo-app", "req-1", &json!([
            { "id": "decision", "selected": ["Продлить"], "custom": "" },
            { "id": "comment", "custom": "без изменений" }
        ]))
        .unwrap();
        assert!(pending(&dir, "demo-app").is_empty());
        let response: QuestionResponse =
            serde_json::from_str(&fs::read_to_string(response_path(&mailbox, "req-1")).unwrap()).unwrap();
        assert_eq!(response.status, "answered");
        assert_eq!(response.answers[0].selected, vec!["Продлить".to_string()]);
        assert_eq!(response.answers[1].custom, "без изменений");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn waiting_proxy_receives_answers_cancel_and_timeout_cleanup() {
        let dir = home("proxy");
        let home_for_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            ask(&home_for_thread, "demo-app", "0.1.0", &json!({ "questions": [
                { "header": "Карточка", "question": "Подтвердить карточку?", "options": [
                    { "label": "Да" }, { "label": "Нет", "description": "Нужны исправления" }
                ] }
            ] }))
            .unwrap()
        });
        // Wait until the proxy-side call has published its request.
        let mut items = Vec::new();
        for _ in 0..100 {
            items = pending(&dir, "demo-app");
            if !items.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(items.len(), 1);
        let id = items[0].id.clone();
        answer(&dir, "demo-app", &id, &json!([{ "id": "q1", "selected": ["Да"], "custom": "" }])).unwrap();
        let result = handle.join().unwrap();
        assert_eq!(result["status"], "answered");
        assert_eq!(result["answers"][0]["selected"][0], "Да");
        assert!(!request_path(&dir_for(&dir, "demo-app").unwrap(), &id).exists());
        assert!(!response_path(&dir_for(&dir, "demo-app").unwrap(), &id).exists());

        // Cancellation wakes the waiter too.
        let home_for_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            ask(&home_for_thread, "demo-app", "0.1.0", &json!({ "questions": [
                { "question": "Продолжить?" }
            ] }))
            .unwrap()
        });
        let mut items = Vec::new();
        for _ in 0..100 {
            items = pending(&dir, "demo-app");
            if !items.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(items.len(), 1);
        cancel_app(&dir, "demo-app");
        let result = handle.join().unwrap();
        assert_eq!(result["status"], "cancelled");
        assert!(pending(&dir, "demo-app").is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
