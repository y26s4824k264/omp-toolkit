//! Persistent workspace-keyed LSP client pool.
//! Keeps language servers warm across calls, restarts crashed instances lazily,
//! and shuts down idle instances automatically after their inactivity timeout.

use std::{
    collections::HashMap,
    path::PathBuf,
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
}

impl LspPool {
    pub fn new() -> Self {
        Self::default()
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

    /// List currently warm server instances in the pool.
    pub async fn active_servers(&self) -> Vec<ActiveServerInfo> {
        let mut guard = self.clients.lock().await;
        guard.retain(|_, entry| !entry.client.is_dead());
        let now = Instant::now();
        guard
            .iter()
            .map(|(k, entry)| ActiveServerInfo {
                name: k.server_name.clone(),
                workspace_root: k.workspace_root.clone(),
                idle_secs: now.saturating_duration_since(entry.last_used).as_secs(),
                idle_timeout_ms: entry.idle_timeout.map(|d| d.as_millis() as u64),
            })
            .collect()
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
        for client in expired {
            client.shutdown().await;
        }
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

    /// Gracefully shut down all persistent language servers.
    pub async fn shutdown_all(&self) {
        let clients: Vec<Arc<LspClient>> = {
            let mut guard = self.clients.lock().await;
            guard.drain().map(|(_, entry)| entry.client).collect()
        };
        for client in clients {
            client.shutdown().await;
        }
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
