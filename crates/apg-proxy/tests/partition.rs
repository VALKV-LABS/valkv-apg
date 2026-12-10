//! Shard-aware routing through the real proxy engine: a node serving HTTP on
//! a local port in front of scripted backends.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use apg_core::model::ChangeEvent;
use apg_core::resources::Resources;
use apg_proxy::config::HttpMode;
use apg_proxy::gateway::Gateway;
use apg_proxy::proxy::{ApgProxy, ProxySettings};
use async_trait::async_trait;
use parking_lot::Mutex;
use pingora_core::server::configuration::ServerConf;
use pingora_core::server::{RunArgs, Server, ShutdownSignal, ShutdownSignalWatch};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What a backend received.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type Answer = Box<dyn Fn(&Seen) -> (u16, Vec<(&'static str, String)>) + Send + Sync>;

struct Backend {
    addr: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Backend {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().clone()
    }
}

/// A backend that answers each request with `answer`, its body naming the backend.
async fn backend(name: &'static str, answer: Answer) -> Backend {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let (log, answer) = (log.clone(), answer.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = s.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut lines = head.lines();
                let mut first = lines.next().unwrap_or("").split(' ');
                let (method, path) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
                let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string())).collect();
                let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                while buf.len() < head_end + length {
                    let Ok(n) = s.read(&mut chunk).await else { return };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let seen = Seen { method, path, headers, body: String::from_utf8_lossy(&buf[head_end..]).to_string() };
                log.lock().push(seen.clone());
                let (status, extra) = answer(&seen);
                let body = name;
                let extra: String = extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
                let response = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{body}", body.len());
                let _ = s.write_all(response.as_bytes()).await;
            });
        }
    });
    Backend { addr, seen }
}

/// An HTTP/2 cleartext backend shaped like a gRPC server: every answer is
/// HTTP 200, and `grpc_status` decides the `grpc-status` of a trailers-only
/// response. Records the routing headers it saw.
async fn grpc_backend(name: &'static str, grpc_status: Arc<dyn Fn() -> &'static str + Send + Sync>) -> Backend {
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = listener.accept().await else { return };
            let (log, grpc_status) = (log.clone(), grpc_status.clone());
            tokio::spawn(async move {
                let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let (log, grpc_status) = (log.clone(), grpc_status.clone());
                    async move {
                        assert_eq!(req.version(), hyper::Version::HTTP_2);
                        let headers = req.headers().iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string())).collect();
                        log.lock().push(Seen { method: req.method().to_string(), path: req.uri().path().to_string(), headers, body: String::new() });
                        let response = hyper::Response::builder().status(200).header("content-type", "application/grpc").header("grpc-status", grpc_status()).header("x-backend", name).body(String::new()).unwrap();
                        Ok::<_, std::convert::Infallible>(response)
                    }
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(s), service).await;
            });
        }
    });
    Backend { addr, seen }
}

fn ok() -> Answer {
    Box::new(|_| (200, vec![]))
}

struct Never;

#[async_trait]
impl ShutdownSignalWatch for Never {
    async fn recv(&self) -> ShutdownSignal {
        std::future::pending().await
    }
}

/// Starts a node in front of `gateway` and returns its address.
fn node(gateway: Arc<Gateway>) -> String {
    node_with(gateway, false)
}

/// The same; with `h2c`, clients may also speak HTTP/2 in plaintext.
fn node_with(gateway: Arc<Gateway>, h2c: bool) -> String {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let addr = format!("127.0.0.1:{port}");
    let mut server = Server::new_with_opt_and_conf(None, ServerConf { threads: 2, ..ServerConf::default() });
    server.bootstrap();
    let proxy = ApgProxy::new(gateway, ProxySettings { http_mode: HttpMode::Proxy, traffic_health_path: None, trusted_proxies: vec![], stub_upstream: false, https_port: None });
    let mut service = pingora_proxy::http_proxy_service(&server.configuration, proxy);
    if h2c {
        let mut options = pingora_core::apps::HttpServerOptions::default();
        options.h2c = true;
        service.app_logic_mut().expect("proxy app").server_options = Some(options);
    }
    service.add_tcp(&addr);
    server.add_service(service);
    std::thread::spawn(move || server.run(RunArgs { shutdown_signal: Box::new(Never) }));
    // Until it listens.
    for _ in 0..200 {
        if std::net::TcpStream::connect(&addr).is_ok() {
            return addr;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the node did not start listening on {addr}");
}

/// One workspace, one partitioned service and a route to it, plus `shard_map`.
fn resources(partition: Value, shards: Value, revision: u64) -> Resources {
    resources_with(json!({}), partition, shards, revision)
}

/// The same, with `service` merged into the service.
fn resources_with(service: Value, partition: Value, shards: Value, revision: u64) -> Resources {
    let mut r = Resources::new();
    r.apply(&ChangeEvent::upsert("workspace", "w", None, json!({ "name": "default", "slug": "default", "system": true })));
    let mut lb = json!({ "strategy": "partition", "partition": { "shard_map": "users", "key": "header:x-partition-key", "failover": { "wait_ms": 3000 } } });
    for (k, v) in partition.as_object().into_iter().flatten() {
        lb["partition"][k] = v.clone();
    }
    let mut spec = json!({ "name": "db", "backends": [], "load_balancing": lb, "retries": { "attempts": 1 } });
    for (k, v) in service.as_object().into_iter().flatten() {
        spec[k] = v.clone();
    }
    r.apply(&ChangeEvent::upsert("service", "s", Some("w".into()), spec));
    r.apply(&ChangeEvent::upsert("route", "r", Some("w".into()), json!({ "name": "r", "service": "s", "paths": ["/"] })));
    r.apply(&ChangeEvent { revision: Some(revision), ..ChangeEvent::upsert("shard_map", "m-users", Some("w".into()), json!({ "name": "users", "shards": shards })) });
    r
}

fn one_shard(primary: &str, epoch: u64, replicas: Value) -> Value {
    json!([{ "id": "s0", "range": [0, "0xffffffffffffffff"], "epoch": epoch, "primary": primary, "replicas": replicas }])
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(10)).build().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_go_to_the_primary_with_routing_headers_the_client_cannot_forge() {
    let primary = backend("primary", ok()).await;
    let replica = backend("replica", ok()).await;
    let gateway = Gateway::new("n".into(), "etcd", 30);
    gateway.install(&resources(json!({}), one_shard(&primary.addr, 7, json!([{ "target": replica.addr, "readable": true }])), 1), 1);
    let node = node(gateway);

    for method in [reqwest::Method::POST, reqwest::Method::GET] {
        let res = client()
            .request(method, format!("http://{node}/users/17"))
            .header("x-partition-key", "user-17")
            .header("x-shard-id", "forged")
            .header("x-expected-epoch", "999")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        // With the default read preference, reads go to the primary too.
        assert_eq!(res.text().await.unwrap(), "primary");
    }
    let seen = primary.seen();
    assert_eq!(seen.len(), 2);
    for s in &seen {
        assert_eq!((s.headers["x-shard-id"].as_str(), s.headers["x-expected-epoch"].as_str()), ("s0", "7"), "{s:?}");
    }
    assert!(replica.seen().is_empty());

    // No partition key: refused, not sent anywhere.
    let res = client().get(format!("http://{node}/users/17")).send().await.unwrap();
    assert_eq!(res.status(), 400);
    assert_eq!(res.headers()["x-apg-error"], "PARTITION_KEY_REQUIRED");
    assert_eq!(primary.seen().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn keys_route_deterministically_to_their_shard() {
    let low = backend("low", ok()).await;
    let high = backend("high", ok()).await;
    let gateway = Gateway::new("n".into(), "etcd", 30);
    let shards = json!([
        { "id": "low", "range": [0, "0x7fffffffffffffff"], "epoch": 1, "primary": low.addr },
        { "id": "high", "range": ["0x8000000000000000", "0xffffffffffffffff"], "epoch": 1, "primary": high.addr },
    ]);
    // The key is the second path segment: /users/<key>.
    gateway.install(&resources(json!({ "key": "path_segment:2" }), shards, 1), 1);
    let node = node(gateway);
    for i in 0..20 {
        let key = format!("user-{i}");
        let expected = if apg_core::shards::KeyHash::Xxh3.of(&key).unwrap() <= u64::MAX / 2 { "low" } else { "high" };
        for _ in 0..2 {
            let res = client().put(format!("http://{node}/users/{key}")).body("{}").send().await.unwrap();
            assert_eq!(res.text().await.unwrap(), expected, "{key}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_may_use_a_readable_replica_and_writes_never_do() {
    let primary = backend("primary", ok()).await;
    let readable = backend("readable", ok()).await;
    let sink = backend("sink", ok()).await;
    let gateway = Gateway::new("n".into(), "etcd", 30);
    let replicas = json!([{ "target": readable.addr, "readable": true }, { "target": sink.addr, "readable": false }]);
    gateway.install(&resources(json!({ "read_preference": "replica" }), one_shard(&primary.addr, 1, replicas), 1), 1);
    let node = node(gateway);
    for _ in 0..4 {
        let read = client().get(format!("http://{node}/k")).header("x-partition-key", "k").send().await.unwrap();
        assert_eq!(read.text().await.unwrap(), "readable");
        let write = client().post(format!("http://{node}/k")).header("x-partition-key", "k").body("x").send().await.unwrap();
        assert_eq!(write.text().await.unwrap(), "primary");
    }
    assert!(sink.seen().is_empty(), "a replica that is not readable gets nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_in_a_json_body_routes_and_the_body_still_reaches_the_backend() {
    let primary = backend("primary", ok()).await;
    let gateway = Gateway::new("n".into(), "etcd", 30);
    gateway.install(&resources(json!({ "key": "json:order.customer_id" }), one_shard(&primary.addr, 3, json!([])), 1), 1);
    let node = node(gateway);
    let body = r#"{"order": {"customer_id": "c-42", "items": [1, 2, 3]}}"#;
    let res = client().post(format!("http://{node}/orders")).header("content-type", "application/json").body(body).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(primary.seen()[0].body, body);
    let res = client().post(format!("http://{node}/orders")).body(r#"{"order": {}}"#).send().await.unwrap();
    assert_eq!(res.status(), 400);
    let res = client().post(format!("http://{node}/orders")).body("x".repeat(70 * 1024)).send().await.unwrap();
    assert_eq!(res.status(), 413);
    assert_eq!(primary.seen().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_answer_waits_for_the_new_primary_and_sends_the_write_there_once() {
    let new = backend("new", ok()).await;
    let gateway = Gateway::new("n".into(), "etcd", 30);
    let (g, new_addr) = (gateway.clone(), new.addr.clone());
    // The old primary refuses: it has been demoted. The coordinator publishes
    // the new map a little later, as it would after an election.
    let old = backend(
        "old",
        Box::new(move |_| {
            let (g, new_addr) = (g.clone(), new_addr.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                g.install(&resources(json!({}), one_shard(&new_addr, 8, json!([])), 2), 2);
            });
            (412, vec![("x-stale-epoch", "8".to_string())])
        }),
    )
    .await;
    gateway.install(&resources(json!({ "failover": { "wait_ms": 3000, "header": "x-stale-epoch" } }), one_shard(&old.addr, 7, json!([])), 1), 1);
    let node = node(gateway);

    let res = client().post(format!("http://{node}/k")).header("x-partition-key", "k").body("payload").send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "new");
    let (old_seen, new_seen) = (old.seen(), new.seen());
    assert_eq!((old_seen.len(), new_seen.len()), (1, 1));
    assert_eq!(old_seen[0].headers["x-expected-epoch"], "7");
    assert_eq!(new_seen[0].headers["x-expected-epoch"], "8", "the new attempt carries the new epoch");
    assert_eq!((new_seen[0].method.as_str(), new_seen[0].path.as_str(), new_seen[0].body.as_str()), ("POST", "/k", "payload"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_answer_is_passed_on_when_the_map_does_not_move_in_time() {
    let primary = backend("primary", Box::new(|_| (412, vec![]))).await;
    let gateway = Gateway::new("n".into(), "etcd", 30);
    gateway.install(&resources(json!({ "failover": { "wait_ms": 100 } }), one_shard(&primary.addr, 1, json!([])), 1), 1);
    let node = node(gateway);
    let started = std::time::Instant::now();
    let res = client().put(format!("http://{node}/k")).header("x-partition-key", "k").body("x").send().await.unwrap();
    assert_eq!(res.status(), 412);
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert_eq!(primary.seen().len(), 1, "never sent twice to the same place");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_primary_is_replaced_by_the_one_the_map_names_next() {
    let new = backend("new", ok()).await;
    // A port nothing listens on: the primary is down.
    let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().to_string();
    let gateway = Gateway::new("n".into(), "etcd", 30);
    gateway.install(&resources(json!({}), one_shard(&dead, 4, json!([])), 1), 1);
    let node = node(gateway.clone());
    let (g, new_addr) = (gateway.clone(), new.addr.clone());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        g.install(&resources(json!({}), one_shard(&new_addr, 5, json!([])), 2), 2);
    });
    let res = client().post(format!("http://{node}/k")).header("x-partition-key", "k").body("x").send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "new");
    assert_eq!(new.seen()[0].headers["x-expected-epoch"], "5");
}

#[tokio::test(flavor = "multi_thread")]
async fn grpc_over_http2_routes_by_metadata_and_fails_over_on_a_stale_grpc_status() {
    let new = grpc_backend("new", Arc::new(|| "0")).await;
    let gateway = Gateway::new("n".into(), "etcd", 30);
    let (g, new_addr) = (gateway.clone(), new.addr.clone());
    let h2 = json!({ "http_version": "2" });
    let h2_for_move = h2.clone();
    // The demoted primary answers FAILED_PRECONDITION, trailers-only, and the
    // coordinator publishes the new map a little later.
    let old = grpc_backend(
        "old",
        Arc::new(move || {
            let (g, new_addr, h2) = (g.clone(), new_addr.clone(), h2_for_move.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                g.install(&resources_with(h2, json!({ "key": "header:tenant-id" }), one_shard(&new_addr, 3, json!([])), 2), 2);
            });
            "9"
        }),
    )
    .await;
    gateway.install(&resources_with(h2, json!({ "key": "header:tenant-id" }), one_shard(&old.addr, 2, json!([])), 1), 1);
    let node = node(gateway);

    // gRPC metadata is HTTP/2 headers: the key comes from `tenant-id`.
    let res = client()
        .post(format!("http://{node}/users.v1.Users/Get"))
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("tenant-id", "t-1")
        .body(vec![0u8, 0, 0, 0, 0])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["x-backend"], "new");
    assert_eq!(res.headers()["grpc-status"], "0");
    let (old_seen, new_seen) = (old.seen(), new.seen());
    assert_eq!((old_seen.len(), new_seen.len()), (1, 1));
    assert_eq!((old_seen[0].headers["x-shard-id"].as_str(), old_seen[0].headers["x-expected-epoch"].as_str()), ("s0", "2"));
    assert_eq!(new_seen[0].headers["x-expected-epoch"], "3");
    assert_eq!(new_seen[0].path, "/users.v1.Users/Get");

    // Without a key: refused before any backend sees it.
    let res = client().post(format!("http://{node}/users.v1.Users/Get")).header("content-type", "application/grpc").send().await.unwrap();
    assert_eq!(res.status(), 400);
    assert_eq!(new.seen().len(), 1);
}

/// An HTTP/2 client names the host in `:authority` only. With the default
/// `host_header: preserve`, an HTTP/2 backend must still be reached (the
/// upstream request needs an authority) and see the host the client asked for.
#[tokio::test(flavor = "multi_thread")]
async fn an_http2_client_reaches_an_http2_backend_with_its_host_preserved() {
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_addr = listener.local_addr().unwrap().to_string();
    let hosts = Arc::new(Mutex::new(Vec::new()));
    let log = hosts.clone();
    tokio::spawn(async move {
        loop {
            let Ok((s, _)) = listener.accept().await else { return };
            let log = log.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let log = log.clone();
                    async move {
                        let host = req.uri().authority().map(|a| a.to_string()).or_else(|| req.headers().get("host").and_then(|v| v.to_str().ok()).map(str::to_string));
                        log.lock().push(host);
                        Ok::<_, std::convert::Infallible>(hyper::Response::builder().status(200).body(String::new()).unwrap())
                    }
                });
                let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(TokioIo::new(s), service).await;
            });
        }
    });
    let gateway = Gateway::new("n".into(), "etcd", 30);
    gateway.install(&resources_with(json!({ "http_version": "2" }), json!({}), one_shard(&backend_addr, 1, json!([])), 1), 1);
    let node = node_with(gateway, true);

    let client = reqwest::Client::builder().http2_prior_knowledge().timeout(Duration::from_secs(10)).build().unwrap();
    let res = client.get(format!("http://{node}/users/17")).header("x-partition-key", "17").send().await.unwrap();
    assert_eq!(res.version(), reqwest::Version::HTTP_2);
    assert_eq!(res.status(), 200);
    assert_eq!(hosts.lock().as_slice(), [Some(node.clone())]);
}
