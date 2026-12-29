//! Persistent workspace-keyed LSP client pool.
//! Keeps language servers warm across calls, restarts crashed instances lazily,
//! and shuts down idle instances automatically after their inactivity timeout.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::{sync::Mutex, task::JoinHandle};

use crate::lsp::{client::LspClient, config::ResolvedServer};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PoolKey {
    server_name: String,
    workspace_root: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ActiveServerInfo {
    pub name: String,
    pub workspace_root: PathBuf,
    pub idle_secs: u64,
    pub idle_timeout_ms: Option<u64>,
    pub indexing: bool,
    pub active_progress: Vec<String>,
}

struct PooledClient {
    client: Arc<LspClient>,
    last_used: Instant,
    idle_timeout: Option<Duration>,
}

fn is_idle_expired(last_used: Instant, idle_timeout: Option<Duration>, now: Instant) -> bool {
    idle_timeout.is_some_and(|limit| now.saturating_duration_since(last_used) >= limit)
}

#[derive(Default)]
pub struct LspPool {
    clients: Mutex<HashMap<PoolKey, PooledClient>>,
    warming: Mutex<HashSet<PoolKey>>,
}

impl LspPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return true if a live warm client already exists for `server`.
    pub async fn is_warm(&self, server: &ResolvedServer) -> bool {
        let key = PoolKey {
            server_name: server.def.name.clone(),
            workspace_root: server.workspace_root.clone(),
        };
        let guard = self.clients.lock().await;
        guard
            .get(&key)
            .is_some_and(|entry| !entry.client.is_dead())
    }

    /// Atomically claim a background pre-warm slot for `server`.
    /// Returns `false` if already warm or if another pre-warm task is already in flight.
    pub async fn try_begin_prewarm(&self, server: &ResolvedServer) -> bool {
        let key = PoolKey {
            server_name: server.def.name.clone(),
            workspace_root: server.workspace_root.clone(),
        };
        {
            let guard = self.clients.lock().await;
            if guard.get(&key).is_some_and(|entry| !entry.client.is_dead()) {
                return false;
            }
        }
        let mut warming = self.warming.lock().await;
        warming.insert(key)
    }

    /// Release the background pre-warm slot for `server`.
    pub async fn end_prewarm(&self, server: &ResolvedServer) {
        let key = PoolKey {
            server_name: server.def.name.clone(),
            workspace_root: server.workspace_root.clone(),
        };
        self.warming.lock().await.remove(&key);
    }

    /// Return a live persistent client for `(server, workspace_root)`, starting it if needed.
    pub async fn get_or_start(
        &self,
        server: &ResolvedServer,
        timeout: Duration,
        idle_timeout: Option<Duration>,
    ) -> Result<Arc<LspClient>> {
        self.get_or_start_with_bridge(server, timeout, idle_timeout, None)
            .await
    }

    /// Return a live persistent client for `(server, workspace_root)`, optionally attaching
    /// a companion `ts_bridge` (e.g. `typescript-language-server` for `vue-language-server`).
    pub async fn get_or_start_with_bridge(
        &self,
        server: &ResolvedServer,
        timeout: Duration,
        idle_timeout: Option<Duration>,
        ts_bridge: Option<Arc<LspClient>>,
    ) -> Result<Arc<LspClient>> {
        let key = PoolKey {
            server_name: server.def.name.clone(),
            workspace_root: server.workspace_root.clone(),
        };
        {
            let mut guard = self.clients.lock().await;
            if let Some(entry) = guard.get_mut(&key) {
                if !entry.client.is_dead() {
                    entry.last_used = Instant::now();
                    entry.idle_timeout = idle_timeout;
                    return Ok(Arc::clone(&entry.client));
                }
                guard.remove(&key);
            }
        }

        let started = LspClient::start_with_bridge(server.clone(), timeout, ts_bridge).await?;
        let mut guard = self.clients.lock().await;
        if let Some(entry) = guard.get_mut(&key)
            && !entry.client.is_dead()
        {
            entry.last_used = Instant::now();
            entry.idle_timeout = idle_timeout;
            let keep = Arc::clone(&entry.client);
            drop(guard);
            started.shutdown().await;
            return Ok(keep);
        }
        guard.insert(
            key,
            PooledClient {
                client: Arc::clone(&started),
                last_used: Instant::now(),
                idle_timeout,
            },
        );
        Ok(started)
    }

    /// Return currently live warm clients whose `workspace_root` matches or encloses `canonical_root`.
    /// Never starts or blocks on cold language servers.
    pub async fn warm_clients_for_root(
        &self,
        canonical_root: &Path,
    ) -> Vec<(String, Arc<LspClient>)> {
        let target = crate::path_guard::canonicalize_clean(canonical_root)
            .unwrap_or_else(|_| canonical_root.to_path_buf());
        let mut guard = self.clients.lock().await;
        let now = Instant::now();
        let mut out = Vec::new();
        for (k, entry) in guard.iter_mut() {
            if entry.client.is_dead() {
                continue;
            }
            let ws = crate::path_guard::canonicalize_clean(&k.workspace_root)
                .unwrap_or_else(|_| k.workspace_root.clone());
            if ws == target || target.starts_with(&ws) || ws.starts_with(&target) {
                entry.last_used = now;
                out.push((k.server_name.clone(), Arc::clone(&entry.client)));
            }
        }
        out
    }

    /// List currently warm server instances in the pool.
    pub async fn active_servers(&self) -> Vec<ActiveServerInfo> {
        let snapshot: Vec<(PoolKey, Arc<LspClient>, u64, Option<u64>)> = {
            let mut guard = self.clients.lock().await;
            guard.retain(|_, entry| !entry.client.is_dead());
            let now = Instant::now();
            guard
                .iter()
                .map(|(k, entry)| {
                    (
                        k.clone(),
                        Arc::clone(&entry.client),
                        now.saturating_duration_since(entry.last_used).as_secs(),
                        entry.idle_timeout.map(|d| d.as_millis() as u64),
                    )
                })
                .collect()
        };
        let mut out = Vec::with_capacity(snapshot.len());
        for (k, client, idle_secs, idle_timeout_ms) in snapshot {
            let active_progress = client.active_progress_tokens().await;
            out.push(ActiveServerInfo {
                name: k.server_name,
                workspace_root: k.workspace_root,
                idle_secs,
                idle_timeout_ms,
                indexing: !active_progress.is_empty(),
                active_progress,
            });
        }
        out
    }

    /// Shut down warm servers associated with `root` so the next request restarts them cleanly
    /// (useful after branch switches, dependency installs, or TypeScript/Volar drift).
    pub async fn reload_root(&self, root: &std::path::Path) -> usize {
        let target =
            crate::path_guard::canonicalize_clean(root).unwrap_or_else(|_| root.to_path_buf());
        let clients: Vec<Arc<LspClient>> = {
            let mut guard = self.clients.lock().await;
            let keys: Vec<PoolKey> = guard
                .keys()
                .filter(|k| {
                    let ws = crate::path_guard::canonicalize_clean(&k.workspace_root)
                        .unwrap_or_else(|_| k.workspace_root.clone());
                    ws == target || ws.starts_with(&target) || target.starts_with(&ws)
                })
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| guard.remove(&k).map(|entry| entry.client))
                .collect()
        };
        let count = clients.len();
        futures::future::join_all(clients.into_iter().map(|client| async move {
            client.shutdown().await;
        }))
        .await;
        count
    }

    /// Shut down dead or idle-expired language servers without holding the pool lock across I/O.
    pub async fn reap_idle(&self) -> usize {
        self.reap_idle_at(Instant::now()).await
    }

    async fn reap_idle_at(&self, now: Instant) -> usize {
        let expired: Vec<Arc<LspClient>> = {
            let mut guard = self.clients.lock().await;
            let keys: Vec<PoolKey> = guard
                .iter()
                .filter_map(|(k, entry)| {
                    (entry.client.is_dead() || is_idle_expired(entry.last_used, entry.idle_timeout, now))
                        .then_some(k.clone())
                })
                .collect();
            keys.into_iter()
                .filter_map(|k| guard.remove(&k).map(|entry| entry.client))
                .collect()
        };
        let count = expired.len();
        futures::future::join_all(expired.into_iter().map(|client| async move {
            client.shutdown().await;
        }))
        .await;
        count
    }

    /// Spawn a background task that periodically reaps idle language servers.
    pub fn spawn_idle_reaper(self: &Arc<Self>, interval: Duration) -> JoinHandle<()> {
        let pool = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                pool.reap_idle().await;
            }
        })
    }

    /// Close any open document matching `abs_path` across all live pooled servers.
    pub async fn close_path_for_all(&self, abs_path: &Path) {
        let clients: Vec<Arc<LspClient>> = {
            let guard = self.clients.lock().await;
            guard
                .values()
                .filter(|entry| !entry.client.is_dead())
                .map(|entry| Arc::clone(&entry.client))
                .collect()
        };
        for client in clients {
            client.close_path(abs_path).await;
        }
    }

    /// Gracefully shut down all persistent language servers.
    pub async fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = {
            let mut guard = self.clients.lock().await;
            guard.drain().map(|(_, entry)| entry.client).collect()
        };
        futures::future::join_all(clients.into_iter().map(|client| async move {
            client.shutdown().await;
        }))
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_expiration_handles_active_expired_and_disabled_timeouts() {
        let start = Instant::now();
        let fifteen_mins = Duration::from_secs(15 * 60);
        assert!(!is_idle_expired(
            start,
            Some(fifteen_mins),
            start + Duration::from_secs(60)
        ));
        assert!(is_idle_expired(
            start,
            Some(fifteen_mins),
            start + fifteen_mins
        ));
        assert!(!is_idle_expired(
            start,
            None,
            start + Duration::from_secs(24 * 60 * 60)
        ));
    }
}
