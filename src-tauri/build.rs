use std::{fs, path::Path};

fn main() {
    let lock = Path::new("../tools/engine.lock.json");
    println!("cargo:rerun-if-changed={}", lock.display());
    let raw = fs::read_to_string(lock)
        .expect("read tools/engine.lock.json; run tools/vendor.ps1 before building");
    let lock: serde_json::Value = serde_json::from_str(&raw).expect("parse tools/engine.lock.json");
    let hash = lock["opencode_exe_sha256"]
        .as_str()
        .expect("opencode_exe_sha256 in tools/engine.lock.json")
        .to_ascii_lowercase();
    assert!(
        hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()),
        "invalid opencode_exe_sha256 in tools/engine.lock.json"
    );
    println!("cargo:rustc-env=OPENCODE_EXE_SHA256={hash}");
    tauri_build::build()
}
