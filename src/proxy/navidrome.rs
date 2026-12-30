//! Navidrome catalog overlay support.
//!
//! When a download completes through a downloader backend (octo-fiesta, the
//! backends marked `navidrome_instance = true`), the file lands in a
//! directory navidrome mounts read-only. Navidrome does not watch the
//! filesystem, so fugue schedules a debounced `startScan` against the
//! navidrome instance(s) — the scan targets: every backend that is NOT a
//! downloader and owns its own credentials (static, with own creds or the
//! env-admin fallback; passthrough fiestas are downloaders, never
//! instances) — using the dedicated admin
//! credentials from the environment (never the backend's own user). Once the
//! scan returns, the navidrome cache is refreshed and dedup re-run so the new
//! twin becomes resolvable immediately instead of waiting for the next
//! periodic refresh tick.

use std::sync::Arc;
use std::time::Duration;

use sqlx::SqlitePool;
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::cache::refresh;
use crate::error::FugueError;
use crate::proxy::backend::{AuthSource, BackendClient};

/// Trailing-edge debounce window: triggers arriving while a scan is pending
/// coalesce into the one already scheduled.
const SCAN_DEBOUNCE_SECS: u64 = 10;

/// One-shot in-flight marker: the holder schedules the scan; every trigger
/// that arrives while it is held is coalesced into it.
#[derive(Clone, Default)]
pub struct ScanScheduler {
    pending: Arc<Mutex<()>>,
    /// Number of triggers that actually scheduled a scan (observable in
    /// tests; also a cheap liveness signal).
    scheduled_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl ScanScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Triggers that actually scheduled a scan (not coalesced ones).
    pub fn scheduled_count(&self) -> usize {
        self.scheduled_count
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Schedule a navidrome scan+refresh after the debounce window, unless one
    /// is already pending. Never blocks the caller: everything runs on a
    /// spawned task.
    pub fn schedule(&self, db: SqlitePool, backends: Vec<BackendClient>) {
        let Ok(guard) = self.pending.clone().try_lock_owned() else {
            debug!("navidrome scan already scheduled; coalescing trigger");
            return;
        };
        self.scheduled_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(SCAN_DEBOUNCE_SECS)).await;
            scan_and_refresh(&db, &backends).await;
            drop(guard);
        });
    }
}

/// Fire `startScan` on every scan target (the navidrome instances:
/// non-downloader static backends — NOT the knob-marked fiestas,
/// which are passthrough downloaders), then refresh each target's cache and
/// re-run dedup so the nav twin enters dedup_members immediately.
async fn scan_and_refresh(db: &SqlitePool, backends: &[BackendClient]) {
    for backend in backends.iter().filter(|b| b.is_scan_target()) {
        let Some((user, password)) = backend.scan_admin.clone() else {
            warn!(
                "navidrome scan skipped for backend {}: no admin credentials",
                backend.name
            );
            continue;
        };
        match backend
            .request_json(
                "startScan",
                &[],
                &AuthSource::Override { username: user, password },
            )
            .await
        {
            Ok(_) => {
                info!("navidrome scan triggered on backend {}", backend.name);
            }
            Err(e) => {
                error!("navidrome startScan failed on backend {}: {}", backend.name, e);
                continue;
            }
        }

        // Give navidrome a moment to finish indexing before the crawl.
        tokio::time::sleep(Duration::from_secs(2)).await;
        match refresh::refresh_backend(db, backend, true).await {
            Ok(_) => debug!("navidrome cache refreshed for backend {}", backend.name),
            Err(e) => {
                error!("navidrome cache refresh failed for {}: {}", backend.name, e);
                continue;
            }
        }
        if let Err(e) = crate::dedup::run_dedup(db).await {
            error!("dedup after navidrome scan failed: {}", e);
        }
        let weights: Vec<(usize, i32)> = backends.iter().map(|b| (b.index, b.weight)).collect();
        if let Err(e) = crate::dedup::resolver::update_scores(db, &weights).await {
            error!("dedup score update after navidrome scan failed: {}", e);
        }
    }
}

/// Look up the nav twin of a namespaced ext- id: the fingerprint its track
/// belongs to, restricted to members on the navidrome instance backends
/// (the scan targets, not the knob-marked downloaders).
/// Conservative: only a single nav candidate is a match — several mean the
/// group is ambiguous, and the caller falls through to the fiesta source.
pub struct NavTwin {
    pub namespaced_id: String,
    pub backend_idx: usize,
    pub duration: Option<i64>,
}

pub async fn find_nav_twin(
    db: &SqlitePool,
    namespaced_id: &str,
    nav_backend_indices: &[usize],
) -> Result<Option<NavTwin>, FugueError> {
    if nav_backend_indices.is_empty() {
        return Ok(None);
    }
    // IN lists can't be bound by sqlx without building placeholders; the nav
    // instance count is tiny (usually 1), so filter in memory instead.
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT dm.namespaced_id, dm.backend_idx FROM dedup_members dm
         JOIN dedup_members src ON src.fingerprint = dm.fingerprint
         WHERE src.namespaced_id = ? AND dm.namespaced_id != src.namespaced_id",
    )
    .bind(namespaced_id)
    .fetch_all(db)
    .await?;
    let mut nav_members: Vec<(String, usize)> = rows
        .into_iter()
        .map(|(id, idx)| (id, idx as usize))
        .filter(|(_, idx)| nav_backend_indices.contains(idx))
        .collect();
    if nav_members.len() != 1 {
        debug!(
            "nav twin lookup for {} found {} nav candidates; refusing to pick",
            namespaced_id,
            nav_members.len()
        );
        return Ok(None);
    }
    let (twin_id, twin_idx) = nav_members.remove(0);
    let row: Option<(Option<i64>,)> =
        sqlx::query_as("SELECT duration FROM tracks WHERE id = ?")
            .bind(&twin_id)
            .fetch_optional(db)
            .await?;
    let duration = row.and_then(|(d,)| d);
    Ok(Some(NavTwin {
        namespaced_id: twin_id,
        backend_idx: twin_idx,
        duration,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A navidrome scan target: NOT a downloader (knob=false), static auth
    /// with dedicated scan admin creds.
    fn nav_client(index: usize, name: &str, url: &str, admin: Option<(&str, &str)>) -> BackendClient {
        BackendClient::new_with_navidrome(
            index,
            name.into(),
            url.into(),
            crate::proxy::backend::AuthMode::Static {
                username: admin.map(|(u, _)| u.into()).unwrap_or_default(),
                password: admin.map(|(_, p)| p.into()).unwrap_or_default(),
            },
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            false,
            admin.map(|(u, p)| (u.into(), p.into())),
        )
    }

    // RED (written before implementation): N triggers inside the debounce
    // window must coalesce to exactly one startScan call.
    #[tokio::test]
    async fn debounce_coalesces_burst_into_one_scan() {
        // Counting mock navidrome: reply ok to every request; count only
        // startScan calls (the post-scan refresh makes other requests).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_server = hits.clone();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.lines().next().unwrap_or("").contains("/rest/startScan") {
                    hits_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let body = r#"{"subsonic-response":{"status":"ok","scanCount":1}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let db = test_db().await;
        let nav = nav_client(0, "nav", &format!("http://{addr}"), Some(("admin", "pw")));

        let scheduler = ScanScheduler::new();
        // A burst of 5 triggers inside the window must coalesce to 1 startScan.
        for _ in 0..5 {
            scheduler.schedule(db.clone(), vec![nav.clone()]);
        }

        // The one scan fires after the window (plus refresh crawl time).
        tokio::time::sleep(Duration::from_secs(SCAN_DEBOUNCE_SECS + 5)).await;
        let seen = hits.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            seen, 1,
            "a burst of triggers must coalesce to exactly one startScan, got {seen}"
        );

        // After the pending scan completed, the scheduler re-arms.
        scheduler.schedule(db.clone(), vec![nav.clone()]);
        tokio::time::sleep(Duration::from_secs(SCAN_DEBOUNCE_SECS + 5)).await;
        let seen_after = hits.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            seen_after, 2,
            "scheduler must re-arm after the pending scan completes, got {seen_after}"
        );
    }

    // Spaced triggers (each after the previous completed) each fire.
    #[tokio::test]
    async fn spaced_triggers_each_fire() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_server = hits.clone();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.lines().next().unwrap_or("").contains("/rest/startScan") {
                    hits_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let body = r#"{"subsonic-response":{"status":"ok"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let db = test_db().await;
        let nav = nav_client(0, "nav", &format!("http://{addr}"), Some(("admin", "pw")));

        let scheduler = ScanScheduler::new();
        for _ in 0..2 {
            scheduler.schedule(db.clone(), vec![nav.clone()]);
            // Past the window AND past the in-scan 2 s settle, so the guard is
            // released and the second trigger schedules its own scan.
            tokio::time::sleep(Duration::from_secs(SCAN_DEBOUNCE_SECS + 4)).await;
        }
        let seen = hits.load(std::sync::atomic::Ordering::SeqCst);
        assert!(seen >= 2, "spaced triggers must each fire, got {seen}");
    }

    /// A downloader (fiesta): knob=true, passthrough auth.
    fn fiesta_client(index: usize, name: &str, url: &str) -> BackendClient {
        BackendClient::new_with_navidrome(
            index,
            name.into(),
            url.into(),
            crate::proxy::backend::AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            true,
            None,
        )
    }

    // RED (written before implementation): startScan must hit the scan
    // TARGETS — the non-downloader backends with their own creds (the
    // navidrome instances) — and NEVER the knob-marked fiestas (they are
    // passthrough downloaders; a startScan against them would 401 loudly).
    #[tokio::test]
    async fn scan_hits_navidrome_target_not_fiesta() {
        // Two mocks: one for the navidrome target, one for the fiesta — each
        // counts the startScans it receives.
        let (nav_url, nav_hits) = mock_startscan_counter();
        let (fiesta_url, fiesta_hits) = mock_startscan_counter();

        let db = test_db().await;
        let nav = nav_client(0, "nav", &nav_url, Some(("admin", "pw")));
        let fiesta = fiesta_client(1, "fiesta-dz", &fiesta_url);

        scan_and_refresh(&db, &[nav, fiesta]).await;

        assert_eq!(
            nav_hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "startScan must fire against the navidrome target"
        );
        assert_eq!(
            fiesta_hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "knob-marked fiestas are downloaders, never scan targets"
        );
    }

    /// Mock that counts only startScan requests it receives.
    fn mock_startscan_counter() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_server = hits.clone();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                if req.lines().next().unwrap_or("").contains("/rest/startScan") {
                    hits_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                let body = r#"{"subsonic-response":{"status":"ok"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), hits)
    }

    async fn test_db() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        pool
    }
}
