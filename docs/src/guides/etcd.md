# Configuration from etcd

With `APG_CONFIG_SOURCE=etcd` the nodes read their configuration from an etcd cluster rather than from a file or a control plane. Use it when something else already writes the configuration, for example a storage system's coordinator that publishes [shard maps](sharded-backends.md), and you want the gateway without Postgres or the admin service.

The node does the same things it does in the other modes:

- It keeps its configuration in the same cache on disk. A restart is ready at once from the cache, before etcd answers.
- It keeps serving the last configuration it applied while etcd is unreachable.
- It swaps each change in as one new snapshot. A change written to etcd is usually live on every node within a few milliseconds.

## Starting a node

```sh
APG_CONFIG_SOURCE=etcd
APG_ETCD_ENDPOINTS=https://etcd-0:2379,https://etcd-1:2379,https://etcd-2:2379
APG_ETCD_PREFIX=/apg/v1/          # the default
APG_NODE_ID=edge-1                 # required: stable and unique per node
APG_ETCD_CA=/etc/apg/etcd-ca.pem   # with https:// endpoints; the system roots otherwise
APG_ETCD_CERT=/etc/apg/etcd-client.pem
APG_ETCD_KEY=/etc/apg/etcd-client-key.pem
```

`APG_ETCD_USERNAME` and `APG_ETCD_PASSWORD` are for etcd's own authentication. See [environment variables](../reference/environment.md) for every setting.

Several gateways can share one etcd cluster when each has its own prefix.

## Keys

Everything a gateway uses is under its prefix:

| Key | Written by | Holds |
|---|---|---|
| `<prefix>resources/<kind>/<id>` | you, or your tooling | one resource |
| `<prefix>nodes/<node_id>` | each node | the node's status, under a 15-second lease |
| `<prefix>acme/leases/<hostname>` | nodes, with ACME | which node is ordering a certificate |
| `<prefix>acme/accounts/<hash>` | nodes, with ACME | the shared ACME account, sealed |

`<kind>` is one of the [resource kinds](../concepts/resources.md), plus `shard_map`. `<id>` is the resource's id. A resource's value is a JSON object:

```json
{ "workspace_id": "w-default", "data": { "name": "users", "paths": ["/users"], "service": "s-users" } }
```

`data` is the resource exactly as the [change feed](../reference/change-feed.md) carries it. `workspace_id` is required for every kind except `workspace`. The key's etcd `mod_revision` becomes the resource's revision.

A node steps over a key it cannot read, such as an unknown kind, a value that is not JSON or a resource that is not valid. It counts each one in `apg_changelog_errors_total` and keeps the rest of the configuration.

```sh
P=/apg/v1/resources
etcdctl put $P/workspace/w-default '{"data":{"name":"default","slug":"default","system":true}}'
etcdctl put $P/service/s-users '{"workspace_id":"w-default","data":{"name":"users","backends":[{"target":"users.internal:8080"}]}}'
etcdctl put $P/route/r-users '{"workspace_id":"w-default","data":{"name":"users","service":"s-users","paths":["/users"]}}'
```

Deleting a key deletes the resource.

Credentials are stored as the control plane stores them, never in plain text. A key credential carries `key_hash`, the SHA-256 of the key in hex, not the key itself:

```sh
printf %s "$API_KEY" | sha256sum
```

Certificates' private keys are sealed with `APG_SECRET_KEY` (`key_ciphertext`, with `certificate:<id>` as associated data), as the admin seals them.

## How a node follows etcd

1. On first start, or when the cache came from a different etcd cluster or prefix, the node reads the whole prefix at one revision. It applies the result as a single snapshot.
2. It then watches the prefix from the next revision. Each watch response is applied as one batch, so the changes of one etcd transaction go live together.
3. If etcd has compacted the revision the node was waiting for, the node reads the prefix again and carries on from there. Nothing is missed.
4. If the connection drops, the node retries with backoff from 250 ms up to 30 s, and resumes the watch from where it stopped. If it hears nothing from etcd for 20 seconds (progress requests go out every 5 seconds), it reconnects.

The applied etcd revision is the node's `applied_seq`. It is reported in `<prefix>nodes/<node_id>` together with the version, region, whether the node has converged, and its route, service and shard-map counts:

```sh
etcdctl get --prefix /apg/v1/nodes/
```

A node's key disappears about 15 seconds after the node stops.

## Certificates from Let's Encrypt

ACME works across the fleet without a control plane. `APG_SECRET_KEY` must be set, and the same on every node.

- One node at a time orders a certificate for a name. It holds `acme/leases/<hostname>` under a 10-minute etcd lease, so a node that dies mid-order frees the name.
- The HTTP-01 answer is published as an `acme_challenge` resource that every node applies. The authority is asked to validate only after every live node reports that it has applied that revision. The challenge resource sits under its own lease and expires if it is never withdrawn.
- The certificate is written to `resources/certificate/<name>` with its key sealed. Every node installs it from there.
- The account is created once and shared, sealed, under `acme/accounts/`.

## Not in this mode

There is no admin API, console or audit log. etcd's own access control decides who may change the configuration, so give the gateway's nodes read access to `<prefix>resources/` and write access only to `<prefix>nodes/` and `<prefix>acme/`. Usage for billing is written locally, as in file mode.
