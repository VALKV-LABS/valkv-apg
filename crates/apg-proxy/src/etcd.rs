//! etcd: connection settings and the key layout, shared by the `etcd` config
//! source ([`crate::source_etcd`]) and certificate coordination through etcd
//! ([`crate::acme::Coordination::Etcd`]).
//!
//! Everything this gateway keeps in etcd lives under one prefix (`APG_ETCD_PREFIX`):
//!
//! | Key                                     | Value                                   | Written by           |
//! |-----------------------------------------|-----------------------------------------|----------------------|
//! | `<prefix>resources/<kind>/<id>`         | `{ "workspace_id": "...", "data": {} }` | operators, coordinators, nodes (ACME) |
//! | `<prefix>nodes/<node_id>`               | the node's status, under a lease        | each node            |
//! | `<prefix>acme/leases/<hostname>`        | who is ordering a certificate           | nodes                |
//! | `<prefix>acme/accounts/<sha256(url)>`   | the fleet's sealed ACME account         | nodes                |
//!
//! A resource's etcd `mod_revision` is its revision, and the etcd revision is
//! the position a node has applied up to: the same contract a control plane
//! serves (spec §5.1), so the same apply path and local cache are used.

use apg_core::model::KINDS;
use etcd_client::{Certificate, Client, ConnectOptions, Identity, TlsOptions};
use serde_json::{Value, json};

/// PEM bytes: the CA to trust, and the client certificate and key.
pub type TlsMaterial = (Option<Vec<u8>>, Option<(Vec<u8>, Vec<u8>)>);

/// How to reach etcd, and where this gateway's keys are.
#[derive(Clone, PartialEq)]
pub struct EtcdSettings {
    pub endpoints: Vec<String>,
    /// Ends with `/`.
    pub prefix: String,
    pub ca_file: Option<String>,
    pub client_identity: Option<(String, String)>,
    /// User name and password, when etcd authentication is on.
    pub user: Option<(String, String)>,
}

impl std::fmt::Debug for EtcdSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EtcdSettings")
            .field("endpoints", &self.endpoints)
            .field("prefix", &self.prefix)
            .field("ca_file", &self.ca_file)
            .field("client_identity", &self.client_identity)
            .field("user", &self.user.as_ref().map(|(name, _)| name))
            .finish()
    }
}

impl EtcdSettings {
    pub fn resources_prefix(&self) -> String {
        format!("{}resources/", self.prefix)
    }

    pub fn resource_key(&self, kind: &str, id: &str) -> String {
        format!("{}resources/{kind}/{id}", self.prefix)
    }

    pub fn nodes_prefix(&self) -> String {
        format!("{}nodes/", self.prefix)
    }

    pub fn acme_lease_key(&self, hostname: &str) -> String {
        format!("{}acme/leases/{hostname}", self.prefix)
    }

    pub fn acme_account_key(&self, directory_url: &str) -> String {
        format!("{}acme/accounts/{}", self.prefix, apg_core::consumers::sha256_hex(directory_url.as_bytes()))
    }

    /// Reads the trust material. Done once at start, so a missing file stops the node there.
    pub fn tls_material(&self) -> anyhow::Result<TlsMaterial> {
        let ca = match &self.ca_file {
            Some(path) => Some(std::fs::read(path).map_err(|e| anyhow::anyhow!("APG_ETCD_CA: cannot read '{path}': {e}"))?),
            None => None,
        };
        let identity = match &self.client_identity {
            Some((cert, key)) => Some((
                std::fs::read(cert).map_err(|e| anyhow::anyhow!("APG_ETCD_CERT: cannot read '{cert}': {e}"))?,
                std::fs::read(key).map_err(|e| anyhow::anyhow!("APG_ETCD_KEY: cannot read '{key}': {e}"))?,
            )),
            None => None,
        };
        Ok((ca, identity))
    }

    /// Opens a client. The client balances over every endpoint and reconnects
    /// by itself; a request fails while no endpoint answers.
    pub async fn connect(&self) -> anyhow::Result<Client> {
        let (ca, identity) = self.tls_material()?;
        // No per-request timeout: it would also cut the watch and lease streams,
        // which live for hours. Keep-alive pings find a dead connection instead.
        let mut options = ConnectOptions::new()
            .with_connect_timeout(std::time::Duration::from_secs(5))
            .with_keep_alive(std::time::Duration::from_secs(10), std::time::Duration::from_secs(5))
            .with_keep_alive_while_idle(true)
            // A partitioned member must not answer with what it had before the partition.
            .with_require_leader(true);
        if self.endpoints.iter().any(|e| e.starts_with("https://")) {
            // tonic's own transport, over rustls: unlike the client's OpenSSL
            // transport it sets TCP_NODELAY, without which every write waits
            // ~40 ms on a delayed acknowledgement.
            let mut tls = TlsOptions::new();
            tls = match &ca {
                Some(pem) => tls.ca_certificate(Certificate::from_pem(pem)),
                None => tls.with_native_roots(),
            };
            if let Some((cert, key)) = &identity {
                tls = tls.identity(Identity::from_pem(cert, key));
            }
            options = options.with_tls(tls);
        }
        if let Some((name, password)) = &self.user {
            options = options.with_user(name.clone(), password.clone());
        }
        Client::connect(&self.endpoints, Some(options)).await.map_err(|e| anyhow::anyhow!("cannot connect to etcd ({}): {e}", self.endpoints.join(", ")))
    }
}

/// The end of the key range that holds every key starting with `prefix`.
pub fn prefix_end(prefix: &str) -> Vec<u8> {
    let mut end = prefix.as_bytes().to_vec();
    while let Some(last) = end.pop() {
        if last < 0xff {
            end.push(last + 1);
            return end;
        }
    }
    // Every byte was 0xff: the range runs to the end of the keyspace.
    vec![0]
}

/// Turns one key under `<prefix>resources/` into the changelog event it
/// stands for. `value` is `None` for a deletion. Something that is not a
/// usable resource becomes an event the apply path skips and counts, so one
/// bad key never stalls the stream (spec CFG-5).
pub fn event(resources_prefix: &str, key: &[u8], value: Option<&[u8]>, mod_revision: i64) -> Value {
    let key = String::from_utf8_lossy(key);
    let Some((kind, id)) = key.strip_prefix(resources_prefix).and_then(|rest| rest.split_once('/')).filter(|(k, id)| !k.is_empty() && !id.is_empty()) else {
        tracing::warn!(%key, "an etcd key under the resources prefix is not <kind>/<id>; ignored");
        return json!({ "unusable_key": key });
    };
    if !KINDS.contains(&kind) {
        tracing::warn!(%key, kind, "an etcd key names a kind this build does not know; ignored");
    }
    let Some(value) = value else {
        return json!({ "v": 2, "kind": kind, "op": "delete", "id": id });
    };
    let mut event = json!({ "v": 2, "kind": kind, "op": "upsert", "id": id, "revision": mod_revision.max(1) });
    match serde_json::from_slice::<Value>(value) {
        Ok(Value::Object(mut doc)) => {
            if let Some(data) = doc.remove("data") {
                event["data"] = data;
            }
            if let Some(ws) = doc.remove("workspace_id") {
                event["workspace_id"] = ws;
            }
            if event.get("data").is_none_or(|d| !d.is_object()) {
                tracing::warn!(%key, "the value has no \"data\" object; ignored");
            }
        }
        _ => tracing::warn!(%key, "the value is not a JSON object; ignored"),
    }
    event
}

/// The value stored for a resource.
pub fn resource_value(workspace_id: Option<&str>, data: &Value) -> String {
    match workspace_id {
        Some(ws) => json!({ "workspace_id": ws, "data": data }),
        None => json!({ "data": data }),
    }
    .to_string()
}

/// Identifies the etcd cluster and prefix a cache was filled from: either
/// changing means the cached position means nothing (spec CFG-10).
pub fn cluster_identity(cluster_id: u64, prefix: &str) -> String {
    format!("etcd:{cluster_id:016x}:{prefix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use apg_core::model::ChangeEvent;
    use apg_core::resources::{Applied, Resources};

    const P: &str = "/apg/v1/resources/";

    fn settings() -> EtcdSettings {
        EtcdSettings { endpoints: vec!["http://e:2379".into()], prefix: "/apg/v1/".into(), ca_file: None, client_identity: None, user: Some(("u".into(), "hunter2".into())) }
    }

    #[test]
    fn the_key_layout() {
        let s = settings();
        assert_eq!(s.resource_key("shard_map", "users"), "/apg/v1/resources/shard_map/users");
        assert_eq!(s.resources_prefix(), P);
        assert_eq!(s.nodes_prefix(), "/apg/v1/nodes/");
        assert_eq!(s.acme_lease_key("*.example.com"), "/apg/v1/acme/leases/*.example.com");
        assert!(s.acme_account_key("https://acme/dir").starts_with("/apg/v1/acme/accounts/") && s.acme_account_key("https://acme/dir").len() == "/apg/v1/acme/accounts/".len() + 64);
        assert!(!format!("{s:?}").contains("hunter2"));
        assert_eq!(prefix_end("/apg/v1/resources/"), b"/apg/v1/resources0");
        assert_eq!(prefix_end("a\u{7f}"), b"a\x80");
        assert_eq!(cluster_identity(0xabc, "/apg/v1/"), "etcd:0000000000000abc:/apg/v1/");
    }

    fn apply(r: &mut Resources, v: Value) -> Applied {
        r.apply_value(&v)
    }

    #[test]
    fn keys_and_values_become_changelog_events() {
        let mut r = Resources::new();
        let v = resource_value(Some("w"), &json!({ "name": "users", "shards": [] }));
        let e = event(P, b"/apg/v1/resources/shard_map/users", Some(v.as_bytes()), 42);
        let parsed: ChangeEvent = serde_json::from_value(e.clone()).unwrap();
        assert_eq!((parsed.kind.as_str(), parsed.id.as_str(), parsed.op.as_str(), parsed.revision, parsed.workspace_id.as_deref()), ("shard_map", "users", "upsert", Some(42), Some("w")));
        assert_eq!(apply(&mut r, e), Applied::Changed);
        // The etcd revision orders writes to one key: an older one changes nothing.
        assert_eq!(apply(&mut r, event(P, b"/apg/v1/resources/shard_map/users", Some(v.as_bytes()), 41)), Applied::Unchanged);
        // Ids may contain slashes; kinds may not.
        let e = event(P, b"/apg/v1/resources/workspace/team/a", Some(br#"{"data":{"name":"a","slug":"a"}}"#), 7);
        assert_eq!(e["id"], "team/a");
        assert!(e.get("workspace_id").is_none());
        assert_eq!(apply(&mut r, event(P, b"/apg/v1/resources/shard_map/users", None, 50)), Applied::Changed);
        assert_eq!(r.count("shard_map"), 0);
    }

    // spec CFG-5: one bad key must never stall the stream.
    #[test]
    fn unusable_keys_and_values_are_skipped_not_fatal() {
        let mut r = Resources::new();
        for (key, value) in [
            (&b"/apg/v1/resources/route"[..], Some(&b"{}"[..])),
            (b"/apg/v1/resources//x", Some(b"{}")),
            (b"/apg/v1/resources/route/r1", Some(b"not json")),
            (b"/apg/v1/resources/route/r1", Some(b"[1, 2]")),
            (b"/apg/v1/resources/route/r1", Some(br#"{"name": "forgot the data envelope"}"#)),
            (b"/apg/v1/resources/route/r1", Some(br#"{"data": "not an object"}"#)),
        ] {
            assert!(matches!(apply(&mut r, event(P, key, value, 3)), Applied::Skipped(_)), "{}", String::from_utf8_lossy(key));
        }
        assert_eq!(apply(&mut r, event(P, b"/apg/v1/resources/hologram/x", Some(br#"{"data":{}}"#), 3)), Applied::Skipped("unknown_kind"));
    }
}
