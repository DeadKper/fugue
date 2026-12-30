use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use crate::proxy::backend::BackendClient;

/// Health status for a single backend.
#[derive(Debug, Clone)]
pub struct BackendHealth {
    pub available: bool,
    pub latency_ms: u64,
    pub last_checked: Instant,
    pub consecutive_failures: u32,
}

impl Default for BackendHealth {
    fn default() -> Self {
        Self {
            available: true,
            latency_ms: 0,
            last_checked: Instant::now(),
            consecutive_failures: 0,
        }
    }
}

/// Shared health registry for all backends.
#[derive(Clone)]
pub struct HealthRegistry {
    inner: Arc<RwLock<HashMap<usize, BackendHealth>>>,
}

impl HealthRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Get health status for a backend. Returns default (available) if unknown.
    pub fn get(&self, backend_idx: usize) -> BackendHealth {
        self.inner
            .read()
            .unwrap()
            .get(&backend_idx)
            .cloned()
            .unwrap_or_default()
    }

    /// Check if a backend is currently considered available.
    pub fn is_available(&self, backend_idx: usize) -> bool {
        self.get(backend_idx).available
    }

    /// Get latency in ms for a backend.
    pub fn latency_ms(&self, backend_idx: usize) -> u64 {
        self.get(backend_idx).latency_ms
    }

    fn update(&self, backend_idx: usize, health: BackendHealth) {
        self.inner.write().unwrap().insert(backend_idx, health);
    }
}

/// Spawn the background health probe task.
pub fn spawn_health_probe(
    registry: HealthRegistry,
    backends: Vec<BackendClient>,
    interval_secs: u64,
) {
    tokio::spawn(async move {
        let interval = Duration::from_secs(interval_secs);
        loop {
            for backend in &backends {
                let start = Instant::now();
                let result = backend.probe_login().await;
                let elapsed = start.elapsed();

                let mut current = registry.get(backend.index);
                current.last_checked = Instant::now();

                match result {
                    Ok(_) => {
                        current.available = true;
                        current.latency_ms = elapsed.as_millis() as u64;
                        current.consecutive_failures = 0;
                        debug!(
                            "health probe: backend={} ok latency={}ms",
                            backend.name, current.latency_ms
                        );
                    }
                    Err(e) => {
                        current.consecutive_failures += 1;
                        // Mark unavailable after 3 consecutive failures
                        if current.consecutive_failures >= 3 {
                            if current.available {
                                warn!(
                                    "health probe: backend={} marked unavailable after {} failures: {}",
                                    backend.name, current.consecutive_failures, e
                                );
                            }
                            current.available = false;
                        } else {
                            debug!(
                                "health probe: backend={} failure {}/3: {}",
                                backend.name, current.consecutive_failures, e
                            );
                        }
                    }
                }

                registry.update(backend.index, current);
            }

            tokio::time::sleep(interval).await;
        }
    });
}

#[cfg(test)]
mod probe_auth_tests {
    use crate::proxy::backend::{AuthMode, BackendClient};
    use std::sync::{Arc, Mutex as StdMutex};

    /// RED: the health probe on a passthrough backend must sign with the
    /// env admin creds (Override), not empty creds — empty creds 401 three
    /// times and mark the backend unavailable, breaking fallback dedup.
    #[tokio::test]
    async fn passthrough_probe_signs_with_admin_creds_not_empty() {
        let requests = Arc::new(StdMutex::new(Vec::<String>::new()));
        let requests2 = requests.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                if let Some(line) = String::from_utf8_lossy(&buf[..n]).lines().next() {
                    requests2.lock().unwrap().push(line.to_string());
                }
                let body = r#"{"subsonic-response":{"status":"ok"}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let client = BackendClient::new_with_navidrome(
            0,
            "dz".into(),
            format!("http://{addr}"),
            AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            true,
            Some(("admin".into(), "pw".into())),
        );

        let result = client.probe_login().await;
        assert!(result.is_ok(), "probe must succeed with admin creds: {result:?}");
        let line = requests.lock().unwrap().first().cloned().unwrap_or_default();
        assert!(line.contains("u=admin"), "probe request must sign u=admin, got: {line}");
    }
}
