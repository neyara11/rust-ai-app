use crate::artifacts;
use crate::config::{self, UserConfig};
use crate::error::{msg, Error, Result};
use crate::manifest;
use crate::mcp::{self, McpSession};
use crate::permissions::{self, PendingPermission, PermissionBusEvent, PermissionContext, PermissionVerdict};
use crate::registry;
use crate::secrets::SecretStore;
use crate::state::AppState;
use crate::workspace;
use base64::Engine as _;
use serde::Serialize;
use tauri::Emitter;
use tauri::Manager;
use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// An unanswered approval must not block a chat forever. Thirty minutes is
/// long enough for an operator to step away, but still fail-closed.
const PERMISSION_TIMEOUT_SECS: u64 = 30 * 60;
static PERMISSION_SWEEPER: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn ensure_permission_sweeper(app: &tauri::AppHandle) {
    use std::sync::atomic::Ordering;
    if PERMISSION_SWEEPER.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_secs(30));
        let state = app.state::<AppState>();
        let now = artifacts::now_secs();
        let expired: Vec<PendingPermission> = {
            let Ok(pending) = state.pending_permissions.lock() else {
                continue;
            };
            pending
                .values()
                .filter(|item| now.saturating_sub(item.created) >= PERMISSION_TIMEOUT_SECS)
                .cloned()
                .collect()
        };
        if expired.is_empty() {
            continue;
        }
        let mut handled = std::collections::HashSet::new();
        for item in expired {
            if !handled.insert((item.app_id.clone(), item.session_id.clone())) {
                continue;
            }
            let session = {
                let Ok(engines) = state.engines.lock() else {
                    continue;
                };
                engines.get(&item.app_id).map(|engine| engine.snapshot())
            };
            let pending: Vec<PendingPermission> = state
                .pending_permissions
                .lock()
                .map(|map| {
                    map.values()
                        .filter(|entry| {
                            entry.app_id == item.app_id && entry.session_id == item.session_id
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            // The whole session is cleared below, so every request it holds must
            // get an answer: leaving one unanswered blocks the engine's turn.
            if let Some(session) = session {
                if session.session_id == item.session_id {
                    for entry in &pending {
                        let _ = session.reply_permission(&entry.id, "reject");
                    }
                }
            }
            for entry in &pending {
                let decision = if entry.id == item.id {
                    "timeout"
                } else {
                    "timeout_cascade"
                };
                audit_permission(&app, entry, decision, "timeout", None);
            }
            clear_pending_for_session(&app, &item.app_id, &item.session_id);
        }
    });
}

fn audit_permission(
    app: &tauri::AppHandle,
    pending: &PendingPermission,
    decision: &str,
    policy: &str,
    grant_id: Option<&str>,
) {
    let state = app.state::<AppState>();
    audit(
        &state.home,
        &pending.app_id,
        serde_json::json!({
            "type": "permission",
            "ts": artifacts::now_secs(),
            "app_id": pending.app_id,
            "session_id": pending.session_id,
            "permission_id": pending.id,
            "action": pending.action,
            "tool": pending.tool,
            "stream": pending.stream,
            "patterns": pending.patterns,
            "decision": decision,
            "policy": policy,
            "grant_id": grant_id,
            "package_exec": pending.package_exec,
            "bin": pending.bin,
            "bin_sha256": pending.bin_sha256
        }),
    );
}

fn audit_chat_abort_failure(
    state: &AppState,
    app_id: &str,
    app_version: &str,
    session_id: &str,
    problem: &str,
) {
    audit(
        &state.home,
        app_id,
        serde_json::json!({
            "ts": artifacts::now_secs(),
            "app_id": app_id,
            "app_version": app_version,
            "source": "platform",
            "action": "chat_abort",
            "session": session_id,
            "ok": false,
            "problem": problem
        }),
    );
}

fn emit_permission_resolved(app: &tauri::AppHandle, pending: &PendingPermission) {
    let _ = app.emit(
        "chat://permission_resolved",
        serde_json::json!({
            "app_id": pending.app_id,
            "session": pending.session_id,
            "permission_id": pending.id
        }),
    );
}

fn clear_busy_for_app(app: &tauri::AppHandle, app_id: &str) {
    let state = app.state::<AppState>();
    let removed: Vec<(String, u64)> = match state.busy.lock() {
        Ok(mut busy) => {
            let prefix = format!("{app_id}:");
            let keys: Vec<String> = busy
                .keys()
                .filter(|key| key.starts_with(&prefix))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| busy.remove(&key).map(|started| (key, started)))
                .collect()
        }
        Err(_) => Vec::new(),
    };
    emit_busy_cleared(app, removed);
}

fn clear_all_busy(app: &tauri::AppHandle) {
    let state = app.state::<AppState>();
    let removed: Vec<(String, u64)> = match state.busy.lock() {
        Ok(mut busy) => busy.drain().collect(),
        Err(_) => Vec::new(),
    };
    emit_busy_cleared(app, removed);
}

/// Tells the UI that the given `app_id:session_id` turns are no longer running,
/// with the turn start so a newer turn is never cleared by an old stop.
fn emit_busy_cleared(app: &tauri::AppHandle, removed: Vec<(String, u64)>) {
    for (key, started_at) in removed {
        let (app_id, session_id) = key
            .split_once(':')
            .map(|(app, session)| (app.to_string(), session.to_string()))
            .unwrap_or_default();
        let _ = app.emit(
            "chat://busy",
            serde_json::json!({
                "app_id": app_id,
                "session": session_id,
                "busy": false,
                "started_at": started_at
            }),
        );
    }
}

fn clear_pending_for_session(app: &tauri::AppHandle, app_id: &str, session_id: &str) {
    let state = app.state::<AppState>();
    crate::ask_user::cancel_app(&state.home, app_id);
    let removed: Vec<PendingPermission> = {
        let Ok(mut pending) = state.pending_permissions.lock() else {
            return;
        };
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, item)| item.app_id == app_id && item.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| pending.remove(&id))
            .collect()
    };
    for item in removed {
        emit_permission_resolved(app, &item);
    }
}

fn clear_pending_for_app(app: &tauri::AppHandle, app_id: &str) {
    let state = app.state::<AppState>();
    crate::ask_user::cancel_app(&state.home, app_id);
    let removed: Vec<PendingPermission> = {
        let Ok(mut pending) = state.pending_permissions.lock() else {
            return;
        };
        let ids: Vec<String> = pending
            .iter()
            .filter(|(_, item)| item.app_id == app_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| pending.remove(&id))
            .collect()
    };
    for item in removed {
        emit_permission_resolved(app, &item);
    }
}

fn clear_session_grants(state: &AppState, app_id: &str, session_id: Option<&str>) {
    if let Ok(mut grants) = state.session_grants.lock() {
        grants.retain(|_, grant| {
            if grant.app_id != app_id {
                return true;
            }
            session_id.map(|id| grant.session_id != id).unwrap_or(false)
        });
    }
}

/// Applies the configured policy and remembered grants. Returns whether the
/// engine should be answered automatically or the request should be shown.
fn handle_permission_event(
    app: &tauri::AppHandle,
    ctx: &PermissionContext,
    event: PermissionBusEvent,
) -> PermissionVerdict {
    let state = app.state::<AppState>();
    match event {
        PermissionBusEvent::Replied(id) => {
            let removed = {
                let Ok(mut pending) = state.pending_permissions.lock() else {
                    return PermissionVerdict::Pending;
                };
                pending.remove(&id)
            };
            if let Some(item) = removed {
                emit_permission_resolved(app, &item);
            }
            PermissionVerdict::Pending
        }
        PermissionBusEvent::Updated(request) => {
            // A late tool part revealed the target: refresh the card only.
            let pending = PendingPermission::enrich(request, ctx);
            let stored = {
                let Ok(mut map) = state.pending_permissions.lock() else {
                    return PermissionVerdict::Pending;
                };
                match map.get_mut(&pending.id) {
                    Some(entry) => {
                        *entry = pending.clone();
                        Some(entry.clone())
                    }
                    None => None,
                }
            };
            if let Some(item) = stored {
                let _ = app.emit("chat://permission", &item);
            }
            PermissionVerdict::Pending
        }
        PermissionBusEvent::Asked(request) => {
            let pending = PendingPermission::enrich(request, ctx);
            // A stopped turn can still emit a late ask from the event stream.
            // With no active turn for this session nothing would ever answer it,
            // so it must be rejected instead of leaving a card for a turn that
            // no longer exists.
            let active = state
                .busy
                .lock()
                .map(|busy| {
                    busy.contains_key(&format!("{}:{}", pending.app_id, pending.session_id))
                })
                .unwrap_or(false);
            if !active {
                audit_permission(app, &pending, "reject", "no_active_turn", None);
                return PermissionVerdict::Reject;
            }
            let info = ctx.info(&pending.action);
            let mode = permissions::mode_for_tool(&ctx.policy, &info);
            if mode == permissions::PermissionMode::Allow {
                audit_permission(app, &pending, "auto_allow", "policy_allow", None);
                return PermissionVerdict::Once;
            }
            if mode == permissions::PermissionMode::Deny {
                audit_permission(app, &pending, "reject", "policy_deny", None);
                return PermissionVerdict::Reject;
            }

            let key = permissions::session_grant_key(
                &pending.app_id,
                &pending.session_id,
                &pending.action,
            );
            let session_ok = state
                .session_grants
                .lock()
                .ok()
                .and_then(|grants| {
                    grants
                        .get(&key)
                        .map(|grant| permissions::session_grant_matches(grant, &pending))
                })
                .unwrap_or(false);
            if session_ok {
                audit_permission(app, &pending, "auto_grant", "session_grant", None);
                return PermissionVerdict::Once;
            }

            let cfg = config::load(&state.home);
            let now = artifacts::now_secs();
            if let Some(grant) = cfg
                .permissions
                .grants
                .iter()
                .find(|grant| permissions::grant_matches(grant, &pending, ctx, now))
            {
                audit_permission(
                    app,
                    &pending,
                    "auto_grant",
                    "grant",
                    Some(&grant.id),
                );
                return PermissionVerdict::Once;
            }

            if let Ok(mut map) = state.pending_permissions.lock() {
                map.insert(pending.id.clone(), pending.clone());
            }
            ensure_permission_sweeper(app);
            let _ = app.emit("chat://permission", &pending);
            PermissionVerdict::Pending
        }
    }
}


#[derive(Debug, Serialize)]
pub struct PlatformInfo {
    pub home: String,
    pub version: String,
    pub schema: u32,
    pub trusted_anchor: bool,
    pub anchor_fingerprint: Option<String>,
    pub anchor_fingerprints: Vec<String>,
    pub anchor_source: Option<String>,
    pub anchor_count: usize,
    pub allowlist_status: String,
    pub allowlist_source: String,
    pub allowlist_apps: usize,
    pub allowlist_revoked: usize,
    pub allowlist_expires_at: Option<u64>,
    pub allowlist_problem: Option<String>,
    pub dev_mode: bool,
    /// `local` or `corporate` — chosen on first run.
    pub environment: String,
    /// `developer` or `user`.
    pub role: String,
    /// False until the first-run dialog stores an explicit choice.
    pub mode_chosen: bool,
    /// True when the installer pinned the environment for this machine.
    pub mode_locked: bool,
    pub allow_authoring: bool,
}

#[derive(Debug, Serialize)]
pub struct SessionInfo {
    pub app_id: String,
    pub workspace: String,
}

#[derive(Debug, Serialize)]
pub struct Probe {
    pub ok: bool,
    pub millis: u64,
    pub detail: String,
}

#[tauri::command(rename_all = "snake_case")]
pub fn platform_info(state: tauri::State<'_, AppState>) -> PlatformInfo {
    let anchor = registry::trusted_anchor(&state.home);
    let keys = registry::load_trusted_keys(&state.home);
    let allow = crate::allowlist::info(&state.home, &keys);
    let cfg = config::load(&state.home);
    let policy = cfg.policy();
    PlatformInfo {
        environment: cfg.environment.as_str().to_string(),
        role: cfg.role.as_str().to_string(),
        mode_chosen: cfg.mode_chosen,
        mode_locked: config::install_mode_locked(),
        allow_authoring: policy.allow_authoring(),
        home: state.home.display().to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        schema: manifest::SUPPORTED_SCHEMA,
        trusted_anchor: anchor.is_some(),
        anchor_fingerprint: registry::anchor_fingerprint(&state.home),
        anchor_fingerprints: registry::anchor_fingerprints(&state.home),
        anchor_source: anchor.map(|(_, source)| source.as_str().to_string()),
        anchor_count: keys.len(),
        allowlist_status: allow.status,
        allowlist_source: allow.source,
        allowlist_apps: allow.apps,
        allowlist_revoked: allow.revoked,
        allowlist_expires_at: allow.expires_at,
        allowlist_problem: allow.problems.first().cloned(),
        dev_mode: registry::dev_mode(),
    }
}

/// Stores the first-run (or later) choice of environment and role. Changing
/// the environment does not touch installed packages; switching to corporate
/// simply makes them subject to the anchor/allowlist rules.
#[tauri::command(rename_all = "snake_case")]
pub fn set_mode(
    state: tauri::State<'_, AppState>,
    environment: config::Environment,
    role: config::Role,
) -> Result<UserConfig> {
    let cfg = config::set_mode(&state.home, environment, role)?;
    // Engine config depends on the profile, so running engines are restarted.
    if let Ok(mut engines) = state.engines.lock() {
        engines.clear();
    }
    Ok(cfg)
}

/// Switches the interface role. The installed environment stays locked, but
/// the role only controls authoring UI, so it remains user-switchable.
#[tauri::command(rename_all = "snake_case")]
pub fn set_role(state: tauri::State<'_, AppState>, role: config::Role) -> Result<UserConfig> {
    config::set_role(&state.home, role)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn list_apps(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<registry::InstalledApp>> {
    let home = state.home.clone();
    Ok(tauri::async_runtime::spawn_blocking(move || registry::list(&home))
        .await
        .unwrap_or_default())
}

/// Resolves a package path typed by the user. Relative paths are looked up in
/// the app's resource directory (bundled `dev-apps/`), then in the current
/// working directory, so bundled packages resolve in the installed build.
fn resolve_package_path(app: &tauri::AppHandle, raw: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(raw);
    if direct.exists() {
        return Some(direct);
    }
    if direct.is_absolute() {
        return None;
    }
    let mut roots = Vec::new();
    if let Ok(dir) = app.path().resource_dir() {
        roots.push(dir);
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    for root in roots {
        let candidate = root.join(raw);
        if candidate.exists() {
            return Some(candidate);
        }
        let nested = root.join("dev-apps").join(raw);
        if nested.exists() {
            return Some(nested);
        }
    }
    None
}

#[tauri::command(rename_all = "snake_case")]
pub async fn install_app(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    path: String,
) -> Result<registry::InstalledApp> {
    let src = resolve_package_path(&app, &path)
        .ok_or_else(|| Error::Msg(format!("package path does not exist: {path}")))?;
    let home = state.home.clone();
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let installed = registry::install_with(&home, &src, |app_id| {
            // Verification and downgrade checks passed: only now stop the
            // target app's engine, right before its directory is replaced.
            let state = handle.state::<AppState>();
            if let Ok(mut engines) = state.engines.lock() {
                engines.remove(app_id);
            };
            clear_pending_for_app(&handle, app_id);
        })?;
        // A new package version invalidates workspace- and binary-bound grants
        // until the operator approves it again. Do it only after the directory
        // really changed: a failed replace keeps the old version installed.
        permissions::revoke_app_grants(&home, &installed.app_id);
        let state = handle.state::<AppState>();
        clear_session_grants(&state, &installed.app_id, None);
        Ok(installed)
    })
    .await
    .map_err(|e| Error::Msg(format!("install task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn pick_package(kind: Option<String>) -> Result<Option<String>> {
    tauri::async_runtime::spawn_blocking(move || {
        let dialog = rfd::FileDialog::new().set_title("Пакет мини-приложения");
        let picked = match kind.as_deref() {
            Some("file") => dialog.add_filter("Пакет", &["zip"]).pick_file(),
            _ => dialog.pick_folder(),
        };
        Ok(picked.map(|path| path.display().to_string()))
    })
    .await
    .map_err(|e| Error::Msg(format!("package dialog failed: {e}")))?
}

fn safe_diagram_name(raw: &str, ext: &str) -> String {
    let file = raw.rsplit(['/', '\\']).next().unwrap_or("diagram");
    let stem = file.rsplit_once('.').map(|(name, _)| name).unwrap_or(file);
    let cleaned: String = stem
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        .take(80)
        .collect();
    if cleaned.is_empty() {
        format!("diagram.{ext}")
    } else {
        format!("{cleaned}.{ext}")
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn save_diagram(
    state: tauri::State<'_, AppState>,
    app_id: String,
    filename: String,
    format: String,
    content: String,
) -> Result<Option<String>> {
    registry::verified_manifest(&state.home, &app_id)?;
    let (ext, label, bytes) = match format.to_ascii_lowercase().as_str() {
        "svg" => ("svg", "SVG", content.into_bytes()),
        "png" => {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(content.trim())
                .map_err(|e| Error::Msg(format!("png decode failed: {e}")))?;
            ("png", "PNG", decoded)
        }
        _ => return msg("unsupported diagram format"),
    };
    if bytes.len() > 20 * 1024 * 1024 {
        return msg("diagram is too large to save");
    }
    let default_name = safe_diagram_name(&filename, ext);
    tauri::async_runtime::spawn_blocking(move || {
        let Some(mut path) = rfd::FileDialog::new()
            .set_title("Сохранить схему")
            .set_file_name(&default_name)
            .add_filter(label, &[ext])
            .save_file()
        else {
            return Ok(None);
        };
        let has_expected_ext = path
            .extension()
            .and_then(|value| value.to_str())
            .map(|value| value.eq_ignore_ascii_case(ext))
            .unwrap_or(false);
        if !has_expected_ext {
            path.set_extension(ext);
        }
        std::fs::write(&path, bytes)?;
        Ok(Some(path.display().to_string()))
    })
    .await
    .map_err(|e| Error::Msg(format!("diagram save task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub fn remove_app(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<()> {
    let home = state.home.clone();
    cancel_package_tool(&home, &app_id);
    if let Ok(mut engines) = state.engines.lock() {
        engines.remove(&app_id);
    }
    let result = registry::remove(&home, &app_id);
    if result.is_ok() {
        permissions::revoke_app_grants(&home, &app_id);
        clear_session_grants(&state, &app_id, None);
        clear_pending_for_app(&app, &app_id);
    }
    result
}

#[tauri::command(rename_all = "snake_case")]
pub fn app_history(state: tauri::State<'_, AppState>, app_id: String) -> Vec<registry::ArchivedVersion> {
    registry::history(&state.home, &app_id)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn rollback_app(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    app_id: String,
    version: Option<String>,
) -> Result<registry::InstalledApp> {
    let home = state.home.clone();
    if let Ok(mut engines) = state.engines.lock() {
        engines.remove(&app_id);
    }
    let home_for_task = home.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        registry::rollback(&home_for_task, &app_id, version.as_deref())
    })
    .await
    .map_err(|e| Error::Msg(format!("rollback task failed: {e}")))?;
    if let Ok(installed) = &result {
        permissions::revoke_app_grants(&home, &installed.app_id);
        clear_session_grants(&state, &installed.app_id, None);
        clear_pending_for_app(&app, &installed.app_id);
    }
    result
}

#[tauri::command(rename_all = "snake_case")]
pub fn get_config(state: tauri::State<'_, AppState>) -> UserConfig {
    config::load(&state.home)
}

#[tauri::command(rename_all = "snake_case")]
pub fn save_config(state: tauri::State<'_, AppState>, mut config: UserConfig) -> Result<()> {
    // Workspaces, enabled apps and grants belong to their own commands. A
    // settings save carries whatever snapshot the UI loaded at start-up, so
    // trusting it would roll back a folder chosen (or an approval granted)
    // since then. Keep the values that are on disk.
    config = config::merge_settings(config::load(&state.home), config);
    config::save(&state.home, &config)?;
    // Engine config is generated at start, so running engines must be restarted
    // to pick up a new endpoint, model or key.
    if let Ok(mut engines) = state.engines.lock() {
        engines.clear();
    }
    // Stopping all engines also invalidates in-flight approvals and
    // session-scoped grants; persistent grants stay in the config.
    if let Ok(mut pending) = state.pending_permissions.lock() {
        pending.clear();
    }
    if let Ok(mut grants) = state.session_grants.lock() {
        grants.clear();
    }
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub fn llm_select(
    state: tauri::State<'_, AppState>,
    app_id: Option<String>,
    model: Option<String>,
) -> Result<()> {
    let mut cfg = config::load(&state.home);
    let requested = model
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    match app_id.as_deref() {
        Some(app_id) => {
            manifest::parse_id(app_id, "app")?;
            match &requested {
                Some(selection) => {
                    cfg.llm_models.insert(app_id.to_string(), selection.clone());
                }
                None => {
                    cfg.llm_models.remove(app_id);
                }
            }
        }
        None => cfg.llm_default = requested.clone(),
    }
    // Drop selections that point to a provider/model that no longer exists.
    cfg.normalize_llm();
    let stored = match app_id.as_deref() {
        Some(app_id) => cfg.llm_models.contains_key(app_id),
        None => cfg.llm_default.is_some(),
    };
    if requested.is_some() && !stored {
        return msg("unknown provider/model selection");
    }
    config::save(&state.home, &cfg)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn probe_endpoint(url: String) -> Probe {
    tauri::async_runtime::spawn_blocking(move || probe_endpoint_blocking(url))
        .await
        .unwrap_or(Probe {
            ok: false,
            millis: 0,
            detail: "probe task failed".into(),
        })
}

fn probe_endpoint_blocking(url: String) -> Probe {
    let Some((host, port)) = parse_host_port(&url) else {
        return Probe {
            ok: false,
            millis: 0,
            detail: "cannot parse host and port".into(),
        };
    };
    let addrs = match (host.as_str(), port).to_socket_addrs() {
        Ok(a) => a,
        Err(e) => {
            return Probe {
                ok: false,
                millis: 0,
                detail: format!("resolve failed: {e}"),
            }
        }
    };
    let start = Instant::now();
    for addr in addrs {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok() {
            return Probe {
                ok: true,
                millis: start.elapsed().as_millis() as u64,
                detail: format!("TCP connect ok ({addr})"),
            };
        }
    }
    Probe {
        ok: false,
        millis: start.elapsed().as_millis() as u64,
        detail: "TCP connect failed".into(),
    }
}

fn parse_host_port(url: &str) -> Option<(String, u16)> {
    let trimmed = url.trim();
    let (rest, default_port) = if let Some(r) = trimmed.strip_prefix("https://") {
        (r, 443u16)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (r, 80u16)
    } else {
        (trimmed, 0u16)
    };
    let hostport = rest.split('/').next()?;
    if hostport.is_empty() {
        return None;
    }
    if let Some((h, p)) = hostport.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Some((h.to_string(), port));
        }
    }
    if default_port == 0 {
        None
    } else {
        Some((hostport.to_string(), default_port))
    }
}

#[tauri::command(rename_all = "snake_case")]
pub fn secrets_list(state: tauri::State<'_, AppState>) -> Result<Vec<String>> {
    Ok(SecretStore::new(&state.home)
        .list()?
        .into_iter()
        .filter(|name| !name.starts_with("app."))
        .collect())
}

#[tauri::command(rename_all = "snake_case")]
pub fn secret_store(state: tauri::State<'_, AppState>, name: String, value: String) -> Result<()> {
    SecretStore::new(&state.home).store(&name, &value)
}

#[tauri::command(rename_all = "snake_case")]
pub fn secret_delete(state: tauri::State<'_, AppState>, name: String) -> Result<()> {
    SecretStore::new(&state.home).delete(&name)
}

fn declared_tool_secrets(
    app: &crate::manifest::Manifest,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut out: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for tool in &app.tools {
        for (env, secret) in &tool.secrets {
            let entry = out.entry(secret.clone()).or_default();
            if !entry.contains(env) {
                entry.push(env.clone());
            }
        }
    }
    for envs in out.values_mut() {
        envs.sort();
    }
    out
}

#[tauri::command(rename_all = "snake_case")]
pub fn app_secrets(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<Vec<AppSecretInfo>> {
    let app = registry::verified_manifest(&state.home, &app_id)?;
    let secrets = SecretStore::new(&state.home);
    let mut out = Vec::new();
    for (name, envs) in declared_tool_secrets(&app) {
        let scope = if secrets.load_scoped(&app_id, &name)?.is_some() {
            "app"
        } else if secrets.load(&name)?.is_some() {
            "global"
        } else {
            "none"
        };
        out.push(AppSecretInfo {
            name,
            envs,
            scope: scope.to_string(),
        });
    }
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub fn app_secret_set(
    state: tauri::State<'_, AppState>,
    app_id: String,
    name: String,
    value: String,
) -> Result<()> {
    if value.is_empty() {
        return msg("secret value is empty");
    }
    if manifest::is_reserved_secret(&name) {
        return msg(format!("secret name '{name}' is reserved by the platform"));
    }
    let app = registry::verified_manifest(&state.home, &app_id)?;
    if !declared_tool_secrets(&app).contains_key(&name) {
        return msg(format!(
            "secret '{name}' is not declared by the signed manifest of {app_id}"
        ));
    }
    SecretStore::new(&state.home).store(
        &SecretStore::scoped_name(&app_id, &name),
        &value,
    )
}

#[tauri::command(rename_all = "snake_case")]
pub fn app_secret_delete(
    state: tauri::State<'_, AppState>,
    app_id: String,
    name: String,
) -> Result<()> {
    let app = registry::verified_manifest(&state.home, &app_id)?;
    if !declared_tool_secrets(&app).contains_key(&name) {
        return msg(format!(
            "secret '{name}' is not declared by the signed manifest of {app_id}"
        ));
    }
    SecretStore::new(&state.home).delete_scoped(&app_id, &name)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn open_app(state: tauri::State<'_, AppState>, app_id: String) -> Result<SessionInfo> {
    manifest::parse_id(&app_id, "app")?;
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<SessionInfo> {
        // Fail-closed: the package is re-verified on every open.
        registry::verified_manifest(&home, &app_id)?;
        let workspace = config::workspace(&home, &app_id);
        Ok(SessionInfo {
            app_id,
            workspace: workspace.display().to_string(),
        })
    })
    .await
    .map_err(|e| Error::Msg(format!("open task failed: {e}")))?
}

/// Kills the package tool process tree recorded by the proxy. The proxy runs in
/// its own process, so neither the engine abort nor closing the app stops a
/// converter by itself: the pid file is the only shared handle.
fn cancel_package_tool(home: &std::path::Path, app_id: &str) {
    let marker = home
        .join("apps")
        .join(app_id)
        .join("engine")
        .join("tool.pid");
    let Ok(raw) = std::fs::read_to_string(&marker) else {
        return;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        let _ = std::fs::remove_file(&marker);
        return;
    };
    let mut kill = std::process::Command::new("taskkill");
    kill.args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        kill.creation_flags(0x0800_0000);
    }
    let _ = kill.status();
    let _ = std::fs::remove_file(&marker);
}

#[tauri::command(rename_all = "snake_case")]
pub fn close_app(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<()> {
    cancel_package_tool(&state.home, &app_id);
    if let Ok(mut engines) = state.engines.lock() {
        engines.remove(&app_id);
    }
    clear_busy_for_app(&app, &app_id);
    if let Ok(mut pending) = state.pending_permissions.lock() {
        pending.retain(|_, item| item.app_id != app_id);
    }
    clear_session_grants(&state, &app_id, None);
    Ok(())
}

/// Closing the workspace returns to the catalog, so every app engine is
/// stopped. Switching between apps keeps engines alive instead.
#[tauri::command(rename_all = "snake_case")]
pub fn close_all_apps(app: tauri::AppHandle, state: tauri::State<'_, AppState>) -> Result<()> {
    if let Ok(entries) = std::fs::read_dir(state.home.join("apps")) {
        for entry in entries.flatten() {
            if let Some(app_id) = entry.file_name().to_str() {
                cancel_package_tool(&state.home, app_id);
            }
        }
    }
    if let Ok(mut engines) = state.engines.lock() {
        engines.clear();
    }
    clear_all_busy(&app);
    if let Ok(mut pending) = state.pending_permissions.lock() {
        pending.clear();
    }
    if let Ok(mut grants) = state.session_grants.lock() {
        grants.clear();
    }
    Ok(())
}

/// Stops every live engine, clears in-memory chat state (busy/starting,
/// approvals, session grants) and reaps engine processes left behind by a
/// crash or a force-killed window. Used by the "reset hung sessions" button:
/// an engine that stopped answering would otherwise keep a chat "busy" and
/// block the next start with a stale `engine.pid`.
#[tauri::command(rename_all = "snake_case")]
pub fn reset_hung_sessions(state: tauri::State<'_, AppState>) -> Result<serde_json::Value> {
    // Drop tracked engines first: `Engine::drop` kills the process tree and
    // removes its pid file, so the reap below only has true leftovers left.
    if let Ok(mut engines) = state.engines.lock() {
        engines.clear();
    }
    let busy_cleared = state
        .busy
        .lock()
        .map(|mut busy| {
            let count = busy.len();
            busy.clear();
            count
        })
        .unwrap_or(0);
    if let Ok(mut starting) = state.starting.lock() {
        starting.clear();
    }
    if let Ok(mut pending) = state.pending_permissions.lock() {
        pending.clear();
    }
    if let Ok(mut grants) = state.session_grants.lock() {
        grants.clear();
    }
    if let Ok(mut restart) = state.pending_restart.lock() {
        restart.clear();
    }

    let mut stopped = Vec::new();
    let mut problems = Vec::new();
    for app_id in registry::installed_ids(&state.home) {
        match crate::engine::kill_leftover(&state.home, &app_id) {
            Ok(()) => stopped.push(app_id),
            Err(error) => problems.push(format!("{app_id}: {error}")),
        }
    }
    Ok(serde_json::json!({
        "busy_cleared": busy_cleared,
        "stopped": stopped,
        "problems": problems,
    }))
}

#[derive(Serialize)]
pub struct WorkspaceChoice {
    pub path: String,
    pub interrupted: bool,
}

/// Lets the user pick the working folder for an app. The agent's file tools
/// are confined to this folder.
#[tauri::command(rename_all = "snake_case")]
pub async fn choose_workspace(
    app: tauri::AppHandle,
    app_id: String,
) -> Result<Option<WorkspaceChoice>> {
    manifest::parse_id(&app_id, "app")?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let Some(path) = rfd::FileDialog::new()
            .set_title("Рабочая папка приложения")
            .pick_folder()
        else {
            return Ok(None);
        };
        // Claim the start slot so chat_open cannot install an engine while the
        // folder is being swapped, and wait out a start that is already running.
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            {
                let mut starting = state
                    .starting
                    .lock()
                    .map_err(|_| Error::Msg("engine start lock poisoned".to_string()))?;
                if starting.insert(app_id.clone()) {
                    break;
                }
            }
            if Instant::now() > deadline {
                return msg("the engine is already starting for this app");
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        let _starting = StartingGuard {
            state: &*state,
            app_id: app_id.clone(),
        };
        let interrupted = state
            .busy
            .lock()
            .map(|busy| {
                let prefix = format!("{app_id}:");
                busy.keys().any(|key| key.starts_with(&prefix))
            })
            .unwrap_or(false);
        config::set_workspace(&state.home, &app_id, &path)?;
        // The old engine's MCP proxy is bound to the previous folder; replace
        // only this app's engine and leave other apps' running turns alone.
        cancel_package_tool(&state.home, &app_id);
        if let Ok(mut engines) = state.engines.lock() {
            engines.remove(&app_id);
        }
        clear_busy_for_app(&app, &app_id);
        // Workspace-scoped grants and in-flight approvals no longer apply.
        permissions::revoke_app_grants(&state.home, &app_id);
        clear_session_grants(&state, &app_id, None);
        clear_pending_for_app(&app, &app_id);
        if let Ok(mut restart) = state.pending_restart.lock() {
            restart.remove(&app_id);
        }
        Ok(Some(WorkspaceChoice {
            path: path.display().to_string(),
            interrupted,
        }))
    })
    .await
    .map_err(|e| Error::Msg(format!("workspace dialog failed: {e}")))?
}

/* ---------- workspace artifacts from the chat ---------- */

/// Resolves a chat-supplied relative path before any shell action.
fn workspace_target(home: &std::path::Path, app_id: &str, raw: &str) -> Result<std::path::PathBuf> {
    manifest::parse_id(app_id, "app")?;
    let workspace = config::workspace(home, app_id);
    workspace::resolve(&workspace, raw)
}

fn audit_workspace(
    home: &std::path::Path,
    app_id: &str,
    tool: &str,
    raw: &str,
    failed: bool,
    problem: Option<String>,
) {
    audit(
        home,
        app_id,
        serde_json::json!({
            "ts": artifacts::now_secs(),
            "app_id": app_id,
            "source": "user",
            "action": "workspace",
            "tool": tool,
            "path": raw.chars().take(400).collect::<String>(),
            "failed": failed,
            "problem": problem,
        }),
    );
}

/// Opens one artifact in its default handler. Executable and script extensions
/// are refused even when a handler exists.
#[tauri::command(rename_all = "snake_case")]
pub async fn workspace_file_open(
    state: tauri::State<'_, AppState>,
    app_id: String,
    path: String,
) -> Result<()> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = (|| {
            let target = workspace_target(&home, &app_id, &path)?;
            if !workspace::openable(&target) {
                return msg("this file type is not opened from the chat");
            }
            workspace::open_path(&target)
        })();
        audit_workspace(
            &home,
            &app_id,
            "workspace_file_open",
            &path,
            result.is_err(),
            result.as_ref().err().map(|e| e.to_string()),
        );
        result
    })
    .await
    .map_err(|e| Error::Msg(format!("open task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn workspace_file_reveal(
    state: tauri::State<'_, AppState>,
    app_id: String,
    path: String,
) -> Result<()> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = (|| {
            let target = workspace_target(&home, &app_id, &path)?;
            workspace::reveal_path(&target)
        })();
        audit_workspace(
            &home,
            &app_id,
            "workspace_file_reveal",
            &path,
            result.is_err(),
            result.as_ref().err().map(|e| e.to_string()),
        );
        result
    })
    .await
    .map_err(|e| Error::Msg(format!("reveal task failed: {e}")))?
}

/// Saves a copy outside the workspace. Returns the chosen destination.
#[tauri::command(rename_all = "snake_case")]
pub async fn workspace_file_save_copy(
    state: tauri::State<'_, AppState>,
    app_id: String,
    path: String,
) -> Result<Option<String>> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = (|| {
            let target = workspace_target(&home, &app_id, &path)?;
            workspace::save_copy(&target)
        })();
        audit_workspace(
            &home,
            &app_id,
            "workspace_file_save_copy",
            &path,
            result.is_err(),
            result.as_ref().err().map(|e| e.to_string()),
        );
        Ok(result?.map(|value| value.display().to_string()))
    })
    .await
    .map_err(|e| Error::Msg(format!("save task failed: {e}")))?
}

/// Opens an http(s)/mailto link from the chat in the system browser or mail app.
#[tauri::command(rename_all = "snake_case")]
pub async fn open_external(url: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || workspace::open_url(&url))
        .await
        .map_err(|e| Error::Msg(format!("open link task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn workspace_open_folder(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<()> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        manifest::parse_id(&app_id, "app")?;
        let workspace = config::workspace(&home, &app_id);
        let target = workspace.display().to_string();
        let result = if workspace.is_dir() {
            workspace::open_path(&workspace)
        } else {
            msg("workspace folder does not exist")
        };
        audit_workspace(
            &home,
            &app_id,
            "workspace_open_folder",
            &target,
            result.is_err(),
            result.as_ref().err().map(|e| e.to_string()),
        );
        result
    })
    .await
    .map_err(|e| Error::Msg(format!("folder task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn artifacts_usage(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<artifacts::Usage> {
    manifest::parse_id(&app_id, "app")?;
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let root = artifacts::sessions_root(&home, &app_id);
        Ok(artifacts::usage(&root))
    })
    .await
    .map_err(|e| Error::Msg(format!("artifact usage scan failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn artifact_grep(
    state: tauri::State<'_, AppState>,
    app_id: String,
    query: String,
    session: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<artifacts::GrepHit>> {
    manifest::parse_id(&app_id, "app")?;
    let root = artifacts::sessions_root(&state.home, &app_id);
    tauri::async_runtime::spawn_blocking(move || {
        artifacts::grep(
            &root,
            &query,
            session.as_deref(),
            limit.unwrap_or(50).clamp(1, 500),
        )
    })
    .await
    .map_err(|e| Error::Msg(format!("artifact grep failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn artifact_dumps(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<Vec<artifacts::DumpFile>> {
    manifest::parse_id(&app_id, "app")?;
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let root = artifacts::sessions_root(&home, &app_id);
        Ok(artifacts::list_dumps(&root))
    })
    .await
    .map_err(|e| Error::Msg(format!("artifact dump scan failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn export_artifacts(
    app: tauri::AppHandle,
    app_id: String,
    session: Option<String>,
) -> Result<Option<artifacts::ExportReport>> {
    manifest::parse_id(&app_id, "app")?;
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let Some(dest) = rfd::FileDialog::new()
            .set_title("Экспорт дампов артефактов")
            .pick_folder()
        else {
            return Ok(None);
        };
        let root = artifacts::sessions_root(&state.home, &app_id);
        artifacts::export(&root, session.as_deref(), &dest).map(Some)
    })
    .await
    .map_err(|e| Error::Msg(format!("artifact export dialog failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub fn cleanup_artifacts(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<artifacts::SweepReport> {
    manifest::parse_id(&app_id, "app")?;
    let policy = config::policy(&state.home);
    let root = artifacts::sessions_root(&state.home, &app_id);
    artifacts::sweep(&root, &policy)
}

#[tauri::command(rename_all = "snake_case")]
pub fn memory_status(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<serde_json::Value> {
    manifest::parse_id(&app_id, "app")?;
    let workspace = config::workspace(&state.home, &app_id);
    let stats = crate::memory::stats(&state.home, &app_id, &workspace)?;
    Ok(serde_json::json!({
        "enabled": config::memory_enabled(&state.home, &app_id),
        "workspace": workspace.display().to_string(),
        "count": stats.count,
        "bytes": stats.bytes,
        "latest_ts": stats.latest_ts,
        "limit": crate::memory::MAX_FACTS
    }))
}

#[tauri::command(rename_all = "snake_case")]
pub fn memory_set_enabled(
    state: tauri::State<'_, AppState>,
    app_id: String,
    enabled: bool,
) -> Result<serde_json::Value> {
    manifest::parse_id(&app_id, "app")?;
    config::set_memory_enabled(&state.home, &app_id, enabled)?;
    let prefix = format!("{app_id}:");
    let busy = state
        .busy
        .lock()
        .map(|set| set.keys().any(|key| key.starts_with(&prefix)))
        .unwrap_or(false);
    let mut applied = true;
    let mut restarted = false;
    if busy {
        // The running engine keeps its old tool list; restart it when the turn
        // finishes instead of killing an active turn.
        applied = false;
        if let Ok(mut pending) = state.pending_restart.lock() {
            pending.insert(app_id.clone());
        }
    } else {
        if let Ok(mut pending) = state.pending_restart.lock() {
            pending.remove(&app_id);
        }
        if let Ok(mut engines) = state.engines.lock() {
            restarted = engines.remove(&app_id).is_some();
        }
    }
    Ok(serde_json::json!({
        "enabled": enabled,
        "applied": applied,
        "restarted": restarted
    }))
}

#[tauri::command(rename_all = "snake_case")]
pub fn memory_list(
    state: tauri::State<'_, AppState>,
    app_id: String,
    query: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<serde_json::Value> {
    manifest::parse_id(&app_id, "app")?;
    let workspace = config::workspace(&state.home, &app_id);
    let offset = offset.unwrap_or(0);
    let limit = limit.unwrap_or(50).clamp(1, 200);
    let (facts, total) = crate::memory::list(
        &state.home,
        &app_id,
        &workspace,
        query.as_deref().unwrap_or(""),
        offset,
        limit,
    )?;
    Ok(serde_json::json!({
        "facts": facts,
        "total": total,
        "offset": offset,
        "limit": limit,
        "has_more": offset.saturating_add(facts.len()) < total
    }))
}

#[tauri::command(rename_all = "snake_case")]
pub fn memory_forget(
    state: tauri::State<'_, AppState>,
    app_id: String,
    id: String,
) -> Result<bool> {
    manifest::parse_id(&app_id, "app")?;
    let workspace = config::workspace(&state.home, &app_id);
    crate::memory::forget(&state.home, &app_id, &workspace, &id)
}

#[tauri::command(rename_all = "snake_case")]
pub fn memory_clear(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<usize> {
    manifest::parse_id(&app_id, "app")?;
    let workspace = config::workspace(&state.home, &app_id);
    crate::memory::clear(&state.home, &app_id, &workspace)
}

#[cfg(test)]
mod tests {
    use super::{
        audit, audit_rotate_if_needed, audit_rotated_path, parse_host_port, read_tail,
        safe_diagram_name, AUDIT_KEEP_FILES,
    };

    #[test]
    fn diagram_names_cannot_escape_or_keep_a_foreign_extension() {
        assert_eq!(safe_diagram_name("../../evil.svg", "svg"), "evil.svg");
        assert_eq!(safe_diagram_name("C:\\tmp\\chart.png", "png"), "chart.png");
        assert_eq!(safe_diagram_name("", "svg"), "diagram.svg");
        assert_eq!(safe_diagram_name("схема.svg", "svg"), "diagram.svg");
    }

    #[test]
    fn audit_tail_reads_the_end_of_a_large_journal() {
        let dir = std::env::temp_dir().join(format!(
            "eco-audit-tail-{}-{}",
            std::process::id(),
            crate::artifacts::now_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.jsonl");
        let mut text = String::new();
        for line in 0..4000 {
            text.push_str(&format!(
                "{{\"ts\":{line},\"pad\":\"{}\"}}\n",
                "x".repeat(60)
            ));
        }
        std::fs::write(&path, &text).unwrap();
        assert!(text.len() > 64 * 1024);

        let tail = read_tail(&path, 3).unwrap();
        assert_eq!(tail.len(), 3);
        assert!(tail[2].contains("\"ts\":3999"));
        assert!(tail[0].contains("\"ts\":3997"));

        let all = read_tail(&path, 5000).unwrap();
        assert_eq!(all.len(), 4000);
        assert!(all[0].contains("\"ts\":0"));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit_rotation_keeps_a_bounded_number_of_files() {
        let dir = std::env::temp_dir().join(format!(
            "eco-audit-rotate-{}-{}",
            std::process::id(),
            crate::artifacts::now_secs()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.jsonl");

        let rounds = AUDIT_KEEP_FILES + 2;
        for round in 0..rounds {
            std::fs::write(&path, format!("round {round} {}", "x".repeat(64))).unwrap();
            assert!(audit_rotate_if_needed(&path, 32).unwrap());
        }

        assert!(!path.exists());
        for index in 1..=AUDIT_KEEP_FILES {
            assert!(audit_rotated_path(&path, index).exists());
        }
        assert!(!audit_rotated_path(&path, AUDIT_KEEP_FILES + 1).exists());
        let newest = std::fs::read_to_string(audit_rotated_path(&path, 1)).unwrap();
        assert!(newest.contains(&format!("round {}", rounds - 1)));

        // A small recent journal is left alone.
        std::fs::write(&path, "small\n").unwrap();
        assert!(!audit_rotate_if_needed(&path, 4096).unwrap());
        assert!(path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn audit_appends_from_threads_are_not_lost() {
        let home = std::env::temp_dir().join(format!(
            "eco-audit-concurrent-{}-{}",
            std::process::id(),
            crate::artifacts::now_secs()
        ));
        std::fs::create_dir_all(&home).unwrap();

        std::thread::scope(|scope| {
            for thread in 0..6 {
                let home = home.clone();
                scope.spawn(move || {
                    for item in 0..50 {
                        audit(
                            &home,
                            "app",
                            serde_json::json!({ "ts": item, "thread": thread }),
                        );
                    }
                });
            }
        });

        let text = std::fs::read_to_string(home.join("audit/app.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 300);
        for line in text.lines() {
            serde_json::from_str::<serde_json::Value>(line).unwrap();
        }

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parses_endpoints() {
        assert_eq!(
            parse_host_port("https://llm.gpb.local/v1"),
            Some(("llm.gpb.local".to_string(), 443))
        );
        assert_eq!(
            parse_host_port("http://10.0.0.5:8080/api"),
            Some(("10.0.0.5".to_string(), 8080))
        );
        assert_eq!(
            parse_host_port("https://gw:9443"),
            Some(("gw".to_string(), 9443))
        );
        assert_eq!(parse_host_port("just-a-host"), None);
    }
}

#[derive(Debug, Serialize)]
pub struct McpServerInfo {
    pub id: String,
    pub url: String,
    pub has_token: bool,
    pub allow_invalid_certs: bool,
    /// `global`, `app` or `none`.
    pub scope: String,
    pub has_app_override: bool,
}

#[derive(Debug, Serialize)]
pub struct AppSecretInfo {
    pub name: String,
    pub envs: Vec<String>,
    /// `global`, `app` or `none`.
    pub scope: String,
}

#[derive(Debug, Serialize)]
pub struct McpCallResult {
    pub bytes: usize,
    pub truncated: bool,
    pub result: String,
}

/// Journals rotate before they become slow to read or copy. Ten megabytes is
/// roughly a month of normal use; three older files are kept.
const AUDIT_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
const AUDIT_KEEP_FILES: u32 = 3;
const AUDIT_MAX_AGE_SECS: u64 = 24 * 60 * 60;

/// Test hook: `ECO_AUDIT_ROTATE_BYTES` lowers the threshold without exposing
/// rotation settings in the UI config.
fn audit_rotate_bytes() -> u64 {
    std::env::var("ECO_AUDIT_ROTATE_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(AUDIT_ROTATE_BYTES)
}

/// Serializes journal appends between the platform process and every
/// `--mcp-proxy` child: both write the same `audit/<app>.jsonl`.
fn audit_lock(home: &std::path::Path) -> Option<crate::sync::NamedLock> {
    crate::sync::named_lock("audit", home)
}

fn audit_rotated_path(path: &std::path::Path, index: u32) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

/// Rotates `path` to `.1` when it is too large or older than a day, shifting
/// older journals to `.2`, `.3` and dropping the fourth. Returns whether a
/// rotation happened.
fn audit_rotate_if_needed(path: &std::path::Path, bytes: u64) -> std::io::Result<bool> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    if meta.len() == 0 {
        return Ok(false);
    }
    let too_big = meta.len() >= bytes;
    let too_old = meta
        .modified()
        .ok()
        .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
        .map(|age| age.as_secs() >= AUDIT_MAX_AGE_SECS)
        .unwrap_or(false);
    if !too_big && !too_old {
        return Ok(false);
    }
    let _ = std::fs::remove_file(audit_rotated_path(path, AUDIT_KEEP_FILES));
    for index in (1..AUDIT_KEEP_FILES).rev() {
        let from = audit_rotated_path(path, index);
        if from.exists() {
            std::fs::rename(&from, audit_rotated_path(path, index + 1))?;
        }
    }
    std::fs::rename(path, audit_rotated_path(path, 1))?;
    Ok(true)
}

pub fn audit(home: &std::path::Path, app_id: &str, entry: serde_json::Value) {
    use std::io::Write;
    let dir = home.join("audit");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    // Hold the cross-process lock across rotation and append, so the rename
    // cannot race a write from the proxy.
    let _guard = audit_lock(home);
    let path = dir.join(format!("{app_id}.jsonl"));
    if let Err(e) = audit_rotate_if_needed(&path, audit_rotate_bytes()) {
        eprintln!(
            "eco-platform audit: rotation failed for {}: {e}",
            path.display()
        );
    }
    let line = format!("{entry}\n");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_servers(state: tauri::State<'_, AppState>) -> Result<Vec<String>> {
    mcp::list(&SecretStore::new(&state.home))
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_server_get(state: tauri::State<'_, AppState>, id: String) -> Result<McpServerInfo> {
    let def = mcp::get(&SecretStore::new(&state.home), &id)?;
    Ok(McpServerInfo {
        id: def.id,
        url: mask_url(&def.url),
        has_token: def.token.is_some(),
        allow_invalid_certs: def.allow_invalid_certs,
        scope: "global".to_string(),
        has_app_override: false,
    })
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_server_save(
    state: tauri::State<'_, AppState>,
    id: String,
    url: String,
    token: Option<String>,
    allow_invalid_certs: Option<bool>,
) -> Result<()> {
    let secrets = SecretStore::new(&state.home);
    let def = mcp::ServerDef {
        id,
        url: url.trim().to_string(),
        token: token.filter(|t| !t.trim().is_empty()),
        allow_invalid_certs: allow_invalid_certs.unwrap_or(false),
    };
    if def.url.is_empty() {
        return msg("mcp server url is empty");
    }
    mcp::put(&secrets, &def)
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_server_delete(state: tauri::State<'_, AppState>, id: String) -> Result<()> {
    mcp::delete(&SecretStore::new(&state.home), &id)
}

fn declared_mcp_ids(app: &crate::manifest::Manifest) -> Vec<String> {
    app.connections
        .iter()
        .filter(|connection| connection.kind == "http-mcp")
        .map(|connection| connection.id.clone())
        .collect()
}

fn mcp_app_info(
    home: &std::path::Path,
    app: &crate::manifest::Manifest,
    id: &str,
) -> Result<McpServerInfo> {
    let secrets = SecretStore::new(home);
    let scoped = mcp::get_scoped(&secrets, &app.app_id, id)?;
    let global = mcp::get(&secrets, id).ok();
    let (def, scope, has_app_override) = match (scoped, global) {
        (Some(def), _) => (Some(def), "app", true),
        (None, Some(def)) => (Some(def), "global", false),
        (None, None) => (None, "none", false),
    };
    Ok(McpServerInfo {
        id: id.to_string(),
        url: def.as_ref().map(|d| mask_url(&d.url)).unwrap_or_default(),
        has_token: def.as_ref().and_then(|d| d.token.as_ref()).is_some(),
        allow_invalid_certs: def.as_ref().map(|d| d.allow_invalid_certs).unwrap_or(false),
        scope: scope.to_string(),
        has_app_override,
    })
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_app_servers(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Result<Vec<McpServerInfo>> {
    let app = registry::verified_manifest(&state.home, &app_id)?;
    let mut out = Vec::new();
    for id in declared_mcp_ids(&app) {
        out.push(mcp_app_info(&state.home, &app, &id)?);
    }
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_app_server_save(
    state: tauri::State<'_, AppState>,
    app_id: String,
    id: String,
    url: String,
    token: Option<String>,
    allow_invalid_certs: Option<bool>,
) -> Result<()> {
    let app = registry::verified_manifest(&state.home, &app_id)?;
    if !declared_mcp_ids(&app).iter().any(|declared| declared == &id) {
        return msg(format!(
            "mcp server {id} is not declared by the signed manifest of {app_id}"
        ));
    }
    let secrets = SecretStore::new(&state.home);
    let existing = mcp::get_scoped(&secrets, &app_id, &id)?;
    let global = mcp::get(&secrets, &id).ok();
    let base_url = url.trim().to_string();
    let resolved_url = if !base_url.is_empty() {
        base_url
    } else {
        existing
            .as_ref()
            .map(|def| def.url.clone())
            .or_else(|| global.as_ref().map(|def| def.url.clone()))
            .ok_or_else(|| {
                Error::Msg("mcp server url is empty: there is no existing value to keep".into())
            })?
    };
    let token = match token {
        Some(value) if value.trim().is_empty() => None,
        Some(value) => Some(value),
        None => existing
            .as_ref()
            .and_then(|def| def.token.clone())
            .or_else(|| global.as_ref().and_then(|def| def.token.clone())),
    };
    let allow_invalid = allow_invalid_certs.unwrap_or_else(|| {
        existing
            .as_ref()
            .map(|def| def.allow_invalid_certs)
            .or_else(|| global.as_ref().map(|def| def.allow_invalid_certs))
            .unwrap_or(false)
    });
    let def = mcp::ServerDef {
        id,
        url: resolved_url,
        token,
        allow_invalid_certs: allow_invalid,
    };
    mcp::put_for_app(&secrets, &app_id, &def)
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_app_server_delete(
    state: tauri::State<'_, AppState>,
    app_id: String,
    id: String,
) -> Result<()> {
    mcp::delete_for_app(&SecretStore::new(&state.home), &app_id, &id)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_probe(app: tauri::AppHandle, id: String) -> Result<serde_json::Value> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let def = mcp::get(&SecretStore::new(&state.home), &id)?;
        probe_mcp(def)
    })
    .await
    .map_err(|e| Error::Msg(format!("mcp probe task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_app_probe(
    app: tauri::AppHandle,
    app_id: String,
    id: String,
) -> Result<serde_json::Value> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let def = mcp::get_for_app(&SecretStore::new(&state.home), &app_id, &id)?;
        probe_mcp(def)
    })
    .await
    .map_err(|e| Error::Msg(format!("mcp app probe task failed: {e}")))?
}

fn probe_mcp(def: mcp::ServerDef) -> Result<serde_json::Value> {
    let session = McpSession::connect(def)?;
    let tools = session.list_tools()?;
    let names: Vec<serde_json::Value> = tools
        .iter()
        .map(|t| t.get("name").cloned().unwrap_or(serde_json::Value::Null))
        .collect();
    Ok(serde_json::json!({
        "protocol": session.protocol,
        "server": session.server,
        "tools": names
    }))
}
#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_call(
    app: tauri::AppHandle,
    app_id: String,
    server_id: String,
    tool: String,
    arguments: serde_json::Value,
) -> Result<McpCallResult> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let (bytes, truncated, result) =
            crate::mcp_call_for_app(&state.home, &app_id, &server_id, &tool, arguments)?;
        Ok(McpCallResult {
            bytes,
            truncated,
            result,
        })
    })
    .await
    .map_err(|e| Error::Msg(format!("mcp call task failed: {e}")))?
}
/// Reads only the tail of an append-only journal: the audit log grows without
/// rotation, so a full read per settings open would get slower every week.
fn read_tail(path: &std::path::Path, limit: usize) -> Result<Vec<String>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(Vec::new());
    }
    let mut take = (64 * 1024u64).min(size);
    loop {
        let start = size.saturating_sub(take);
        file.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::with_capacity(take as usize);
        file.read_to_end(&mut buf)?;
        let text = String::from_utf8_lossy(&buf);
        let mut found: Vec<String> = text.lines().map(str::to_string).collect();
        // A non-zero start usually lands mid-line; drop that fragment.
        if start > 0 && !found.is_empty() {
            found.remove(0);
        }
        if start == 0 || found.len() >= limit {
            if found.len() > limit {
                let cut = found.len() - limit;
                found.drain(0..cut);
            }
            return Ok(found);
        }
        take = (take * 2).min(size);
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn audit_tail(
    state: tauri::State<'_, AppState>,
    app_id: String,
    limit: Option<usize>,
) -> Result<Vec<String>> {
    manifest::parse_id(&app_id, "app")?;
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = home.join("audit").join(format!("{app_id}.jsonl"));
        if !path.exists() {
            return Ok(Vec::new());
        }
        read_tail(&path, limit.unwrap_or(20).min(200))
    })
    .await
    .map_err(|e| Error::Msg(format!("audit tail failed: {e}")))?
}

/// Keeps the secret part of an MCP URL out of the UI and out of logs.
fn mask_url(url: &str) -> String {
    let (head, tail) = match url.split_once("://") {
        Some((scheme, rest)) => (format!("{scheme}://"), rest.to_string()),
        None => (String::new(), url.to_string()),
    };
    let (host, path) = match tail.split_once('/') {
        Some((h, p)) => (h.to_string(), p.to_string()),
        None => (tail, String::new()),
    };
    if path.is_empty() {
        format!("{head}{host}")
    } else {
        format!("{head}{host}/…")
    }
}

fn engines_lock<'a>(
    state: &'a AppState,
) -> Result<std::sync::MutexGuard<'a, std::collections::HashMap<String, crate::engine::Engine>>> {
    state
        .engines
        .lock()
        .map_err(|_| Error::Msg("engine lock poisoned".to_string()))
}

/// Starts (or returns) the engine for an app. Runs off the UI thread: engine
/// startup takes seconds and must never block the window.
#[tauri::command(rename_all = "snake_case")]
pub async fn chat_open(
    app: tauri::AppHandle,
    app_id: String,
) -> Result<crate::engine::ChatInfo> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        chat_open_blocking(&state, app_id)
    })
    .await
    .map_err(|e| Error::Msg(format!("engine start task failed: {e}")))?
}

struct StartingGuard<'a> {
    state: &'a AppState,
    app_id: String,
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut starting) = self.state.starting.lock() {
            starting.remove(&self.app_id);
        }
    }
}

fn chat_open_blocking(state: &AppState, app_id: String) -> Result<crate::engine::ChatInfo> {
    {
        let engines = engines_lock(state)?;
        if let Some(engine) = engines.get(&app_id) {
            return Ok(engine.info());
        }
    }

    {
        let mut starting = state
            .starting
            .lock()
            .map_err(|_| Error::Msg("engine start lock poisoned".to_string()))?;
        if !starting.insert(app_id.clone()) {
            drop(starting);
            // Another caller is already starting this engine (for example the
            // app-open and the first-send paths racing). Wait for that start
            // instead of failing the user with "already starting".
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
            loop {
                {
                    let engines = engines_lock(state)?;
                    if let Some(engine) = engines.get(&app_id) {
                        return Ok(engine.info());
                    }
                }
                let pending = state
                    .starting
                    .lock()
                    .map(|set| set.contains(&app_id))
                    .unwrap_or(false);
                if !pending {
                    break;
                }
                if std::time::Instant::now() > deadline {
                    return msg("the engine is already starting for this app");
                }
                std::thread::sleep(std::time::Duration::from_millis(150));
            }
            // The previous start finished without registering an engine; retry
            // the acquisition below instead of failing.
            let mut starting = state
                .starting
                .lock()
                .map_err(|_| Error::Msg("engine start lock poisoned".to_string()))?;
            if !starting.insert(app_id.clone()) {
                return msg("the engine is already starting for this app");
            }
        }
    }
    let _starting = StartingGuard {
        state,
        app_id: app_id.clone(),
    };
    let result = (|| -> Result<crate::engine::ChatInfo> {
        // The agent works in the user-chosen workspace.
        let workspace = config::workspace(&state.home, &app_id);
        let engine = crate::engine::Engine::start(&app_id, &state.home, &workspace)?;

        let mut engines = engines_lock(state)?;
        if let Some(existing) = engines.get(&app_id) {
            return Ok(existing.info());
        }
        let info = engine.info();
        let repair = engine.snapshot();
        engines.insert(app_id.clone(), engine);
        // Legacy chats still titled by app name are renamed from their first
        // user message in the background; this never blocks opening the app.
        std::thread::spawn(move || {
            let _ = repair.repair_generic_titles();
        });
        Ok(info)
    })();
    result
}
#[tauri::command(rename_all = "snake_case")]
pub fn chat_send(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    app_id: String,
    text: String,
    variant: Option<String>,
    attachments: Option<Vec<crate::engine::AttachmentInput>>,
) -> Result<()> {
    let session = {
        let engines = engines_lock(&state)?;
        engines
            .get(&app_id)
            .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?
            .snapshot()
    };

    let attachments = attachments.unwrap_or_default();
    let home = state.home.clone();
    let cfg = config::load(&state.home);
    let caps = cfg
        .selected_model(&app_id)
        .map(|selection| selection.capabilities)
        .unwrap_or_else(|| cfg.llm_capabilities.clone());
    if text.trim().is_empty() && attachments.is_empty() {
        return msg("message is empty");
    }
    crate::engine::validate_attachments(&attachments, caps.vision)?;
    // Cache images once so the history can reference them by hash instead of
    // re-sending base64 on every load. Failures are not fatal.
    for attachment in &attachments {
        let _ = crate::engine::save_attachment_image(
            &state.home,
            &app_id,
            &attachment.mime,
            &attachment.data,
        );
    }

    // Resolve the tool contract once per turn. The map is used by both the
    // approval broker and the engine's permission config, so it is verified
    // before the sidecar runs.
    let permission_ctx = PermissionContext::load(&state.home, &app_id)?;

    if let Some(variant) = variant.as_deref() {
        if !caps.allows_variant(variant) {
            return msg(if caps.reasoning {
                format!("reasoning variant '{variant}' is not enabled for this model")
            } else {
                "model is configured without reasoning support".to_string()
            });
        }
    }



    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // With approvals enabled the event stream is part of the tool contract:
    // without it a permission ask cannot be answered, so fail closed before
    // sending the prompt.
    let stream = session
        .event_stream()
        .map_err(|e| Error::Msg(format!("live event stream is unavailable: {e}")))?;
    let stop_stream = Arc::new(AtomicBool::new(false));

    let turn_started_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    let busy_key = format!("{}:{}", app_id, session.session_id);
    {
        let mut busy = state
            .busy
            .lock()
            .map_err(|_| Error::Msg("busy lock poisoned".to_string()))?;
        if busy.contains_key(&busy_key) {
            return msg("this chat is already working");
        }
        busy.insert(busy_key.clone(), turn_started_ms);
    }

    let _ = app.emit(
        "chat://busy",
        serde_json::json!({
            "app_id": app_id,
            "session": session.session_id,
            "busy": true,
            "started_at": turn_started_ms
        }),
    );

    // Liveness watchdog: a long tool can be silent for minutes, but a wedged
    // engine stops answering `/config` too. Three misses (~45 s) drop the dead
    // engine so the pending POST fails and the next open starts a fresh one.
    {
        let probe = session.clone();
        let stop = stop_stream.clone();
        let watchdog_app = app.clone();
        let watchdog_app_id = app_id.clone();
        std::thread::spawn(move || {
            let mut misses = 0u32;
            loop {
                for _ in 0..15 {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
                if probe.healthy() {
                    misses = 0;
                    continue;
                }
                misses += 1;
                if misses >= 3 {
                    let state = watchdog_app.state::<AppState>();
                    if let Ok(mut engines) = engines_lock(&state) {
                        engines.remove(&watchdog_app_id);
                    }
                    stop.store(true, Ordering::Relaxed);
                    return;
                }
            }
        });
    }

    // Subscribe to the engine bus before sending the prompt so reasoning and
    // the first text deltas are not lost. The final authoritative history is
    // still fetched when the prompt call returns.
    let stream_stop = stop_stream.clone();
    let stream_app = app.clone();
    let permission_app = app.clone();
    let permission_ctx = permission_ctx.clone();
    let stream_app_id = app_id.clone();
    let stream_session = session.clone();
    let stream_id = session.session_id.clone();
    std::thread::spawn(move || {
        let result = stream_session.consume_events(
            stream,
            &stream_stop,
            |items| {
                let _ = stream_app.emit(
                    "chat://stream",
                    serde_json::json!({
                        "app_id": stream_app_id,
                        "session": stream_id,
                        "items": items,
                        "started_at": turn_started_ms
                    }),
                );
            },
            move |event| handle_permission_event(&permission_app, &permission_ctx, event),
        );
        if let Err(e) = result {
            eprintln!("chat event stream failed: {e}");
        }
    });


    std::thread::spawn(move || {
        let title_source = if text.trim().is_empty() {
            attachments
                .first()
                .map(|attachment| attachment.filename.clone())
                .unwrap_or_default()
        } else {
            text.clone()
        };
        session.title_from_first_message(&title_source);
        // Every attachment is also copied into the workspace inbox, so package
        // tools (presentations, docs) can use the same file the model sees.
        let workspace = config::workspace(&home, &app_id);
        let mut prompt_text = text.clone();
        if config::memory_enabled(&home, &app_id) {
            let mut facts = crate::memory::search(
                &home,
                &app_id,
                &workspace,
                &text,
                5,
            )
            .unwrap_or_default();
            if facts.is_empty() && crate::memory::wants_recall(&text) {
                // Vague identity questions ("ты кто", "кто я", typos) should
                // still see recent facts even without a keyword match.
                facts = crate::memory::list(&home, &app_id, &workspace, "", 0, 3)
                    .map(|(facts, _)| facts)
                    .unwrap_or_default();
            }
            if let Some(block) = crate::memory::context_block(&facts) {
                if !prompt_text.trim().is_empty() {
                    prompt_text.push_str("\n\n");
                }
                prompt_text.push_str(&block);
            }
        }
        match crate::engine::stage_attachments(&workspace, &attachments) {
            Ok(staged) => {
                let hint = crate::engine::inbox_hint(&staged);
                if !staged.is_empty() {
                    audit(
                        &home,
                        &app_id,
                        serde_json::json!({
                            "ts": crate::artifacts::now_secs(),
                            "app_id": app_id,
                            "app_version": session.app_version,
                            "source": "platform",
                            "action": "attachment_inbox",
                            "ok": true,
                            "files": staged,
                        }),
                    );
                }
                if let Some(hint) = hint {
                    if !prompt_text.trim().is_empty() {
                        prompt_text.push_str("\n\n");
                    }
                    prompt_text.push_str(&hint);
                }
            }
            Err(e) => {
                // A read-only workspace must not break the turn: the model
                // still gets inline text/images, it just cannot use the file.
                eprintln!("attachment inbox failed: {e}");
                audit(
                    &home,
                    &app_id,
                    serde_json::json!({
                        "ts": crate::artifacts::now_secs(),
                        "app_id": app_id,
                        "app_version": session.app_version,
                        "source": "platform",
                        "action": "attachment_inbox",
                        "ok": false,
                        "problem": e.to_string(),
                    }),
                );
            }
        }
        let retry_app = app.clone();
        let retry_app_id = app_id.clone();
        let retry_session = session.session_id.clone();
        let result =
            session.prompt_with_retry(&prompt_text, variant.as_deref(), &attachments, move |notice| {
                let _ = retry_app.emit(
                    "chat://retry",
                    serde_json::json!({
                        "app_id": retry_app_id,
                        "session": retry_session,
                        "attempt": notice.attempt,
                        "max_attempts": notice.max_attempts,
                        "delay_ms": notice.delay_ms,
                        "message": notice.message,
                        "started_at": turn_started_ms
                    }),
                );
            });
        stop_stream.store(true, Ordering::Relaxed);
        let history = session.history_raw().ok();
        let finished = history
            .as_ref()
            .map(|raw| crate::engine::completed_after(raw, turn_started_ms))
            .unwrap_or(false);
        // The stop button removes the busy key at once. A worker that no longer
        // owns its turn must not publish anything: a late update would replace
        // the next turn's live state (and show an answer the user already
        // stopped), and a late busy=false would clear that next turn's timer.
        let still_owned = app
            .state::<AppState>()
            .busy
            .lock()
            .map(|busy| busy.get(&busy_key).copied() == Some(turn_started_ms))
            .unwrap_or(false);
        let publish = |raw: &serde_json::Value| {
            let items = crate::engine::parse_history(raw);
            let _ = app.emit(
                "chat://update",
                serde_json::json!({
                    "app_id": app_id,
                    "session": session.session_id,
                    "items": items,
                    "started_at": turn_started_ms
                }),
            );
        };
        if still_owned {
            match result {
                Ok(()) => {
                    if let Some(raw) = &history {
                        publish(raw);
                    }
                }
                // A lost response does not mean a lost turn: if the engine already
                // completed the message, this is a success, not an interruption.
                Err(_) if finished => {
                    if let Some(raw) = &history {
                        publish(raw);
                    }
                }
                Err(e) => {
                    let _ = app.emit(
                        "chat://error",
                        serde_json::json!({
                            "app_id": app_id,
                            "session": session.session_id,
                            "message": e.to_string(),
                            "interrupted": true,
                            "started_at": turn_started_ms
                        }),
                    );
                }
            }
            clear_pending_for_session(&app, &app_id, &session.session_id);
            if let Ok(mut busy) = app.state::<AppState>().busy.lock() {
                if busy.get(&busy_key).copied() == Some(turn_started_ms) {
                    busy.remove(&busy_key);
                }
            }
            // A memory toggle during an active turn is applied here, when the
            // engine is idle again.
            let restart = app
                .state::<AppState>()
                .pending_restart
                .lock()
                .map(|mut pending| pending.remove(&app_id))
                .unwrap_or(false);
            if restart {
                if let Ok(mut engines) = app.state::<AppState>().engines.lock() {
                    engines.remove(&app_id);
                }
            }
            let _ = app.emit(
                "chat://busy",
                serde_json::json!({
                    "app_id": app_id,
                    "session": session.session_id,
                    "busy": false,
                    "started_at": turn_started_ms
                }),
            );
        }
    });

    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub fn chat_permission(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    app_id: String,
    session_id: String,
    permission_id: String,
    decision: String,
) -> Result<()> {
    let pending = {
        let map = state
            .pending_permissions
            .lock()
            .map_err(|_| Error::Msg("permission lock poisoned".to_string()))?;
        map.get(&permission_id)
            .cloned()
            .ok_or_else(|| Error::Msg("permission request is no longer pending".to_string()))?
    };
    if pending.app_id != app_id || pending.session_id != session_id {
        return msg("permission request belongs to another app or session");
    }

    let session = {
        let engines = engines_lock(&state)?;
        let engine = engines
            .get(&app_id)
            .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
        if engine.session_id != session_id {
            return msg("the active chat session changed");
        }
        engine.snapshot()
    };

    match decision.as_str() {
        "once" => {
            session.reply_permission(&permission_id, "once")?;
            audit_permission(&app, &pending, "allow_once", "operator", None);
        }
        "session" => {
            if !pending.can_session {
                return msg("session grants are not available for this tool");
            }
            if let Ok(mut grants) = state.session_grants.lock() {
                let key = permissions::session_grant_key(
                    &pending.app_id,
                    &pending.session_id,
                    &pending.action,
                );
                grants.insert(
                    key,
                    permissions::SessionGrant {
                        app_id: pending.app_id.clone(),
                        session_id: pending.session_id.clone(),
                        action: pending.action.clone(),
                        created: artifacts::now_secs(),
                    },
                );
            }
            session.reply_permission(&permission_id, "once")?;
            audit_permission(&app, &pending, "allow_session", "operator", None);
        }
        "always" => {
            if !pending.can_always {
                return msg("persistent grants are not available for this tool");
            }
            let ctx = PermissionContext::load(&state.home, &app_id)?;
            let grant = permissions::new_grant(&pending, &ctx)
                .ok_or_else(|| Error::Msg("cannot build a permission grant".to_string()))?;
            let grant_id = grant.id.clone();
            let mut cfg = config::load(&state.home);
            permissions::upsert_grant(&mut cfg, grant);
            config::save(&state.home, &cfg)?;
            session.reply_permission(&permission_id, "once")?;
            audit_permission(
                &app,
                &pending,
                "allow_always",
                "operator",
                Some(&grant_id),
            );
        }
        "reject" => {
            session.reply_permission(&permission_id, "reject")?;
            audit_permission(&app, &pending, "reject", "operator", None);
            let cascaded: Vec<PendingPermission> = state
                .pending_permissions
                .lock()
                .map(|map| {
                    map.values()
                        .filter(|item| {
                            item.session_id == session_id && item.id != permission_id
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            for item in cascaded {
                // The turn is being torn down; answer every id or the engine
                // keeps waiting for a decision that will never arrive.
                let _ = session.reply_permission(&item.id, "reject");
                audit_permission(&app, &item, "reject_cascade", "operator_reject", None);
            }
            clear_pending_for_session(&app, &app_id, &session_id);
            return Ok(());
        }
        _ => return msg("unknown permission decision"),
    }

    if let Ok(mut map) = state.pending_permissions.lock() {
        map.remove(&permission_id);
    }
    emit_permission_resolved(&app, &pending);
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub fn permission_grants(
    state: tauri::State<'_, AppState>,
    app_id: Option<String>,
) -> Vec<permissions::PermissionGrant> {
    let cfg = config::load(&state.home);
    cfg.permissions
        .grants
        .into_iter()
        .filter(|grant| app_id.as_deref().map(|id| grant.app_id == id).unwrap_or(true))
        .collect()
}

#[tauri::command(rename_all = "snake_case")]
pub fn permission_revoke_grant(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<()> {
    let mut cfg = config::load(&state.home);
    let app_id = cfg
        .permissions
        .grants
        .iter()
        .find(|grant| grant.id == id)
        .map(|grant| grant.app_id.clone());
    let Some(app_id) = app_id else {
        return msg("permission grant not found");
    };
    cfg.permissions.grants.retain(|grant| grant.id != id);
    config::save(&state.home, &cfg)?;
    audit(
        &state.home,
        &app_id,
        serde_json::json!({
            "type": "permission",
            "ts": artifacts::now_secs(),
            "decision": "revoke_grant",
            "grant_id": id
        }),
    );
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct ChatStatus {
    pub busy: bool,
    /// Wall-clock start of the running turn (epoch ms), so the UI can rebuild
    /// the elapsed counter after a chat/app switch or a history reload.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
}

#[tauri::command(rename_all = "snake_case")]
pub fn chat_status(
    state: tauri::State<'_, AppState>,
    app_id: String,
    session_id: Option<String>,
) -> Result<ChatStatus> {
    let session = match session_id {
        Some(id) => id,
        None => {
            let engines = engines_lock(&state)?;
            engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?
                .session_id
                .clone()
        }
    };
    let key = format!("{}:{}", app_id, session);
    let started_at = state
        .busy
        .lock()
        .map_err(|_| Error::Msg("busy lock poisoned".to_string()))?
        .get(&key)
        .copied();
    Ok(ChatStatus {
        busy: started_at.is_some(),
        started_at,
    })
}
/// Pending approval asks for one chat. The UI is event-driven, so a missed or
/// overwritten event would leave the turn waiting with only the timer until the
/// ask times out. The permission card can always be rebuilt from here.
#[tauri::command(rename_all = "snake_case")]
pub fn chat_pending_permissions(
    state: tauri::State<'_, AppState>,
    app_id: String,
    session_id: String,
) -> Vec<PendingPermission> {
    let mut items: Vec<PendingPermission> = state
        .pending_permissions
        .lock()
        .map(|map| {
            map.values()
                .filter(|item| item.app_id == app_id && item.session_id == session_id)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    items.sort_by_key(|item| item.created);
    items
}

/// Open `platform_ask_user` forms for this app. The proxy writes requests to
/// the mailbox and blocks; the form is rebuilt from these files after a reload
/// or a missed event, exactly like pending permissions.
#[tauri::command(rename_all = "snake_case")]
pub fn chat_pending_questions(
    state: tauri::State<'_, AppState>,
    app_id: String,
) -> Vec<crate::ask_user::QuestionRequest> {
    crate::ask_user::pending(&state.home, &app_id)
}

/// Operator submitted the question form. The backend validates every answer
/// against the original schema and wakes the waiting MCP proxy.
#[tauri::command(rename_all = "snake_case")]
pub fn chat_answer_question(
    state: tauri::State<'_, AppState>,
    app_id: String,
    question_id: String,
    answers: serde_json::Value,
) -> Result<()> {
    crate::ask_user::answer(&state.home, &app_id, &question_id, &answers)
}

#[tauri::command(rename_all = "snake_case")]
pub fn chat_cancel_question(
    state: tauri::State<'_, AppState>,
    app_id: String,
    question_id: String,
) -> Result<()> {
    crate::ask_user::cancel(&state.home, &app_id, &question_id)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_abort(app: tauri::AppHandle, app_id: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let state = app.state::<AppState>();
        // A package tool runs in the proxy process, not under the engine request:
        // aborting the turn alone leaves the converter running. Kill its tree first.
        cancel_package_tool(&state.home, &app_id);
        // Sessions with a running turn. Collected before the abort call: the
        // platform keys turns by session, and the engine may have moved its
        // selected session when the user switched chats.
        let busy_sessions: Vec<(String, u64)> = state
            .busy
            .lock()
            .map(|busy| {
                let prefix = format!("{app_id}:");
                busy.iter()
                    .filter(|(key, _)| key.starts_with(&prefix))
                    .map(|(key, started)| (key.clone(), *started))
                    .collect()
            })
            .unwrap_or_default();
        // Snapshot the session and release the engine map before the HTTP call.
        // Holding the map while the engine is wedged blocked every other chat for
        // the whole abort timeout.
        let session = match engines_lock(&state) {
            Ok(engines) => engines.get(&app_id).map(|engine| engine.snapshot()),
            Err(_) => None,
        };
        let mut abort_failed = false;
        if let Some(session) = session.as_ref() {
            if busy_sessions.is_empty() {
                // No recorded turn (for example a stale UI): abort the selected
                // session anyway, which is what the button used to do.
                if let Err(e) = session.abort() {
                    abort_failed = true;
                    audit_chat_abort_failure(
                        &state,
                        &app_id,
                        &session.app_version,
                        &session.session_id,
                        &e.to_string(),
                    );
                }
            } else {
                for (key, _) in &busy_sessions {
                    let session_id = key.split_once(':').map(|(_, id)| id).unwrap_or_default();
                    if let Err(e) = session.abort_session(session_id) {
                        abort_failed = true;
                        audit_chat_abort_failure(
                            &state,
                            &app_id,
                            &session.app_version,
                            session_id,
                            &e.to_string(),
                        );
                    }
                }
            }
            // A wedged engine keeps a turn the user already stopped. Drop it so
            // the next open starts a fresh sidecar; sessions stay on disk.
            if abort_failed && !session.healthy() {
                if let Ok(mut engines) = engines_lock(&state) {
                    let same_engine = engines
                        .get(&app_id)
                        .map(|engine| engine.token_id == session.token_id)
                        .unwrap_or(false);
                    if same_engine {
                        engines.remove(&app_id);
                    }
                }
            }
        }
        // The worker thread releases the busy key only when the turn POST
        // returns, which may never happen for a stalled engine. Stopping must
        // release it now and tell the UI, so the timer stops immediately.
        for (key, started_at) in busy_sessions {
            if let Ok(mut busy) = state.busy.lock() {
                if busy.get(&key).copied() != Some(started_at) {
                    // A newer turn already owns this key; leave it alone.
                    continue;
                }
                busy.remove(&key);
            }
            let session_id = key
                .split_once(':')
                .map(|(_, session)| session.to_string())
                .unwrap_or_default();
            let _ = app.emit(
                "chat://busy",
                serde_json::json!({
                    "app_id": app_id.clone(),
                    "session": session_id,
                    "busy": false,
                    "started_at": started_at
                }),
            );
        }
        clear_pending_for_app(&app, &app_id);
        Ok(())
    })
    .await
    .map_err(|e| Error::Msg(format!("chat abort task failed: {e}")))?
}
#[tauri::command(rename_all = "snake_case")]
pub fn chat_image(
    app: tauri::AppHandle,
    app_id: String,
    image_ref: String,
) -> Result<serde_json::Value> {
    let state = app.state::<AppState>();
    crate::engine::load_attachment_image(&state.home, &app_id, &image_ref)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_list(
    app: tauri::AppHandle,
    app_id: String,
) -> Result<Vec<crate::engine::ChatSummary>> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<crate::engine::ChatSummary>> {
        let state = app.state::<AppState>();
        let session = {
            let engines = engines_lock(&state)?;
            let engine = engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
            engine.snapshot()
        };
        // HTTP runs without holding the engine map lock.
        session.sessions()
    })
    .await
    .map_err(|e| Error::Msg(format!("chat list task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_rename(
    app: tauri::AppHandle,
    app_id: String,
    session_id: String,
    title: String,
) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let state = app.state::<AppState>();
        let session = {
            let engines = engines_lock(&state)?;
            let engine = engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
            engine.snapshot()
        };
        session.rename_session(&session_id, &title)
    })
    .await
    .map_err(|e| Error::Msg(format!("chat rename task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_new(
    app: tauri::AppHandle,
    app_id: String,
) -> Result<crate::engine::ChatInfo> {
    tauri::async_runtime::spawn_blocking(move || -> Result<crate::engine::ChatInfo> {
        let state = app.state::<AppState>();
        let session = {
            let engines = engines_lock(&state)?;
            let engine = engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
            engine.snapshot()
        };
        let id = session.new_session("\u{041d}\u{043e}\u{0432}\u{044b}\u{0439} \u{0447}\u{0430}\u{0442}")?;
        let mut engines = engines_lock(&state)?;
        let engine = engines
            .get_mut(&app_id)
            .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
        engine.select_session(&id)?;
        Ok(engine.info())
    })
    .await
    .map_err(|e| Error::Msg(format!("chat create task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub fn chat_select(
    state: tauri::State<'_, AppState>,
    app_id: String,
    session_id: String,
) -> Result<crate::engine::ChatInfo> {

    let mut engines = engines_lock(&state)?;
    let engine = engines
        .get_mut(&app_id)
        .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
    engine.select_session(&session_id)?;
    Ok(engine.info())
}
#[tauri::command(rename_all = "snake_case")]
pub async fn chat_delete(
    app: tauri::AppHandle,
    app_id: String,
    session_id: String,
) -> Result<crate::engine::ChatInfo> {
    tauri::async_runtime::spawn_blocking(move || -> Result<crate::engine::ChatInfo> {
        let state = app.state::<AppState>();
        let busy_key = format!("{}:{}", app_id, session_id);
        if let Ok(busy) = state.busy.lock() {
            if busy.contains_key(&busy_key) {
                return msg("stop this chat before deleting it");
            }
        }
        let (session, was_current) = {
            let engines = engines_lock(&state)?;
            let engine = engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
            (engine.snapshot(), engine.session_id == session_id)
        };
        session.delete_session(&session_id)?;
        clear_session_grants(&state, &app_id, Some(&session_id));
        clear_pending_for_session(&app, &app_id, &session_id);
        let next = if was_current {
            let sessions = session.sessions()?;
            Some(match sessions.first() {
                Some(first) => first.id.clone(),
                None => session.new_session("\u{041d}\u{043e}\u{0432}\u{044b}\u{0439} \u{0447}\u{0430}\u{0442}")?,
            })
        } else {
            None
        };
        let mut engines = engines_lock(&state)?;
        let engine = engines
            .get_mut(&app_id)
            .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
        if let Some(id) = next {
            engine.select_session(&id)?;
        }
        Ok(engine.info())
    })
    .await
    .map_err(|e| Error::Msg(format!("chat delete task failed: {e}")))?
}
#[tauri::command(rename_all = "snake_case")]
pub async fn chat_history(
    app: tauri::AppHandle,
    app_id: String,
) -> Result<Vec<crate::engine::ChatItem>> {
    tauri::async_runtime::spawn_blocking(move || -> Result<Vec<crate::engine::ChatItem>> {
        let state = app.state::<AppState>();
        let session = {
            let engines = engines_lock(&state)?;
            let engine = engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
            engine.snapshot()
        };
        session.history()
    })
    .await
    .map_err(|e| Error::Msg(format!("chat history task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_compact(app: tauri::AppHandle, app_id: String) -> Result<()> {
    manifest::parse_id(&app_id, "app")?;
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let state = app.state::<AppState>();
        let session = {
            let engines = engines_lock(&state)?;
            engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?
                .snapshot()
        };
        session.compact()
    })
    .await
    .map_err(|e| Error::Msg(format!("chat compact task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_revert(
    app: tauri::AppHandle,
    app_id: String,
    message_id: String,
) -> Result<()> {
    manifest::parse_id(&app_id, "app")?;
    manifest::parse_id(&message_id, "message")?;
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let state = app.state::<AppState>();
        let session = {
            let engines = engines_lock(&state)?;
            engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?
                .snapshot()
        };
        session.revert(&message_id)
    })
    .await
    .map_err(|e| Error::Msg(format!("chat revert task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_reset(app: tauri::AppHandle, app_id: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let state = app.state::<AppState>();
        let session = {
            let engines = engines_lock(&state)?;
            let engine = engines
                .get(&app_id)
                .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
            engine.snapshot()
        };
        let id = session.new_session("chat")?;
        clear_session_grants(&state, &app_id, None);
        clear_pending_for_app(&app, &app_id);
        let mut engines = engines_lock(&state)?;
        let engine = engines
            .get_mut(&app_id)
            .ok_or_else(|| Error::Msg("chat is not open for this app".to_string()))?;
        engine.select_session(&id)?;
        Ok(())
    })
    .await
    .map_err(|e| Error::Msg(format!("chat reset task failed: {e}")))?
}

#[tauri::command(rename_all = "snake_case")]
pub async fn chat_stop(app: tauri::AppHandle, app_id: String) -> Result<()> {
    tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let state = app.state::<AppState>();
        cancel_package_tool(&state.home, &app_id);
        let mut engines = engines_lock(&state)?;
        engines.remove(&app_id);
        drop(engines);
        clear_busy_for_app(&app, &app_id);
        clear_session_grants(&state, &app_id, None);
        clear_pending_for_app(&app, &app_id);
        Ok(())
    })
    .await
    .map_err(|e| Error::Msg(format!("chat stop task failed: {e}")))?
}
