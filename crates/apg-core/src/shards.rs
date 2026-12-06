//! Shard maps (`shard_map` resources): which shard holds a partition key, and
//! who serves that shard.
//!
//! A shard map splits the 64-bit hash space into contiguous, non-overlapping
//! inclusive ranges. A key is hashed (`xxh3_64` of its bytes, or read as a
//! number with `identity`), and the shard whose range holds the hash serves it.
//! The hash must never change between releases: the storage system computes
//! the same function to decide where its data lives.

use std::collections::HashMap;
use std::sync::Arc;

use crate::model::{Replica, ShardMap};
use crate::resources::Resources;

/// How a shard map turns a key into a point of the hash space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyHash {
    /// XXH3 64-bit of the key's UTF-8 bytes, seed 0.
    Xxh3,
    /// The key is a decimal number already in the hash space.
    Identity,
}

impl KeyHash {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "xxh3_64" => Some(Self::Xxh3),
            "identity" => Some(Self::Identity),
            _ => None,
        }
    }

    /// The key's point in the hash space. `None` for an `identity` key that is not a number.
    pub fn of(self, key: &str) -> Option<u64> {
        match self {
            Self::Xxh3 => Some(xxhash_rust::xxh3::xxh3_64(key.as_bytes())),
            Self::Identity => key.trim().parse().ok(),
        }
    }
}

/// One shard, ready to route to.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledShard {
    pub id: String,
    pub start: u64,
    pub end: u64,
    pub epoch: u64,
    pub primary: String,
    pub replicas: Vec<Replica>,
}

/// A shard map with its ranges sorted, ready for lookups.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledShardMap {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    pub hash: KeyHash,
    /// Sorted by `start`; ranges do not overlap.
    pub shards: Vec<CompiledShard>,
}

impl CompiledShardMap {
    /// Compiles a shard map, or says why it cannot be used. A map that cannot
    /// be used is left out whole: routing some keys by a broken map would send
    /// writes to a node that does not own them.
    pub fn compile(id: &str, workspace_id: &str, spec: ShardMap) -> Result<Self, String> {
        let hash = KeyHash::parse(&spec.hash).ok_or_else(|| format!("unknown hash '{}'", spec.hash))?;
        let mut shards: Vec<CompiledShard> = spec
            .shards
            .into_iter()
            .map(|s| CompiledShard { id: s.id, start: s.range.0.0, end: s.range.1.0, epoch: s.epoch, primary: s.primary, replicas: s.replicas })
            .collect();
        shards.sort_by_key(|s| s.start);
        let mut ids = std::collections::HashSet::new();
        for (i, s) in shards.iter().enumerate() {
            if s.start > s.end {
                return Err(format!("shard '{}' has a range whose start is after its end", s.id));
            }
            if s.primary.trim().is_empty() {
                return Err(format!("shard '{}' has no primary", s.id));
            }
            if !ids.insert(s.id.as_str()) {
                return Err(format!("shard '{}' is listed more than once", s.id));
            }
            if i > 0 && shards[i - 1].end >= s.start {
                return Err(format!("shards '{}' and '{}' overlap", shards[i - 1].id, s.id));
            }
        }
        Ok(Self { id: id.to_string(), workspace_id: workspace_id.to_string(), name: spec.name, hash, shards })
    }

    /// The shard whose range holds `point`. `None` when it falls in a gap.
    pub fn shard_at(&self, point: u64) -> Option<&CompiledShard> {
        // The last shard that starts at or before the point.
        let i = self.shards.partition_point(|s| s.start <= point).checked_sub(1)?;
        let shard = &self.shards[i];
        (point <= shard.end).then_some(shard)
    }

    /// The shard that serves `key`.
    pub fn shard_for(&self, key: &str) -> Option<&CompiledShard> {
        self.shard_at(self.hash.of(key)?)
    }

    pub fn shard(&self, id: &str) -> Option<&CompiledShard> {
        self.shards.iter().find(|s| s.id == id)
    }

    /// Every address a request might be sent to through this map.
    pub fn targets(&self) -> impl Iterator<Item = &str> {
        self.shards.iter().flat_map(|s| std::iter::once(s.primary.as_str()).chain(s.replicas.iter().map(|r| r.target.as_str())))
    }
}

/// Shard maps by id and by name within their workspace.
#[derive(Debug, Default)]
pub struct ShardIndex {
    by_id: HashMap<String, Arc<CompiledShardMap>>,
    by_name: HashMap<(String, String), Arc<CompiledShardMap>>,
}

impl ShardIndex {
    /// Builds the index. Returns the number of maps left out because they
    /// could not be decoded or are inconsistent.
    pub fn build(resources: &Resources) -> (Self, usize) {
        let mut index = Self::default();
        let mut unusable = 0;
        for (id, stored) in resources.kind("shard_map") {
            let compiled = match (serde_json::from_value::<ShardMap>(stored.data.clone()), &stored.workspace_id) {
                (Ok(spec), Some(ws)) => CompiledShardMap::compile(id, ws, spec),
                (Err(e), _) => Err(e.to_string()),
                (_, None) => Err("it has no workspace".to_string()),
            };
            match compiled {
                Ok(map) => {
                    let map = Arc::new(map);
                    index.by_name.insert((map.workspace_id.clone(), map.name.clone()), map.clone());
                    index.by_id.insert(id.clone(), map);
                }
                Err(_) => unusable += 1,
            }
        }
        (index, unusable)
    }

    /// A shard map by id, or else by name within `workspace_id`.
    pub fn find(&self, workspace_id: &str, reference: &str) -> Option<&Arc<CompiledShardMap>> {
        self.by_id.get(reference).filter(|m| m.workspace_id == workspace_id).or_else(|| self.by_name.get(&(workspace_id.to_string(), reference.to_string())))
    }

    /// Every shard map of one workspace.
    pub fn in_workspace<'a>(&'a self, workspace_id: &'a str) -> impl Iterator<Item = &'a Arc<CompiledShardMap>> {
        self.by_id.values().filter(move |m| m.workspace_id == workspace_id)
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChangeEvent;
    use serde_json::{Value, json};

    fn map(shards: Value) -> Result<CompiledShardMap, String> {
        CompiledShardMap::compile("m1", "w", serde_json::from_value(json!({ "name": "users", "shards": shards })).map_err(|e| e.to_string())?)
    }

    // The storage system computes the same function to place its data, so
    // the values must never change between releases.
    #[test]
    fn xxh3_is_the_standard_function_with_seed_zero() {
        assert_eq!(KeyHash::Xxh3.of(""), Some(0x2d06_8005_38d3_94c2));
        assert_eq!(KeyHash::Xxh3.of("hello"), Some(xxhash_rust::xxh3::xxh3_64(b"hello")));
        assert_eq!(KeyHash::Identity.of(" 42 "), Some(42));
        assert_eq!(KeyHash::Identity.of("x"), None);
    }

    #[test]
    fn a_key_finds_the_shard_whose_range_holds_its_hash() {
        let m = map(json!([
            { "id": "b", "range": ["0x8000000000000000", "0xffffffffffffffff"], "epoch": 2, "primary": "b:1" },
            { "id": "a", "range": [0, "9223372036854775807"], "epoch": 5, "primary": "a:1", "replicas": [{ "target": "a2:1", "readable": true }] },
        ]))
        .unwrap();
        assert_eq!(m.shards.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["a", "b"], "sorted by range");
        assert_eq!(m.shard_at(0).unwrap().id, "a");
        assert_eq!(m.shard_at(u64::MAX / 2).unwrap().id, "a");
        assert_eq!(m.shard_at(u64::MAX / 2 + 1).unwrap().id, "b");
        assert_eq!(m.shard_at(u64::MAX).unwrap().id, "b");
        let key = "user-17";
        let expected = if xxhash_rust::xxh3::xxh3_64(key.as_bytes()) <= u64::MAX / 2 { "a" } else { "b" };
        assert_eq!(m.shard_for(key).unwrap().id, expected);
        assert_eq!(m.targets().collect::<Vec<_>>(), ["a:1", "a2:1", "b:1"]);
    }

    #[test]
    fn a_key_in_a_gap_has_no_shard() {
        let m = map(json!([{ "id": "a", "range": [10, 20], "primary": "a:1" }, { "id": "b", "range": [30, 40], "primary": "b:1" }])).unwrap();
        assert!(m.shard_at(9).is_none() && m.shard_at(25).is_none() && m.shard_at(41).is_none());
        assert_eq!((m.shard_at(10).unwrap().id.as_str(), m.shard_at(20).unwrap().id.as_str(), m.shard_at(40).unwrap().id.as_str()), ("a", "a", "b"));
        assert!(map(json!([])).unwrap().shard_at(0).is_none());
    }

    // Routing some keys by an inconsistent map would send writes to a node
    // that does not own them, so such a map is refused whole.
    #[test]
    fn inconsistent_maps_are_refused() {
        assert!(map(json!([{ "id": "a", "range": [0, 10], "primary": "a:1" }, { "id": "b", "range": [10, 20], "primary": "b:1" }])).unwrap_err().contains("overlap"));
        assert!(map(json!([{ "id": "a", "range": [5, 1], "primary": "a:1" }])).unwrap_err().contains("start is after"));
        assert!(map(json!([{ "id": "a", "range": [0, 1], "primary": " " }])).unwrap_err().contains("no primary"));
        assert!(map(json!([{ "id": "a", "range": [0, 1], "primary": "a:1" }, { "id": "a", "range": [2, 3], "primary": "a:1" }])).unwrap_err().contains("more than once"));
        assert!(map(json!([{ "id": "a", "range": ["-1", 3], "primary": "a:1" }])).is_err());
        assert!(map(json!([{ "id": "a", "range": [0, 18446744073709551616u128.to_string()], "primary": "a:1" }])).is_err());
        let bad_hash = CompiledShardMap::compile("m", "w", serde_json::from_value(json!({ "name": "n", "hash": "md5", "shards": [] })).unwrap());
        assert!(bad_hash.unwrap_err().contains("unknown hash"));
    }

    #[test]
    fn the_index_finds_maps_by_id_or_by_name_in_the_workspace_and_counts_unusable_ones() {
        let mut r = Resources::new();
        let shards = json!([{ "id": "s", "range": [0, "18446744073709551615"], "primary": "p:1" }]);
        r.apply(&ChangeEvent::upsert("shard_map", "id-users", Some("w1".into()), json!({ "name": "users", "shards": shards })));
        r.apply(&ChangeEvent::upsert("shard_map", "id-other", Some("w2".into()), json!({ "name": "users", "shards": shards })));
        r.apply(&ChangeEvent::upsert("shard_map", "broken", Some("w1".into()), json!({ "name": "broken" })));
        r.apply(&ChangeEvent::upsert("shard_map", "orphan", None, json!({ "name": "orphan", "shards": shards })));
        let (ix, unusable) = ShardIndex::build(&r);
        assert_eq!((ix.len(), unusable), (2, 2));
        assert_eq!(ix.find("w1", "id-users").unwrap().id, "id-users");
        assert_eq!(ix.find("w1", "users").unwrap().id, "id-users");
        assert_eq!(ix.find("w2", "users").unwrap().id, "id-other");
        assert!(ix.find("w1", "id-other").is_none(), "a map of another workspace is not reachable by id");
        assert_eq!(ix.in_workspace("w1").count(), 1);
    }
}
