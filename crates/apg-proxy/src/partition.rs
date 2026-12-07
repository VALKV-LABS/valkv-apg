//! Shard-aware routing (`load_balancing.strategy: partition`).
//!
//! A request's partition key, taken from its path, query, headers (gRPC
//! metadata included) or JSON body, is hashed into a shard map; the request
//! goes to the shard's primary, never to a replica unless it is a read and the
//! service allows replica reads. The shard id and its epoch go upstream in
//! headers the client cannot set, so a backend can refuse a request routed
//! with an outdated map. When a backend does (a stale-epoch or not-primary
//! answer), or the primary cannot be reached, the node waits briefly for the
//! shard map to change and sends the request to the new primary.
//!
//! The pieces here decide; [`crate::proxy`] does the I/O.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use apg_core::model::{Failover, Partitioning};
use apg_core::shards::{CompiledShard, CompiledShardMap};
use apg_core::snapshot::{ServiceEntry, Snapshot};
use serde_json::Value;

use crate::gateway::Gateway;

/// Largest JSON body the node reads to find a partition key. The proxy
/// engine keeps this much of a request body to send it again.
pub const JSON_BODY_LIMIT: usize = 64 * 1024;

/// A refusal: status, error code, message.
pub type Refusal = (u16, &'static str, &'static str);

pub const KEY_REQUIRED: Refusal = (400, "PARTITION_KEY_REQUIRED", "the request carries no partition key");
pub const MAP_NOT_FOUND: Refusal = (404, "SHARD_MAP_NOT_FOUND", "no shard map has the name this request gives");
pub const NO_SHARD: Refusal = (503, "NO_SHARD", "no shard serves this partition key");
pub const BODY_TOO_LARGE: Refusal = (413, "PAYLOAD_TOO_LARGE", "the request body is too large to find its partition key in");
pub const BODY_NOT_JSON: Refusal = (400, "PARTITION_KEY_REQUIRED", "the request body is not JSON, so it carries no partition key");

/// Where a request was sent: enough to find the same shard again in a newer
/// shard map, and to tell whether that map moved it.
#[derive(Debug, Clone, PartialEq)]
pub struct Routed {
    /// The shard map, by id or name, as the service or the request named it.
    pub map: String,
    /// The partition key.
    pub key: String,
    pub shard: String,
    pub epoch: u64,
    pub primary: String,
    /// A read the service lets replicas serve.
    pub replica_read: bool,
    /// Failovers made so far.
    pub failovers: u32,
}

/// A read, in the sense of `read_preference`: a method that changes nothing.
pub fn is_read(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "OPTIONS")
}

/// The partition settings of a service, when it routes by partition.
pub fn settings(service: &ServiceEntry) -> Option<&Partitioning> {
    service.spec.load_balancing.partition.as_ref().filter(|_| service.spec.load_balancing.strategy == "partition")
}

/// The shard map a request uses: the service's, or the one its namespace names.
pub fn find_map<'a>(snapshot: &'a Snapshot, service: &ServiceEntry, reference: &str) -> Option<&'a Arc<CompiledShardMap>> {
    snapshot.shards.find(&service.workspace_id, reference)
}

/// Finds the shard for `key` in the map named `reference`.
pub fn locate(snapshot: &Snapshot, service: &ServiceEntry, reference: &str, key: &str, from_namespace: bool) -> Result<CompiledShard, Refusal> {
    let Some(map) = find_map(snapshot, service, reference) else {
        // A namespace the client named that has no map is the client's mistake;
        // a configured map that is missing is the gateway's.
        return Err(if from_namespace { MAP_NOT_FOUND } else { NO_SHARD });
    };
    map.shard_for(key).cloned().ok_or(NO_SHARD)
}

/// A field of a JSON body: a JSON pointer (`/order/customer_id`) or a
/// top-level name, or a dotted path (`order.customer_id`). Strings are taken
/// as they are, numbers and booleans as written; anything else is no key.
pub fn json_field(body: &[u8], field: &str) -> Result<Option<String>, Refusal> {
    let doc: Value = serde_json::from_slice(body).map_err(|_| BODY_NOT_JSON)?;
    let found = if field.starts_with('/') { doc.pointer(field) } else { field.split('.').try_fold(&doc, |v, part| v.get(part)) };
    Ok(match found {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(v @ (Value::Number(_) | Value::Bool(_))) => Some(v.to_string()),
        _ => None,
    })
}

/// The `n`-th segment (from 1) of a path, percent-decoded: `path_segment:2`
/// of `/tables/users/rows/7` is `users`, and of `/tables/a%20b%2Fc` is `a b/c`.
///
/// A key is data, so it is taken as the backend will read it: the request
/// path keeps escapes of reserved characters (an encoded `/` must not split a
/// segment), and a key hashed in its escaped form would land on another shard
/// than the one the backend computes. A segment whose escapes do not decode to
/// UTF-8 is taken as it is.
pub fn path_segment(path: &str, n: usize) -> Option<Cow<'_, str>> {
    let raw = path.split('/').filter(|s| !s.is_empty()).nth(n.checked_sub(1)?)?;
    Some(percent_decode(raw))
}

fn percent_decode(s: &str) -> Cow<'_, str> {
    if !s.contains('%') {
        return Cow::Borrowed(s);
    }
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1).copied().and_then(hex), bytes.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(h), Some(l)) => {
                out.push(h << 4 | l);
                i += 3;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_or(Cow::Borrowed(s), Cow::Owned)
}

/// Whether a response says the request reached a node that is not, or no
/// longer, the shard's primary: one of the failover statuses, or for gRPC a
/// trailers-only answer with one of the failover `grpc-status` codes.
/// `Some(epoch)` when it does, with the epoch the backend named if it named one.
pub fn stale(failover: &Failover, status: u16, header: &dyn Fn(&str) -> Option<String>) -> Option<Option<u64>> {
    let grpc = || header("grpc-status").and_then(|v| v.trim().parse::<u32>().ok()).is_some_and(|code| failover.grpc_statuses.contains(&code));
    if !(failover.statuses.contains(&status) || (status == 200 && grpc())) {
        return None;
    }
    match &failover.header {
        None => Some(None),
        Some(name) => header(name).map(|v| v.trim().parse::<u64>().ok()),
    }
}

/// Whether the current map moved the request's shard: a new epoch or a new
/// primary. `at_least` is the epoch the backend said it is at, if it said.
pub fn moved(routed: &Routed, now: Option<&CompiledShard>, at_least: Option<u64>) -> bool {
    let Some(now) = now else { return false };
    let changed = now.epoch != routed.epoch || now.primary != routed.primary || now.id != routed.shard;
    changed && at_least.is_none_or(|e| now.epoch >= e)
}

/// Waits until the live shard map moves the request's shard, or until
/// `budget` runs out. Returns whether it moved.
pub async fn wait_for_move(gateway: &Gateway, service: &ServiceEntry, routed: &Routed, at_least: Option<u64>, budget: Duration) -> bool {
    let deadline = tokio::time::Instant::from_std(Instant::now() + budget);
    loop {
        // Registered before looking, so a change between the look and the wait is not missed.
        let notified = gateway.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let snapshot = gateway.snapshot();
        let now = find_map(&snapshot, service, &routed.map).and_then(|m| m.shard_for(&routed.key));
        if moved(routed, now, at_least) {
            return true;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return false;
        }
    }
}

/// How long a failover may wait: the service's limit, within what is left of the route's deadline.
pub fn wait_budget(failover: &Failover, deadline: Option<Instant>) -> Duration {
    let limit = Duration::from_millis(failover.wait_ms);
    deadline.map_or(limit, |d| limit.min(d.saturating_duration_since(Instant::now())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use apg_core::model::ChangeEvent;
    use apg_core::resources::Resources;
    use serde_json::json;

    fn resources(primary: &str, epoch: u64) -> Resources {
        let mut r = Resources::new();
        r.apply(&ChangeEvent::upsert("workspace", "w", None, json!({ "name": "default", "slug": "default", "system": true })));
        r.apply(&ChangeEvent::upsert(
            "service",
            "s",
            Some("w".into()),
            json!({ "name": "db", "backends": [], "load_balancing": { "strategy": "partition", "partition": { "shard_map": "users", "key": "header:x-partition-key" } } }),
        ));
        let map = json!({ "name": "users", "shards": [
            { "id": "low", "range": [0, "0x7fffffffffffffff"], "epoch": epoch, "primary": primary, "replicas": [{ "target": "r1:7000", "readable": true }] },
            { "id": "high", "range": ["0x8000000000000000", "0xffffffffffffffff"], "epoch": 1, "primary": "h:7000" },
        ] });
        r.apply(&ChangeEvent { revision: Some(epoch), ..ChangeEvent::upsert("shard_map", "m-users", Some("w".into()), map) });
        r
    }

    fn low_key() -> String {
        (0..).map(|i| format!("k{i}")).find(|k| xxhash_rust_free_hash(k) <= u64::MAX / 2).unwrap()
    }

    // The same function the shard map uses, through its public face.
    fn xxhash_rust_free_hash(k: &str) -> u64 {
        apg_core::shards::KeyHash::Xxh3.of(k).unwrap()
    }

    #[test]
    fn settings_apply_only_to_partition_services() {
        let snap = Snapshot::build(&resources("p:7000", 1));
        let svc = snap.service("s").unwrap();
        let p = settings(svc).unwrap();
        assert_eq!((p.key.as_str(), p.read_preference.as_str(), p.headers.shard.as_deref(), p.headers.epoch.as_deref()), ("header:x-partition-key", "primary", Some("x-shard-id"), Some("x-expected-epoch")));
        assert_eq!((p.failover.statuses.as_slice(), p.failover.attempts, p.failover.wait_ms), (&[412u16, 503][..], 2, 250));
        let mut other = (**svc).clone();
        other.spec.load_balancing.strategy = "round_robin".into();
        assert!(settings(&other).is_none());
    }

    #[test]
    fn a_key_is_located_by_map_id_or_name_and_refusals_say_whose_mistake() {
        let snap = Snapshot::build(&resources("p:7000", 4));
        let svc = snap.service("s").unwrap();
        let key = low_key();
        let shard = locate(&snap, svc, "users", &key, false).unwrap();
        assert_eq!((shard.id.as_str(), shard.primary.as_str(), shard.epoch), ("low", "p:7000", 4));
        assert_eq!(locate(&snap, svc, "m-users", &key, false).unwrap().id, "low");
        assert_eq!(locate(&snap, svc, "orders", &key, true).unwrap_err(), MAP_NOT_FOUND);
        assert_eq!(locate(&snap, svc, "orders", &key, false).unwrap_err(), NO_SHARD);
    }

    #[test]
    fn keys_from_json_bodies_and_path_segments() {
        let body = br#"{"tenant": "t-9", "order": {"customer_id": 42, "vip": true, "tags": ["a"]}, "empty": ""}"#;
        assert_eq!(json_field(body, "tenant").unwrap().as_deref(), Some("t-9"));
        assert_eq!(json_field(body, "order.customer_id").unwrap().as_deref(), Some("42"));
        assert_eq!(json_field(body, "/order/vip").unwrap().as_deref(), Some("true"));
        assert_eq!(json_field(body, "order.tags").unwrap(), None);
        assert_eq!(json_field(body, "empty").unwrap(), None);
        assert_eq!(json_field(body, "missing").unwrap(), None);
        assert_eq!(json_field(b"<xml/>", "tenant").unwrap_err(), BODY_NOT_JSON);

        assert_eq!(path_segment("/tables/users/rows/7", 2).as_deref(), Some("users"));
        assert_eq!(path_segment("//tables//users", 2).as_deref(), Some("users"));
        assert_eq!(path_segment("/tables", 2), None);
        assert_eq!(path_segment("/tables", 0), None);
    }

    // The backend decodes the path, and places the key by the decoded bytes.
    #[test]
    fn path_segment_keys_are_percent_decoded() {
        assert_eq!(path_segment("/t/a%20b%2Fc%25", 2).as_deref(), Some("a b/c%"));
        assert_eq!(path_segment("/t/caf%C3%A9", 2).as_deref(), Some("café"));
        assert_eq!(path_segment("/t/café", 2).as_deref(), Some("café"));
        // Not an escape, or escapes that are not UTF-8: taken as written.
        assert_eq!(path_segment("/t/100%", 2).as_deref(), Some("100%"));
        assert_eq!(path_segment("/t/%zz", 2).as_deref(), Some("%zz"));
        assert_eq!(path_segment("/t/%FF", 2).as_deref(), Some("%FF"));
    }

    #[test]
    fn a_stale_answer_is_recognised_by_status_and_optionally_by_header() {
        let mut f = Failover::default();
        let none = |_: &str| None;
        assert_eq!(stale(&f, 412, &none), Some(None));
        assert_eq!(stale(&f, 503, &none), Some(None));
        assert_eq!(stale(&f, 500, &none), None);
        assert_eq!(stale(&f, 200, &none), None);
        // With a header named, a 503 without it is an ordinary overload, not a stale epoch.
        f.header = Some("x-current-epoch".into());
        assert_eq!(stale(&f, 503, &none), None);
        assert_eq!(stale(&f, 503, &|n: &str| (n == "x-current-epoch").then(|| " 9 ".to_string())), Some(Some(9)));
        assert_eq!(stale(&f, 412, &|_: &str| Some("yes".to_string())), Some(None));
    }

    #[test]
    fn a_stale_grpc_answer_is_a_trailers_only_status() {
        let f = Failover::default();
        let grpc = |code: &'static str| move |n: &str| (n == "grpc-status").then(|| code.to_string());
        assert_eq!(stale(&f, 200, &grpc("9")), Some(None), "FAILED_PRECONDITION");
        assert_eq!(stale(&f, 200, &grpc("14")), Some(None), "UNAVAILABLE");
        assert_eq!(stale(&f, 200, &grpc("0")), None);
        assert_eq!(stale(&f, 200, &grpc("5")), None);
        assert_eq!(stale(&f, 200, &|_: &str| None), None, "a plain success");
        let off = Failover { grpc_statuses: vec![], ..Failover::default() };
        assert_eq!(stale(&off, 200, &grpc("9")), None);
    }

    #[test]
    fn a_shard_moves_with_a_new_epoch_or_primary_at_least_as_new_as_the_backend_said() {
        let routed = Routed { map: "users".into(), key: "k".into(), shard: "low".into(), epoch: 4, primary: "p:7000".into(), replica_read: false, failovers: 0 };
        let shard = |epoch: u64, primary: &str| CompiledShard { id: "low".into(), start: 0, end: 1, epoch, primary: primary.into(), replicas: vec![] };
        assert!(!moved(&routed, Some(&shard(4, "p:7000")), None));
        assert!(moved(&routed, Some(&shard(5, "q:7000")), None));
        assert!(moved(&routed, Some(&shard(4, "q:7000")), None), "a new primary even without a new epoch");
        assert!(moved(&routed, Some(&shard(5, "p:7000")), None), "a new epoch for the same primary still needs the new epoch sent");
        assert!(!moved(&routed, Some(&shard(5, "q:7000")), Some(6)), "older than the epoch the backend is at");
        assert!(moved(&routed, Some(&shard(6, "q:7000")), Some(6)));
        assert!(!moved(&routed, None, None), "a shard that is gone is not somewhere new");
    }

    #[tokio::test]
    async fn waiting_ends_as_soon_as_the_map_moves_and_gives_up_at_the_budget() {
        let gateway = Gateway::new("n".into(), "etcd", 30);
        gateway.install(&resources("p:7000", 4), 1);
        let snap = gateway.snapshot();
        let svc = snap.service("s").unwrap().clone();
        let key = low_key();
        let routed = Routed { map: "users".into(), key: key.clone(), shard: "low".into(), epoch: 4, primary: "p:7000".into(), replica_read: false, failovers: 0 };

        let started = Instant::now();
        assert!(!wait_for_move(&gateway, &svc, &routed, None, Duration::from_millis(30)).await);
        assert!(started.elapsed() >= Duration::from_millis(30));

        let g = gateway.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            g.install(&resources("q:7000", 5), 2);
        });
        let started = Instant::now();
        assert!(wait_for_move(&gateway, &svc, &routed, None, Duration::from_secs(5)).await);
        assert!(started.elapsed() < Duration::from_secs(1), "woken by the change, not by the budget");
        // Already moved: no wait at all.
        assert!(wait_for_move(&gateway, &svc, &routed, Some(5), Duration::ZERO).await);
    }

    #[test]
    fn the_wait_is_bounded_by_the_route_deadline() {
        let f = Failover { wait_ms: 1000, ..Failover::default() };
        assert_eq!(wait_budget(&f, None), Duration::from_millis(1000));
        assert!(wait_budget(&f, Some(Instant::now() + Duration::from_millis(100))) <= Duration::from_millis(100));
        assert_eq!(wait_budget(&f, Some(Instant::now())), Duration::ZERO);
    }
}
