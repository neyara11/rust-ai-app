use crate::engine::Engine;
use crate::registry;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

pub struct AppState {
    pub home: PathBuf,
    pub engines: Mutex<HashMap<String, Engine>>,
    /// Working chats, keyed by `app_id:session_id`, mapped to the wall-clock
    /// start of the turn (epoch ms). Keeping the start on the backend makes the
    /// elapsed counter survive chat/app switches and history reloads.
    pub busy: Mutex<HashMap<String, u64>>,
    /// Apps whose engine is currently starting, so two `chat_open` calls do
    /// not spawn two sidecars for the same app.
    pub starting: Mutex<std::collections::HashSet<String>>,
    /// Permission requests waiting for the operator, keyed by request id.
    pub pending_permissions: Mutex<HashMap<String, crate::permissions::PendingPermission>>,
    /// Grants that live only for the current chat session.
    pub session_grants: Mutex<HashMap<String, crate::permissions::SessionGrant>>,
    /// Apps whose engine must be restarted after the current turn finishes
    /// (for example after enabling memory tools).
    pub pending_restart: Mutex<std::collections::HashSet<String>>,
}

impl AppState {
    pub fn new() -> Self {
        let home = registry::home();
        let _ = std::fs::create_dir_all(&home);
        Self {
            home,
            engines: Mutex::new(HashMap::new()),
            busy: Mutex::new(HashMap::new()),
            starting: Mutex::new(std::collections::HashSet::new()),
            pending_permissions: Mutex::new(HashMap::new()),
            session_grants: Mutex::new(HashMap::new()),
            pending_restart: Mutex::new(std::collections::HashSet::new()),
        }
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}
