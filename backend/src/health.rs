//! `GET /healthz`: readiness check for the uploads volume and the member list.

use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;

use crate::AppState;

fn probe_writable(dir: &Path) -> std::io::Result<()> {
    // Unique per request, so concurrent probes don't collide.
    let path = dir.join(format!(".healthz-{}", uuid::Uuid::new_v4()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    std::fs::remove_file(&path)
}

pub async fn healthz(State(st): State<Arc<AppState>>) -> (StatusCode, &'static str) {
    if st.members.pubkeys.is_empty() {
        return (StatusCode::SERVICE_UNAVAILABLE, "no members loaded");
    }
    let dir = st.storage.uploads_dir().to_owned();
    // A blocking task runs to completion even if the client hangs up, so the
    // temp file is never left between create and remove.
    let probe = tokio::task::spawn_blocking(move || probe_writable(&dir)).await;
    match probe.map_err(std::io::Error::other).flatten() {
        Ok(()) => (StatusCode::OK, "ok"),
        Err(e) => {
            tracing::warn!("healthz: uploads dir not writable: {e}");
            (StatusCode::SERVICE_UNAVAILABLE, "uploads dir not writable")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::members::Members;
    use crate::storage::Storage;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("healthz-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// State with an empty uploads dir at `root/uploads` and members loaded from `nostr`.
    fn state(root: &Path, nostr: &str) -> Arc<AppState> {
        let nostr_json = root.join("nostr.json");
        let members_json = root.join("members.json");
        std::fs::write(&nostr_json, nostr).unwrap();
        std::fs::write(&members_json, r#"{"members":[]}"#).unwrap();
        Arc::new(AppState {
            members: Members::load(&nostr_json, &members_json),
            admin_pubkey: None,
            storage: Storage::new(root.join("uploads")).unwrap(),
            static_dir: root.join("static"),
            seen_events: Default::default(),
        })
    }

    const ONE_MEMBER: &str = r#"{"names":{"dni":"aa"}}"#;

    #[tokio::test]
    async fn ok_and_leaves_no_files() {
        let root = temp_dir();
        let st = state(&root, ONE_MEMBER);
        assert_eq!(healthz(State(st)).await, (StatusCode::OK, "ok"));
        assert_eq!(std::fs::read_dir(root.join("uploads")).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn unavailable_without_members() {
        // Broken file (load fails) and a valid file without any pubkey.
        for nostr in ["not json", r#"{"names":{}}"#] {
            let root = temp_dir();
            let st = state(&root, nostr);
            assert_eq!(
                healthz(State(st)).await,
                (StatusCode::SERVICE_UNAVAILABLE, "no members loaded")
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn unavailable_when_uploads_dir_is_not_writable() {
        let root = temp_dir();
        let st = state(&root, ONE_MEMBER);
        // Replace the dir with a regular file: unlike chmod, this also fails as root.
        std::fs::remove_dir(root.join("uploads")).unwrap();
        std::fs::write(root.join("uploads"), "").unwrap();
        assert_eq!(
            healthz(State(st)).await,
            (StatusCode::SERVICE_UNAVAILABLE, "uploads dir not writable")
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
