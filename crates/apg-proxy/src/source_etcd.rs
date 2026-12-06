//! The `etcd` config source: a snapshot of `<prefix>resources/`, then a watch
//! from the revision after it.
//!
//! Every change goes through the same [`Applier`] the control-plane source
//! uses: into memory, into the local cache with its position, then into the
//! live snapshot. A node that restarts serves its cached configuration at
//! once, and resumes the watch from where it stopped; while etcd cannot be
//! reached it keeps serving what it has (spec ARC-4, CFG-12).
//!
//! The position is the etcd revision. When etcd has compacted it away, or the
//! node is pointed at another cluster or prefix, the node takes a new snapshot
//! (spec CFG-8, CFG-10).

use std::sync::Arc;
use std::time::{Duration, Instant};

use etcd_client::{Client, EventType, GetOptions, LeaseKeepAliveStream, LeaseKeeper, PutOptions, WatchOptions};
use serde_json::Value;

use crate::applier::{Applier, ParsedSnapshot};
use crate::etcd::{EtcdSettings, cluster_identity, event, prefix_end};
use crate::gateway::Gateway;
use crate::metrics;

const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How often the watch is asked to prove it is alive.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);
/// A watch that has said nothing for this long is taken for dead and reopened.
const SILENT_FOR: Duration = Duration::from_secs(20);
/// Keys read per request while taking a snapshot.
const PAGE: i64 = 500;
/// Seconds a node's status key outlives its last heartbeat.
pub const NODE_TTL_SECS: i64 = 15;

pub struct EtcdSource {
    pub settings: EtcdSettings,
    pub applier: Arc<Applier>,
    pub gateway: Arc<Gateway>,
    pub node_id: String,
    pub region: Option<String>,
}

/// Why a watch session ended without an error.
enum Ended {
    /// The node took a new snapshot; watch again from its revision.
    Resynced,
}

impl EtcdSource {
    /// Runs until the process exits. On any failure the node keeps serving
    /// what it has, and tries again with a growing delay.
    pub async fn run(self: Arc<Self>) {
        tracing::info!(endpoints = ?self.settings.endpoints, prefix = %self.settings.prefix, "config source: etcd");
        let mut backoff = Duration::from_millis(250);
        loop {
            let started = Instant::now();
            match self.session().await {
                Ok(Ended::Resynced) => continue,
                Err(e) => {
                    // A session that ran for a while was healthy; start the backoff over.
                    if started.elapsed() > MAX_BACKOFF {
                        backoff = Duration::from_millis(250);
                    }
                    metrics::CHANGELOG_ERRORS.with_label_values(&["poll_error"]).inc();
                    tracing::warn!(error = %e, retry_in_ms = backoff.as_millis() as u64, "etcd unreachable or the watch failed; still serving the last configuration");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
        }
    }

    /// Reads everything under the resources prefix at one revision, in pages.
    pub async fn snapshot(&self, client: &mut Client, reason: &'static str) -> anyhow::Result<()> {
        let prefix = self.settings.resources_prefix();
        let end = prefix_end(&prefix);
        let mut from: Vec<u8> = prefix.clone().into_bytes();
        let mut revision = 0i64;
        let mut cluster = 0u64;
        let mut events = Vec::new();
        loop {
            let mut options = GetOptions::new().with_range(end.clone()).with_limit(PAGE);
            if revision > 0 {
                // Every page at the revision of the first, so the snapshot is one point in time.
                options = options.with_revision(revision);
            }
            let page = client.get(from.clone(), Some(options)).await?;
            let header = page.header().ok_or_else(|| anyhow::anyhow!("etcd answered without a header"))?;
            if revision == 0 {
                revision = header.revision();
                cluster = header.cluster_id();
            }
            for kv in page.kvs() {
                events.push(event(&prefix, kv.key(), Some(kv.value()), kv.mod_revision()));
            }
            match page.kvs().last() {
                Some(last) if page.more() => {
                    from = last.key().to_vec();
                    from.push(0);
                }
                _ => break,
            }
        }
        let snapshot = ParsedSnapshot { cluster_id: cluster_identity(cluster, &self.settings.prefix), seq: revision.max(0) as u64, events };
        self.applier.replace(snapshot, reason)
    }

    /// One connection: catch up, then follow the watch until it fails.
    async fn session(&self) -> anyhow::Result<Ended> {
        let mut client = self.settings.connect().await?;
        let ours = self.applier.cluster_id();
        // The cluster's identity, from any answer: a status call is the cheapest.
        let status = client.status().await?;
        let theirs = cluster_identity(status.header().map_or(0, |h| h.cluster_id()), &self.settings.prefix);
        match ours.as_deref() {
            None => self.snapshot(&mut client, "empty_cache").await?,
            Some(id) if id != theirs => {
                tracing::warn!(ours = id, %theirs, "etcd is a different cluster or prefix than the cache came from; resyncing");
                self.snapshot(&mut client, "cluster_changed").await?;
            }
            Some(_) => {}
        }
        // What the node holds is etcd's state at some revision; the watch brings it forward.
        self.gateway.health.mark_alive();
        self.gateway.health.mark_converged();

        let prefix = self.settings.resources_prefix();
        let start = self.applier.seq() as i64 + 1;
        let options = WatchOptions::new().with_prefix().with_start_revision(start).with_progress_notify();
        let (mut watcher, mut stream) = client.watch(prefix.clone(), Some(options)).await?.split();
        let mut tick = tokio::time::interval(PROGRESS_EVERY);
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                message = stream.message() => {
                    let Some(response) = message? else { anyhow::bail!("etcd closed the watch") };
                    heard = Instant::now();
                    if response.canceled() {
                        if response.compact_revision() > 0 {
                            // The position is gone: what changed since cannot be replayed.
                            tracing::warn!(position = start - 1, compacted_to = response.compact_revision(), "etcd compacted past this node's position; resyncing");
                            self.snapshot(&mut client, "position_gone").await?;
                            return Ok(Ended::Resynced);
                        }
                        anyhow::bail!("etcd cancelled the watch: {}", response.cancel_reason());
                    }
                    if let Some(header) = response.header()
                        && cluster_identity(header.cluster_id(), &self.settings.prefix) != theirs
                    {
                        self.snapshot(&mut client, "cluster_changed").await?;
                        return Ok(Ended::Resynced);
                    }
                    let rows: Vec<(u64, Value)> = response
                        .events()
                        .iter()
                        .filter_map(|e| {
                            let kv = e.kv()?;
                            let value = matches!(e.event_type(), EventType::Put).then(|| kv.value());
                            Some((kv.mod_revision().max(0) as u64, event(&prefix, kv.key(), value, kv.mod_revision())))
                        })
                        .collect();
                    self.applier.apply_batch(&rows)?;
                    self.gateway.health.mark_alive();
                }
                _ = tick.tick() => {
                    if heard.elapsed() > SILENT_FOR {
                        anyhow::bail!("the etcd watch has been silent for {}s", heard.elapsed().as_secs());
                    }
                    watcher.request_progress().await?;
                }
            }
        }
    }

    /// Keeps `<prefix>nodes/<node_id>` current under a short lease, so other
    /// nodes (certificate issuance) and operators know who is live and what
    /// it has applied. Written again when the configuration changes.
    pub async fn heartbeat(self: Arc<Self>) {
        let started = crate::source_api::chrono_now();
        let key = format!("{}{}", self.settings.nodes_prefix(), self.node_id);
        // The client, the lease the status key lives under, and the stream that keeps the lease alive.
        let mut held: Option<(Client, i64, LeaseKeeper, LeaseKeepAliveStream)> = None;
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                // Configuration changes reach the others quickly (certificate issuance waits
                // on them); a burst of changes is written once.
                _ = self.gateway.changed.notified() => tokio::time::sleep(Duration::from_millis(100)).await,
            }
            let r = self.gateway.health.readiness();
            let snap = self.gateway.snapshot();
            let status = serde_json::json!({
                "node_id": self.node_id,
                "version": env!("CARGO_PKG_VERSION"),
                "applied_seq": self.gateway.applied_seq(),
                "converged": r.ready,
                "stale": r.stale,
                "region": self.region,
                "started_at": started,
                "counts": { "routes": snap.route_count(), "services": snap.service_count(), "shard_maps": snap.shards.len() },
            });
            let outcome: anyhow::Result<()> = async {
                if let Some((_, _, keeper, answers)) = held.as_mut() {
                    keeper.keep_alive().await?;
                    // Expired while this node could not reach etcd: start over with a new lease.
                    if answers.message().await?.is_none_or(|a| a.ttl() <= 0) {
                        held = None;
                    }
                }
                if held.is_none() {
                    let mut client = self.settings.connect().await?;
                    let id = client.lease_grant(NODE_TTL_SECS, None).await?.id();
                    let (keeper, answers) = client.lease_keep_alive(id).await?;
                    held = Some((client, id, keeper, answers));
                }
                let (client, id, _, _) = held.as_mut().expect("set above");
                client.put(key.clone(), status.to_string(), Some(PutOptions::new().with_lease(*id))).await?;
                Ok(())
            }
            .await;
            if let Err(e) = outcome {
                tracing::debug!(error = %e, "node status could not be written to etcd");
                held = None;
            }
        }
    }
}

/// What each live node last reported applying: node id to etcd revision.
pub async fn applied_by_node(client: &mut Client, settings: &EtcdSettings) -> anyhow::Result<Vec<(String, u64)>> {
    let prefix = settings.nodes_prefix();
    let found = client.get(prefix.clone(), Some(GetOptions::new().with_prefix())).await?;
    Ok(found
        .kvs()
        .iter()
        .filter_map(|kv| {
            let node = String::from_utf8_lossy(kv.key()).strip_prefix(&prefix)?.to_string();
            let status: Value = serde_json::from_slice(kv.value()).ok()?;
            Some((node, status.get("applied_seq")?.as_u64()?))
        })
        .collect())
}

/// Tests against a real etcd. They run when `ETCD_ENDPOINT` names one (for
/// example `http://127.0.0.1:2379`) and pass trivially otherwise. Each test
/// works under a prefix of its own.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::etcd::resource_value;
    use crate::tls::TlsStore;
    use serde_json::json;
    use tempfile::TempDir;

    pub fn endpoint() -> Option<String> {
        std::env::var("ETCD_ENDPOINT").ok().filter(|e| !e.is_empty())
    }

    pub fn settings(endpoint: &str, test: &str) -> EtcdSettings {
        EtcdSettings { endpoints: vec![endpoint.to_string()], prefix: format!("/apg-test/{test}-{}/", uuid::Uuid::now_v7()), ca_file: None, client_identity: None, user: None }
    }

    fn source(dir: &TempDir, settings: EtcdSettings) -> Arc<EtcdSource> {
        let gateway = Gateway::new("n1".into(), "etcd", 30);
        let applier = Arc::new(Applier::open(dir.path().to_str().unwrap(), gateway.clone(), Arc::new(TlsStore::new(None).unwrap())).unwrap());
        Arc::new(EtcdSource { settings, applier, gateway, node_id: "n1".into(), region: None })
    }

    pub async fn put(client: &mut Client, s: &EtcdSettings, kind: &str, id: &str, ws: Option<&str>, data: Value) -> i64 {
        client.put(s.resource_key(kind, id), resource_value(ws, &data), None).await.unwrap().header().unwrap().revision()
    }

    pub async fn seed(client: &mut Client, s: &EtcdSettings) {
        put(client, s, "workspace", "w", None, json!({ "name": "default", "slug": "default", "system": true })).await;
        put(client, s, "service", "s", Some("w"), json!({ "name": "s", "backends": [{ "target": "a:1" }] })).await;
        put(client, s, "route", "r1", Some("w"), json!({ "name": "r1", "service": "s", "paths": ["/r1"] })).await;
    }

    async fn until(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    #[tokio::test]
    async fn snapshot_then_watch_then_a_warm_restart_resumes_where_it_stopped() {
        let Some(endpoint) = endpoint() else { return };
        let s = settings(&endpoint, "watch");
        let mut client = s.connect().await.unwrap();
        seed(&mut client, &s).await;
        // Something outside the resources prefix is not configuration.
        client.put(format!("{}nodes/someone", s.prefix), "{}", None).await.unwrap();

        let dir = TempDir::new().unwrap();
        let src = source(&dir, s.clone());
        let running = tokio::spawn(src.clone().run());
        until("the snapshot", || src.gateway.snapshot().route_count() == 1).await;
        assert!(src.gateway.health.readiness().ready);

        put(&mut client, &s, "route", "r2", Some("w"), json!({ "name": "r2", "service": "s", "paths": ["/r2"] })).await;
        until("a watched upsert", || src.gateway.snapshot().route_count() == 2).await;
        let at = client.delete(s.resource_key("route", "r1"), None).await.unwrap().header().unwrap().revision();
        until("a watched delete", || src.gateway.snapshot().route_count() == 1).await;
        until("the position", || src.applier.seq() == at as u64).await;
        running.abort();
        drop(src);

        // Changes made while the node was down arrive after the restart, and
        // the cached configuration serves before etcd is even asked.
        put(&mut client, &s, "route", "r3", Some("w"), json!({ "name": "r3", "service": "s", "paths": ["/r3"] })).await;
        let src = source(&dir, s.clone());
        assert_eq!(src.gateway.snapshot().route_count(), 1, "served from the cache at once");
        assert!(src.gateway.health.readiness().ready);
        let running = tokio::spawn(src.clone().run());
        until("the change made while down", || src.gateway.snapshot().route_count() == 2).await;
        running.abort();
    }

    #[tokio::test]
    async fn a_compacted_position_or_another_prefix_means_a_new_snapshot() {
        let Some(endpoint) = endpoint() else { return };
        let s = settings(&endpoint, "compact");
        let mut client = s.connect().await.unwrap();
        seed(&mut client, &s).await;
        let dir = TempDir::new().unwrap();
        {
            let src = source(&dir, s.clone());
            let mut c = s.connect().await.unwrap();
            src.snapshot(&mut c, "empty_cache").await.unwrap();
            assert_eq!(src.gateway.snapshot().route_count(), 1);
        }
        // While the node is down: a route goes, another comes, and the history is compacted away.
        client.delete(s.resource_key("route", "r1"), None).await.unwrap();
        let rev = put(&mut client, &s, "route", "r9", Some("w"), json!({ "name": "r9", "service": "s", "paths": ["/r9"] })).await;
        client.compact(rev, None).await.unwrap();

        let src = source(&dir, s.clone());
        let running = tokio::spawn(src.clone().run());
        until("the resync", || src.applier.seq() >= rev as u64).await;
        let snap = src.gateway.snapshot();
        assert_eq!(snap.route_count(), 1);
        assert!(snap.match_request(&apg_core::snapshot::Request { host: "h", path: "/r9", method: "GET", query: "", header: &|_| None }).is_some());
        running.abort();
        drop(src);

        // The same cache pointed at another prefix is not trusted.
        let other = settings(&endpoint, "other");
        let src = source(&dir, other);
        let running = tokio::spawn(src.clone().run());
        until("the snapshot of the other prefix", || src.gateway.snapshot().route_count() == 0 && src.applier.cluster_id().is_some_and(|c| c.contains("/apg-test/other-"))).await;
        running.abort();
    }

    // The acceptance figure of the feature: a change of primary written to
    // etcd is in the live snapshot well within 50 ms.
    #[tokio::test]
    async fn a_shard_map_change_is_live_within_50_ms() {
        let Some(endpoint) = endpoint() else { return };
        let s = settings(&endpoint, "converge");
        let mut client = s.connect().await.unwrap();
        seed(&mut client, &s).await;
        let map = |primary: &str, epoch: u64| json!({ "name": "users", "shards": [{ "id": "s0", "range": [0, "0xffffffffffffffff"], "epoch": epoch, "primary": primary }] });
        put(&mut client, &s, "shard_map", "users", Some("w"), map("10.0.0.1:7000", 1)).await;
        let dir = TempDir::new().unwrap();
        let src = source(&dir, s.clone());
        let running = tokio::spawn(src.clone().run());
        until("the map", || src.gateway.snapshot().shards.find("w", "users").is_some()).await;

        let mut took = Vec::new();
        for epoch in 2..22u64 {
            let primary = format!("10.0.0.{epoch}:7000");
            let written = Instant::now();
            put(&mut client, &s, "shard_map", "users", Some("w"), map(&primary, epoch)).await;
            let check = || src.gateway.snapshot().shards.find("w", "users").is_some_and(|m| m.shards[0].epoch == epoch);
            until("the new primary", check).await;
            took.push(written.elapsed());
        }
        running.abort();
        // The median, measured from before the write: one slow write on a
        // loaded test machine says nothing about the node.
        took.sort();
        let median = took[took.len() / 2];
        eprintln!("shard map convergence: median {median:?}, slowest {:?}", took.last().unwrap());
        assert!(median < Duration::from_millis(50), "median convergence {median:?}");
    }

    #[tokio::test]
    async fn heartbeats_publish_what_each_node_applied() {
        let Some(endpoint) = endpoint() else { return };
        let s = settings(&endpoint, "heartbeat");
        let mut client = s.connect().await.unwrap();
        seed(&mut client, &s).await;
        let dir = TempDir::new().unwrap();
        let src = source(&dir, s.clone());
        let running = tokio::spawn(src.clone().run());
        let beating = tokio::spawn(src.clone().heartbeat());
        until("the snapshot", || src.applier.seq() > 0).await;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let applied = applied_by_node(&mut client, &s).await.unwrap();
            if applied.iter().any(|(n, seq)| n == "n1" && *seq == src.applier.seq()) {
                break;
            }
            assert!(Instant::now() < deadline, "no heartbeat: {applied:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        running.abort();
        beating.abort();
    }
}
