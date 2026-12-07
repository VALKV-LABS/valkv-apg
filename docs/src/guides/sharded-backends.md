# Sharded backends: primary and replica routing

Some backends are partitioned: each key lives on one shard, and each shard has one primary that takes writes and maybe some replicas. Examples are a sharded database, a partitioned queue, or a cache cluster. A service with `strategy: partition` sends each request to the right shard. A write always goes to the shard's primary. A read can go to a readable replica if you allow it.

Shard maps are read from [etcd](etcd.md). The usual setup is that the storage system's coordinator writes the map, and the gateway follows it.

## The shard map

```json
{
  "workspace_id": "w-default",
  "data": {
    "name": "users",
    "hash": "xxh3_64",
    "shards": [
      { "id": "s0", "range": [0, "0x7fffffffffffffff"], "epoch": 12,
        "primary": "10.0.1.10:7000",
        "replicas": [{ "target": "10.0.1.11:7000", "readable": true }] },
      { "id": "s1", "range": ["0x8000000000000000", "0xffffffffffffffff"], "epoch": 4,
        "primary": "10.0.2.10:7000", "replicas": [] }
    ]
  }
}
```

It is stored at `<prefix>resources/shard_map/<id>`.

- **`hash`**: how a partition key becomes a 64-bit number. `xxh3_64` (the default) hashes the key's bytes. `identity` takes a key that already is a decimal number in that space.
- **`range`**: the inclusive `[start, end]` of the hash space that the shard holds. A bound is a number, or a string with a decimal or `0x` hex number, because many JSON writers cannot represent 64-bit integers. Ranges must not overlap. A gap is allowed, and a key that falls in a gap is answered with `503 NO_SHARD`.
- **`epoch`**: the fencing generation. Increase it every time the shard's primary changes.
- **`primary`** and **`replicas`**: `host:port` targets. They use the service's scheme, HTTP version, TLS and client certificate, timeouts and health checks.

A map that is not valid (overlapping ranges, a start after its end, a duplicate shard id, no primary, an unknown hash) is not used. It is counted as undecodable, and requests that need it get `404 SHARD_MAP_NOT_FOUND`.

## The service

```json
{
  "name": "users-db",
  "backends": [],
  "http_version": "2",
  "load_balancing": {
    "strategy": "partition",
    "partition": {
      "shard_map": "users",
      "key": "header:x-partition-key",
      "read_preference": "replica",
      "headers": { "shard": "x-shard-id", "epoch": "x-expected-epoch", "tenant": "x-tenant" },
      "failover": { "statuses": [412, 503], "grpc_statuses": [9, 14], "header": "x-stale-epoch", "attempts": 2, "wait_ms": 250 }
    }
  }
}
```

| Setting | Default | Meaning |
|---|---|---|
| `shard_map` | | The map, by id or by name, in the service's workspace. |
| `namespace` | | Use this instead of `shard_map` to pick the map per request: a key selector whose value is the map's name. For example, `path_segment:2` reads it from `/tables/<map>/…`. |
| `key` | required | Where the partition key is: `header:<name>` (gRPC metadata is headers), `query:<name>`, `cookie:<name>`, `path_segment:<n>` (1 is the first segment, percent-decoded, so `%2F` is part of the key and the key hashes as the backend reads it), or `json:<field>`. |
| `read_preference` | `primary` | With `replica`, GET, HEAD and OPTIONS requests may go to a healthy replica marked `readable`. Writes never do. |
| `headers.shard` / `headers.epoch` | `x-shard-id` / `x-expected-epoch` | Set on the forwarded request. `null` sends nothing. |
| `headers.tenant` | none | Carries the authenticated consumer's `custom_id`, or its id if it has none. |
| `failover.*` | see below | What counts as "not the primary", and how hard to try again. |

The node removes any copy of these headers that the client sent before it sets them, so a client cannot choose its shard or epoch.

**A key in a JSON body.** `json:<field>` takes a dotted path (`order.customer_id`) or a JSON pointer (`/order/customer_id`). To read it, the node reads the body before it forwards the request, up to 64 KiB. A larger body is refused with `413 PAYLOAD_TOO_LARGE`, and a body that is not JSON with `400 PARTITION_KEY_REQUIRED`. The backend still receives the body unchanged. Use a header or the path when you can, because they cost nothing.

A request without a partition key is refused with `400 PARTITION_KEY_REQUIRED` and is not forwarded.

## Failover

When a primary is replaced, there is a window in which the gateway still has the old map. The contract with the backend is:

1. Every request carries the shard id and the epoch the gateway believes is current.
2. A node that is not the primary for that shard and epoch **refuses without acting on the request**. It answers with one of `failover.statuses` (412 or 503 by default), or for gRPC with a trailers-only response whose `grpc-status` is in `failover.grpc_statuses` (9 `FAILED_PRECONDITION` or 14 `UNAVAILABLE` by default). If `failover.header` is set, only answers that carry that header count. When the header's value is a number, it is the epoch the gateway should wait for.
3. The gateway waits up to `wait_ms` for the shard map to move: a new epoch (at least the one named), a new primary, or a different shard for the key. It then sends the same request, body included, to the new primary with the new epoch.
4. If the map does not move in time, the backend's answer is passed to the client as it is. The gateway never sends the same request to the same place twice.

A primary that cannot be reached at all (connection refused or timed out) is handled the same way. A failed read from a replica goes to the primary without waiting.

Each request fails over at most `attempts` times. Each attempt also needs the body to still be in the 64 KiB replay buffer. A larger body that has already been streamed is not resent.

Because a backend that is not the primary refuses without acting, a write can be retried safely. Without that guarantee, set `failover.statuses` and `grpc_statuses` to `[]`.

`apg_partition_failovers_total{outcome}` counts what happened: `retried`, `unchanged` (the map did not move in time) or `exhausted` (no attempts left, or the body could no longer be replayed).

## gRPC and mutual TLS

A partitioned service is a service like any other. With `http_version: "2"`, requests reach the shards over HTTP/2, and `scheme: "https"` with `tls.client_certificate` gives mutual TLS to every primary and replica. gRPC metadata is HTTP/2 headers, so `key: "header:tenant-id"` reads the `tenant-id` metadata entry.
