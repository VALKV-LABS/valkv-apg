//! Certificates from an ACME authority (spec §8.3, §8.4).
//!
//! Two parts:
//!
//! - [`Client`] speaks the ACME protocol (RFC 8555): account, order, challenge,
//!   finalisation. It knows nothing about nodes or control planes.
//! - [`Manager`] decides which hostnames need a certificate and when, and
//!   coordinates with the rest of the fleet. With a control plane, one node
//!   takes a lease, publishes the challenge to every node, waits until they
//!   all hold it, and hands the certificate to the control plane, which
//!   distributes it. With etcd instead of a control plane, etcd plays that
//!   part ([`EtcdFleet`]). Without either (file mode) the node answers its own
//!   challenge and keeps the certificate in its data directory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use apg_core::snapshot::AcmeHost;
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use openssl::bn::{BigNum, BigNumContext};
use openssl::ec::{EcGroup, EcKey};
use openssl::ecdsa::EcdsaSig;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::{PKey, Private};
use openssl::sha::sha256;
use openssl::stack::Stack;
use openssl::x509::extension::SubjectAlternativeName;
use openssl::x509::{X509NameBuilder, X509Req};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::gateway::Gateway;
use crate::metrics;
use crate::secrets::SecretBox;
use crate::tls::{CertPair, TlsStore};
use crate::upstream::random;

/// Renew this long before a certificate expires (spec TLS-6).
const RENEW_BEFORE_SECS: i64 = 30 * 86_400;
/// Retry delays after a failure grow from one minute to six hours (spec TLS-7).
const BACKOFF_FIRST: Duration = Duration::from_secs(60);
const BACKOFF_MAX: Duration = Duration::from_secs(6 * 3600);
/// The furthest ahead an authority's "retry after" is believed: a rate-limit window is a week.
const RETRY_AFTER_MAX: Duration = Duration::from_secs(7 * 86_400);

/// A failed attempt, with the step that failed for `apg_acme_failures_total{reason}`.
#[derive(Debug)]
pub struct Failure {
    pub reason: &'static str,
    pub error: anyhow::Error,
}

trait Stage<T> {
    fn stage(self, reason: &'static str) -> Result<T, Failure>;
}

impl<T, E: Into<anyhow::Error>> Stage<T> for Result<T, E> {
    fn stage(self, reason: &'static str) -> Result<T, Failure> {
        self.map_err(|e| Failure { reason, error: e.into() })
    }
}

impl Failure {
    /// When the authority said to try again (Unix seconds), if it did.
    pub fn retry_after(&self) -> Option<i64> {
        self.error.chain().find_map(|e| e.downcast_ref::<Refused>()).and_then(|r| r.retry_after)
    }
}

/// The authority answered a request with an error.
#[derive(Debug)]
pub struct Refused {
    pub status: StatusCode,
    pub detail: String,
    /// When the authority said to try again (Unix seconds): from `Retry-After`
    /// or from a "retry after <time> UTC" in the problem detail.
    pub retry_after: Option<i64>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the authority answered {}: {}", self.status, self.detail)
    }
}

impl std::error::Error for Refused {}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn unix_time(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    let valid = (1..=12).contains(&mo) && (1..=31).contains(&d) && (0..24).contains(&h) && (0..60).contains(&mi) && (0..=60).contains(&s);
    valid.then(|| days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s)
}

/// When to try again, from a `Retry-After` header (seconds or an HTTP date)
/// or, failing that, from Let's Encrypt's "retry after 2026-11-16 05:36:27 UTC".
pub fn parse_retry_after(header: Option<&str>, detail: &str, now: i64) -> Option<i64> {
    if let Some(h) = header.map(str::trim) {
        if let Ok(secs) = h.parse::<i64>() {
            return Some(now + secs.max(0));
        }
        // IMF-fixdate: "Sun, 16 Nov 2026 05:36:27 GMT".
        let parts: Vec<&str> = h.split([' ', ':', ',']).filter(|p| !p.is_empty()).collect();
        if let [_, d, mon, y, hh, mm, ss, ..] = parts.as_slice() {
            const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
            let mon = MONTHS.iter().position(|m| mon.eq_ignore_ascii_case(m)).map(|i| i as i64 + 1);
            let num = |v: &str| v.parse::<i64>().ok();
            if let (Some(mon), Some(d), Some(y), Some(hh), Some(mm), Some(ss)) = (mon, num(d), num(y), num(hh), num(mm), num(ss))
                && let Some(t) = unix_time(y, mon, d, hh, mm, ss)
            {
                return Some(t);
            }
        }
    }
    let lower = detail.to_ascii_lowercase();
    let rest = &detail[lower.find("retry after ")? + "retry after ".len()..];
    let digits: Vec<i64> = rest.split([' ', '-', ':', 'T']).take(6).map(|p| p.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok()).collect::<Option<_>>()?;
    match digits.as_slice() {
        [y, mo, d, h, mi, s] => unix_time(*y, *mo, *d, *h, *mi, *s),
        _ => None,
    }
}

// ── Protocol ─────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct Directory {
    #[serde(rename = "newNonce")]
    new_nonce: String,
    #[serde(rename = "newAccount")]
    new_account: String,
    #[serde(rename = "newOrder")]
    new_order: String,
}

/// What identifies the fleet's account to the authority. Kept sealed at rest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Credentials {
    pub directory_url: String,
    /// The account URL the authority assigned.
    pub kid: String,
    pub key_pem: String,
}

#[derive(Debug, Deserialize)]
struct Order {
    status: String,
    #[serde(default)]
    authorizations: Vec<String>,
    #[serde(default)]
    finalize: String,
    #[serde(default)]
    certificate: Option<String>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct Identifier {
    value: String,
}

#[derive(Debug, Deserialize)]
struct ChallengeDoc {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct Authorization {
    status: String,
    identifier: Identifier,
    #[serde(default)]
    challenges: Vec<ChallengeDoc>,
}

/// What the authority wants to see before it believes we control a name.
#[derive(Debug, Clone, PartialEq)]
pub enum Challenge {
    /// Serve `key_authorization` at `/.well-known/acme-challenge/<token>` over HTTP.
    Http { token: String, key_authorization: String },
    /// Publish `value` as a TXT record at `fqdn`.
    Dns { fqdn: String, value: String },
}

/// Puts a challenge answer where the authority will look, and removes it afterwards.
#[async_trait]
pub trait Solver: Send + Sync {
    async fn present(&self, challenge: &Challenge) -> anyhow::Result<()>;
    async fn cleanup(&self, challenge: &Challenge);
}

/// A certificate chain and the key generated for it, PEM-encoded.
pub struct Issued {
    pub cert_pem: String,
    pub key_pem: String,
}

struct Reply {
    location: Option<String>,
    body: Vec<u8>,
}

pub struct Client {
    http: reqwest::Client,
    directory_url: String,
    directory: Directory,
    key: EcKey<Private>,
    kid: Option<String>,
    nonce: tokio::sync::Mutex<Option<String>>,
}

/// A new P-256 key, the curve every ACME authority accepts.
fn new_key() -> anyhow::Result<EcKey<Private>> {
    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?;
    Ok(EcKey::generate(&group)?)
}

/// An ES256 signature in the JOSE form: r and s, 32 bytes each.
fn sign(key: &EcKey<Private>, input: &[u8]) -> anyhow::Result<Vec<u8>> {
    let signature = EcdsaSig::sign(&sha256(input), key)?;
    let mut out = signature.r().to_vec_padded(32)?;
    out.extend(signature.s().to_vec_padded(32)?);
    Ok(out)
}

/// The public key as a JSON Web Key. Member order matters for the thumbprint.
fn jwk(key: &EcKey<Private>) -> anyhow::Result<(String, String)> {
    let (mut x, mut y, mut ctx) = (BigNum::new()?, BigNum::new()?, BigNumContext::new()?);
    key.public_key().affine_coordinates(key.group(), &mut x, &mut y, &mut ctx)?;
    Ok((B64.encode(x.to_vec_padded(32)?), B64.encode(y.to_vec_padded(32)?)))
}

/// A certificate request for one hostname, and the new key it is for.
fn certificate_request(hostname: &str) -> anyhow::Result<(Vec<u8>, String)> {
    let key = PKey::from_ec_key(new_key()?)?;
    let mut request = X509Req::builder()?;
    request.set_pubkey(&key)?;
    let mut name = X509NameBuilder::new()?;
    // A common name is limited to 64 characters; the name that counts is the SAN.
    if hostname.len() <= 64 {
        name.append_entry_by_nid(Nid::COMMONNAME, hostname)?;
    }
    request.set_subject_name(&name.build())?;
    let mut extensions = Stack::new()?;
    extensions.push(SubjectAlternativeName::new().dns(hostname).build(&request.x509v3_context(None))?)?;
    request.add_extensions(&extensions)?;
    request.sign(&key, MessageDigest::sha256())?;
    Ok((request.build().to_der()?, String::from_utf8(key.private_key_to_pem_pkcs8()?)?))
}

/// The authority's own explanation of a failure, when it gave one.
fn problem(body: &[u8]) -> String {
    let text = match serde_json::from_slice::<Value>(body) {
        Ok(v) => v.get("detail").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| v.to_string()),
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    };
    text.chars().take(300).collect()
}

impl Client {
    async fn connect(http: reqwest::Client, directory_url: &str, key: EcKey<Private>, kid: Option<String>) -> anyhow::Result<Self> {
        let res = http.get(directory_url).send().await.map_err(|e| anyhow::anyhow!("cannot reach the ACME directory {directory_url}: {e}"))?;
        if !res.status().is_success() {
            anyhow::bail!("the ACME directory {directory_url} answered {}", res.status());
        }
        let directory: Directory = res.json().await.map_err(|e| anyhow::anyhow!("{directory_url} is not an ACME directory: {e}"))?;
        Ok(Self { http, directory_url: directory_url.to_string(), directory, key, kid, nonce: tokio::sync::Mutex::new(None) })
    }

    /// Opens an existing account.
    pub async fn with_credentials(http: reqwest::Client, credentials: &Credentials) -> anyhow::Result<Self> {
        let key = EcKey::private_key_from_pem(credentials.key_pem.as_bytes()).map_err(|_| anyhow::anyhow!("the stored ACME account key is not a PEM-encoded EC key"))?;
        Self::connect(http, &credentials.directory_url, key, Some(credentials.kid.clone())).await
    }

    /// Creates an account with a new key.
    pub async fn register(http: reqwest::Client, directory_url: &str, email: &str) -> anyhow::Result<Self> {
        let mut client = Self::connect(http, directory_url, new_key()?, None).await?;
        let reply = client.post(&client.directory.new_account.clone(), Some(&json!({ "termsOfServiceAgreed": true, "contact": [format!("mailto:{email}")] }))).await?;
        client.kid = Some(reply.location.ok_or_else(|| anyhow::anyhow!("the authority did not return an account URL"))?);
        Ok(client)
    }

    pub fn credentials(&self) -> anyhow::Result<Credentials> {
        Ok(Credentials {
            directory_url: self.directory_url.clone(),
            kid: self.kid.clone().ok_or_else(|| anyhow::anyhow!("the account is not registered"))?,
            key_pem: String::from_utf8(self.key.private_key_to_pem()?)?,
        })
    }

    /// The account key's thumbprint (RFC 7638), the second half of every key authorisation.
    fn thumbprint(&self) -> anyhow::Result<String> {
        let (x, y) = jwk(&self.key)?;
        // Exactly these members, in this order, with no whitespace.
        Ok(B64.encode(sha256(format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#).as_bytes())))
    }

    async fn fresh_nonce(&self) -> anyhow::Result<String> {
        let res = self.http.head(&self.directory.new_nonce).send().await?;
        res.headers().get("replay-nonce").and_then(|v| v.to_str().ok()).map(str::to_string).ok_or_else(|| anyhow::anyhow!("the authority returned no nonce"))
    }

    /// One signed request. `None` as payload is "POST-as-GET". A rejected
    /// nonce is replaced and the request sent again, as the protocol expects.
    async fn post(&self, url: &str, payload: Option<&Value>) -> anyhow::Result<Reply> {
        for _ in 0..5 {
            let nonce = match self.nonce.lock().await.take() {
                Some(n) => n,
                None => self.fresh_nonce().await?,
            };
            let protected = match &self.kid {
                Some(kid) => json!({ "alg": "ES256", "kid": kid, "nonce": nonce, "url": url }),
                None => {
                    let (x, y) = jwk(&self.key)?;
                    json!({ "alg": "ES256", "jwk": { "crv": "P-256", "kty": "EC", "x": x, "y": y }, "nonce": nonce, "url": url })
                }
            };
            let protected = B64.encode(protected.to_string());
            let payload = payload.map(|p| B64.encode(p.to_string())).unwrap_or_default();
            let signature = B64.encode(sign(&self.key, format!("{protected}.{payload}").as_bytes())?);
            let body = json!({ "protected": protected, "payload": payload, "signature": signature }).to_string();

            let res = self.http.post(url).header("content-type", "application/jose+json").body(body).send().await?;
            if let Some(next) = res.headers().get("replay-nonce").and_then(|v| v.to_str().ok()) {
                *self.nonce.lock().await = Some(next.to_string());
            }
            let status = res.status();
            let location = res.headers().get("location").and_then(|v| v.to_str().ok()).map(str::to_string);
            let retry_after = res.headers().get("retry-after").and_then(|v| v.to_str().ok()).map(str::to_string);
            let body = res.bytes().await?.to_vec();
            if status == StatusCode::BAD_REQUEST && String::from_utf8_lossy(&body).contains("badNonce") {
                continue;
            }
            if !status.is_success() {
                let detail = problem(&body);
                // Only a refusal that means "not now" carries a time worth waiting for.
                let retry_after = (status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE || detail.contains("rateLimited") || detail.to_ascii_lowercase().contains("too many"))
                    .then(|| parse_retry_after(retry_after.as_deref(), &detail, now_unix()))
                    .flatten();
                return Err(Refused { status, detail, retry_after }.into());
            }
            return Ok(Reply { location, body });
        }
        anyhow::bail!("the authority kept rejecting the request's nonce")
    }

    async fn fetch<T: serde::de::DeserializeOwned>(&self, url: &str) -> anyhow::Result<T> {
        Ok(serde_json::from_slice(&self.post(url, None).await?.body)?)
    }

    /// Polls `url` until `done` returns a value or the time runs out.
    async fn poll<T: serde::de::DeserializeOwned, R>(&self, url: &str, what: &str, done: impl Fn(&T) -> anyhow::Result<Option<R>>) -> anyhow::Result<R> {
        let deadline = Instant::now() + Duration::from_secs(120);
        let mut wait = Duration::from_millis(500);
        loop {
            let doc: T = self.fetch(url).await?;
            if let Some(result) = done(&doc)? {
                return Ok(result);
            }
            if Instant::now() > deadline {
                anyhow::bail!("timed out waiting for {what}");
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_secs(5));
        }
    }

    /// Obtains a certificate for one hostname. Every challenge presented
    /// through `solver` is cleaned up again, whether or not issuance worked.
    pub async fn issue(&self, hostname: &str, dns01: bool, solver: &dyn Solver) -> Result<Issued, Failure> {
        let mut presented = Vec::new();
        let result = self.run_order(hostname, dns01, solver, &mut presented).await;
        for challenge in &presented {
            solver.cleanup(challenge).await;
        }
        result
    }

    async fn run_order(&self, hostname: &str, dns01: bool, solver: &dyn Solver, presented: &mut Vec<Challenge>) -> Result<Issued, Failure> {
        let created = self.post(&self.directory.new_order, Some(&json!({ "identifiers": [{ "type": "dns", "value": hostname }] }))).await.stage("order")?;
        let order_url = created.location.clone().ok_or_else(|| anyhow::anyhow!("the authority did not return an order URL")).stage("order")?;
        let order: Order = serde_json::from_slice(&created.body).stage("order")?;
        let thumbprint = self.thumbprint().stage("order")?;
        let wanted = if dns01 { "dns-01" } else { "http-01" };

        for url in &order.authorizations {
            let authorization: Authorization = self.fetch(url).await.stage("challenge")?;
            if authorization.status == "valid" {
                continue;
            }
            let offered = authorization
                .challenges
                .iter()
                .find(|c| c.kind == wanted)
                .ok_or_else(|| anyhow::anyhow!("the authority offers no {wanted} challenge for {}", authorization.identifier.value))
                .stage("challenge")?;
            let key_authorization = format!("{}.{thumbprint}", offered.token);
            let challenge = if dns01 {
                Challenge::Dns { fqdn: format!("_acme-challenge.{}", authorization.identifier.value), value: B64.encode(sha256(key_authorization.as_bytes())) }
            } else {
                Challenge::Http { token: offered.token.clone(), key_authorization }
            };
            // Recorded first, so a half-finished presentation is still cleaned up.
            presented.push(challenge.clone());
            solver.present(&challenge).await.stage("challenge")?;
            self.post(&offered.url, Some(&json!({}))).await.stage("challenge")?;
            self.poll(url, "the authority to validate the challenge", |a: &Authorization| match a.status.as_str() {
                "valid" => Ok(Some(())),
                "pending" | "processing" => Ok(None),
                other => {
                    let why = a.challenges.iter().find_map(|c| c.error.as_ref()).map(|e| problem(e.to_string().as_bytes())).unwrap_or_default();
                    anyhow::bail!("the authority could not validate {} ({other}): {why}", a.identifier.value)
                }
            })
            .await
            .stage("challenge")?;
        }

        let failed = |o: &Order| anyhow::anyhow!("the order became {}: {}", o.status, o.error.as_ref().map(|e| problem(e.to_string().as_bytes())).unwrap_or_default());
        let finalize_url = self
            .poll(&order_url, "the order to become ready", |o: &Order| match o.status.as_str() {
                "ready" | "valid" => Ok(Some(o.finalize.clone())),
                "pending" | "processing" => Ok(None),
                _ => Err(failed(o)),
            })
            .await
            .stage("order")?;

        let (csr, key_pem) = certificate_request(hostname).stage("finalize")?;
        self.post(&finalize_url, Some(&json!({ "csr": B64.encode(csr) }))).await.stage("finalize")?;
        let certificate_url = self
            .poll(&order_url, "the certificate to be issued", |o: &Order| match (o.status.as_str(), &o.certificate) {
                ("valid", Some(url)) => Ok(Some(url.clone())),
                ("valid" | "ready" | "processing", _) => Ok(None),
                _ => Err(failed(o)),
            })
            .await
            .stage("finalize")?;
        let cert_pem = String::from_utf8(self.post(&certificate_url, None).await.stage("finalize")?.body).stage("finalize")?;
        Ok(Issued { cert_pem, key_pem })
    }
}

// ── DNS-01 through a webhook (spec TLS-5) ────────────────────────────────────

/// Publishes challenge records by calling an operator-supplied endpoint, which
/// covers any DNS host without provider-specific code here.
#[derive(Debug, Clone)]
pub struct DnsWebhook {
    pub url: String,
    /// Signs each request so the endpoint can tell it came from this fleet.
    pub secret: Option<String>,
    /// How long to wait after publishing before the authority is asked to look.
    pub propagation: Duration,
}

/// Lower-case hex HMAC-SHA256 of `body`.
pub fn hmac_hex(secret: &str, body: &[u8]) -> anyhow::Result<String> {
    let key = PKey::hmac(secret.as_bytes())?;
    let mut signer = openssl::sign::Signer::new(MessageDigest::sha256(), &key)?;
    signer.update(body)?;
    Ok(signer.sign_to_vec()?.iter().map(|b| format!("{b:02x}")).collect())
}

impl DnsWebhook {
    async fn call(&self, http: &reqwest::Client, action: &str, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let body = json!({ "action": action, "fqdn": fqdn, "value": value }).to_string();
        let mut request = http.post(&self.url).header("content-type", "application/json").timeout(Duration::from_secs(30));
        if let Some(secret) = &self.secret {
            request = request.header("x-apg-signature", format!("sha256={}", hmac_hex(secret, body.as_bytes())?));
        }
        let res = request.body(body).send().await.map_err(|e| anyhow::anyhow!("the DNS webhook could not be reached: {e}"))?;
        if !res.status().is_success() {
            anyhow::bail!("the DNS webhook answered {} to '{action}'", res.status());
        }
        Ok(())
    }
}

// ── DNS-01 through Cloudflare (spec TLS-5) ───────────────────────────────────

/// Publishes challenge records in a Cloudflare zone, with an API token that
/// may edit DNS in it.
#[derive(Debug, Clone)]
pub struct Cloudflare {
    pub token: String,
    /// The API's address. Only tests point it anywhere else.
    pub api: String,
    pub propagation: Duration,
}

pub const CLOUDFLARE_API: &str = "https://api.cloudflare.com/client/v4";

impl Cloudflare {
    async fn request(&self, http: &reqwest::Client, method: reqwest::Method, path: &str, body: Option<Value>) -> anyhow::Result<Value> {
        let mut request = http.request(method, format!("{}{path}", self.api)).bearer_auth(&self.token).timeout(Duration::from_secs(30));
        if let Some(body) = body {
            request = request.json(&body);
        }
        let res = request.send().await.map_err(|e| anyhow::anyhow!("Cloudflare could not be reached: {e}"))?;
        let status = res.status();
        let answer: Value = res.json().await.map_err(|_| anyhow::anyhow!("Cloudflare answered {status} with something that is not JSON"))?;
        if answer["success"] != true {
            // Its own words, which name the missing permission or the bad token.
            let errors: Vec<String> = answer["errors"].as_array().into_iter().flatten().map(|e| format!("{} ({})", e["message"].as_str().unwrap_or("error"), e["code"])).collect();
            anyhow::bail!("Cloudflare refused the request ({status}): {}", if errors.is_empty() { "no reason given".to_string() } else { errors.join("; ") });
        }
        Ok(answer["result"].clone())
    }

    /// The id of the zone `fqdn` lives in: the longest suffix of the name the token can see.
    async fn zone(&self, http: &reqwest::Client, fqdn: &str) -> anyhow::Result<String> {
        let labels: Vec<&str> = fqdn.trim_end_matches('.').split('.').collect();
        for start in 0..labels.len().saturating_sub(1) {
            let candidate = labels[start..].join(".");
            let found = self.request(http, reqwest::Method::GET, &format!("/zones?name={candidate}"), None).await?;
            if let Some(id) = found.get(0).and_then(|z| z["id"].as_str()) {
                return Ok(id.to_string());
            }
        }
        anyhow::bail!("no Cloudflare zone this token can see holds '{fqdn}'")
    }

    async fn call(&self, http: &reqwest::Client, action: &str, fqdn: &str, value: &str) -> anyhow::Result<()> {
        let zone = self.zone(http, fqdn).await?;
        // A TXT record's content is a quoted string.
        let content = format!("\"{value}\"");
        let existing = self.request(http, reqwest::Method::GET, &format!("/zones/{zone}/dns_records?type=TXT&name={fqdn}"), None).await?;
        let mine: Vec<&str> = existing
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| r["content"].as_str().is_some_and(|c| c == content || c == value))
            .filter_map(|r| r["id"].as_str())
            .collect();
        match action {
            // A wildcard and its base name are validated under one record name
            // with two values, so a record is added beside any other, never replaced.
            "present" if mine.is_empty() => {
                self.request(http, reqwest::Method::POST, &format!("/zones/{zone}/dns_records"), Some(json!({ "type": "TXT", "name": fqdn, "content": content, "ttl": 60 }))).await?;
            }
            "present" => {}
            _ => {
                for id in mine {
                    self.request(http, reqwest::Method::DELETE, &format!("/zones/{zone}/dns_records/{id}"), None).await?;
                }
            }
        }
        Ok(())
    }
}

/// How challenge records get into DNS.
#[derive(Debug, Clone)]
pub enum DnsProvider {
    Webhook(DnsWebhook),
    Cloudflare(Cloudflare),
}

impl DnsProvider {
    /// Publishes (`present`) or removes (`cleanup`) the record `fqdn` with `value`.
    async fn call(&self, http: &reqwest::Client, action: &str, fqdn: &str, value: &str) -> anyhow::Result<()> {
        match self {
            Self::Webhook(hook) => hook.call(http, action, fqdn, value).await,
            Self::Cloudflare(cloudflare) => cloudflare.call(http, action, fqdn, value).await,
        }
    }

    fn propagation(&self) -> Duration {
        match self {
            Self::Webhook(hook) => hook.propagation,
            Self::Cloudflare(cloudflare) => cloudflare.propagation,
        }
    }
}

// ── Coordination with the fleet (spec §8.4) ──────────────────────────────────

/// The control plane's certificate endpoints, as this node calls them.
pub struct Fleet {
    /// Base URL of the data-plane API, without a trailing slash.
    pub base: String,
    pub token: Option<String>,
    pub http: reqwest::Client,
    pub node_id: String,
}

impl Fleet {
    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self.http.request(method, format!("{}{path}", self.base)).timeout(Duration::from_secs(15));
        match &self.token {
            Some(t) => request.bearer_auth(t),
            None => request,
        }
    }

    /// Takes the lease for a hostname. `None` when another node holds it.
    async fn lease(&self, hostname: &str) -> anyhow::Result<Option<String>> {
        let res = self.request(reqwest::Method::POST, "/certs/lease").json(&json!({ "hostname": hostname, "node_id": self.node_id, "ttl_secs": 600 })).send().await?;
        match res.status() {
            StatusCode::CONFLICT => Ok(None),
            s if s.is_success() => {
                let body: Value = res.json().await?;
                Ok(Some(body.get("lease_id").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("the control plane returned no lease id"))?.to_string()))
            }
            s => anyhow::bail!("the control plane answered {s} to the lease request"),
        }
    }

    /// Gives the lease back. A non-zero `hold` keeps it that much longer, so no
    /// other node orders the name before this node's next try is due.
    async fn release(&self, hostname: &str, lease_id: &str, hold: Duration) {
        let _ = self.request(reqwest::Method::POST, "/certs/lease/release").json(&json!({ "hostname": hostname, "lease_id": lease_id, "hold_secs": hold.as_secs() })).send().await;
    }

    async fn publish(&self, hostname: &str, lease_id: &str, issued: &Issued) -> anyhow::Result<()> {
        let res = self
            .request(reqwest::Method::POST, "/certs")
            .json(&json!({ "hostname": hostname, "lease_id": lease_id, "cert_pem": issued.cert_pem, "key_pem": issued.key_pem }))
            .send()
            .await?;
        if !res.status().is_success() {
            anyhow::bail!("the control plane answered {} to the certificate", res.status());
        }
        Ok(())
    }

    /// The fleet's account for this directory, creating it if nobody has yet.
    /// Two nodes racing to register end up sharing whichever was stored first.
    async fn account(&self, http: reqwest::Client, settings: &Settings, email: &str, secrets: &SecretBox) -> anyhow::Result<Client> {
        let aad = format!("acme_account:{}", settings.directory_url);
        let open = |body: Value| -> anyhow::Result<Credentials> {
            let sealed = body.get("credentials_ciphertext").and_then(Value::as_str).ok_or_else(|| anyhow::anyhow!("the control plane returned no account"))?;
            Ok(serde_json::from_slice(&secrets.open(sealed, &aad).map_err(|e| anyhow::anyhow!("the stored ACME account: {e}"))?)?)
        };
        let res = self.request(reqwest::Method::GET, "/acme/account").query(&[("directory_url", settings.directory_url.as_str())]).send().await?;
        if res.status().is_success() {
            return Client::with_credentials(http, &open(res.json().await?)?).await;
        }
        if res.status() != StatusCode::NOT_FOUND {
            anyhow::bail!("the control plane answered {} to the account request", res.status());
        }
        let fresh = Client::register(http.clone(), &settings.directory_url, email).await?;
        let sealed = secrets.seal(&serde_json::to_vec(&fresh.credentials()?)?, &aad);
        let stored = self.request(reqwest::Method::PUT, "/acme/account").json(&json!({ "directory_url": settings.directory_url, "credentials_ciphertext": sealed })).send().await?;
        if !stored.status().is_success() {
            anyhow::bail!("the control plane answered {} when storing the account", stored.status());
        }
        let winner = open(stored.json().await?)?;
        if winner == fresh.credentials()? { Ok(fresh) } else { Client::with_credentials(http, &winner).await }
    }
}

/// The name an issued certificate is stored under; the same names the control
/// plane uses. A wildcard and its parent name are two certificates:
/// `*.example.com` is `acme-wildcard.example.com`, `example.com` is `acme-example.com`.
pub fn certificate_name(hostname: &str) -> String {
    let lower = hostname.to_ascii_lowercase();
    let name = match lower.strip_prefix("*.") {
        Some(parent) => format!("acme-wildcard.{parent}"),
        None => format!("acme-{lower}"),
    };
    name.chars().take(128).collect()
}

/// Certificate coordination through etcd, for a fleet that has no control
/// plane (`APG_CONFIG_SOURCE=etcd`). Any node behind the load balancer may be
/// asked for a challenge, so:
///
/// - the node that orders a name holds `<prefix>acme/leases/<hostname>`,
///   created only if absent, under an etcd lease that ends it if the node dies;
/// - challenges are `acme_challenge` resources, under a lease, which every
///   node receives through its watch; the issuer waits until every live node
///   (`<prefix>nodes/`) reports having applied the revision that wrote it;
/// - the certificate is written as a `certificate` resource whose key is
///   sealed with the fleet's `APG_SECRET_KEY`, which every node then installs;
/// - the ACME account is stored once, sealed, and shared.
pub struct EtcdFleet {
    pub settings: crate::etcd::EtcdSettings,
    pub node_id: String,
    client: tokio::sync::Mutex<Option<etcd_client::Client>>,
}

/// Seconds a lease on a name lasts while its holder works on it.
const ETCD_LEASE_SECS: i64 = 600;
/// Seconds a challenge stays in etcd if the issuer never removes it.
const ETCD_CHALLENGE_SECS: i64 = 900;

impl EtcdFleet {
    pub fn new(settings: crate::etcd::EtcdSettings, node_id: String) -> Self {
        Self { settings, node_id, client: tokio::sync::Mutex::new(None) }
    }

    async fn client(&self) -> anyhow::Result<etcd_client::Client> {
        let mut held = self.client.lock().await;
        if let Some(client) = held.as_ref() {
            return Ok(client.clone());
        }
        let client = self.settings.connect().await?;
        *held = Some(client.clone());
        Ok(client)
    }

    /// Runs one etcd operation; on failure the connection is opened afresh next time.
    async fn with<T, F, Fut>(&self, f: F) -> anyhow::Result<T>
    where
        F: FnOnce(etcd_client::Client) -> Fut,
        Fut: std::future::Future<Output = Result<T, etcd_client::Error>>,
    {
        let client = self.client().await?;
        match f(client).await {
            Ok(v) => Ok(v),
            Err(e) => {
                *self.client.lock().await = None;
                Err(e.into())
            }
        }
    }

    /// Takes the lease for a hostname. `None` when another node holds it.
    async fn lease(&self, hostname: &str) -> anyhow::Result<Option<String>> {
        use etcd_client::{Compare, CompareOp, PutOptions, Txn, TxnOp};
        let lease_id = uuid::Uuid::now_v7().to_string();
        let key = self.settings.acme_lease_key(hostname);
        let value = json!({ "node_id": self.node_id, "lease_id": lease_id }).to_string();
        let granted = self.with(|mut c| async move { c.lease_grant(ETCD_LEASE_SECS, None).await }).await?.id();
        let txn = Txn::new()
            .when(vec![Compare::create_revision(key.clone(), CompareOp::Equal, 0)])
            .and_then(vec![TxnOp::put(key, value, Some(PutOptions::new().with_lease(granted)))]);
        let taken = self.with(|mut c| async move { c.txn(txn).await }).await?.succeeded();
        if !taken {
            let _ = self.with(|mut c| async move { c.lease_revoke(granted).await }).await;
        }
        Ok(taken.then_some(lease_id))
    }

    /// Gives the lease back, if this node still holds it. A non-zero `hold`
    /// keeps it that much longer, so no other node orders the name before
    /// this node's next try is due.
    async fn release(&self, hostname: &str, lease_id: &str, hold: Duration) {
        use etcd_client::{Compare, CompareOp, PutOptions, Txn, TxnOp};
        let key = self.settings.acme_lease_key(hostname);
        let outcome: anyhow::Result<()> = async {
            let found = self.with(|mut c| {
                let key = key.clone();
                async move { c.get(key, None).await }
            })
            .await?;
            let Some(kv) = found.kvs().first() else { return Ok(()) };
            let held: Value = serde_json::from_slice(kv.value()).unwrap_or_default();
            if held.get("lease_id").and_then(Value::as_str) != Some(lease_id) {
                return Ok(());
            }
            // Only if nobody changed it since it was read.
            let unchanged = Compare::mod_revision(key.clone(), CompareOp::Equal, kv.mod_revision());
            let then = if hold.is_zero() {
                TxnOp::delete(key.clone(), None)
            } else {
                let secs = hold.as_secs().clamp(1, 7 * 86_400) as i64;
                let granted = self.with(|mut c| async move { c.lease_grant(secs, None).await }).await?.id();
                TxnOp::put(key.clone(), kv.value().to_vec(), Some(PutOptions::new().with_lease(granted)))
            };
            let txn = Txn::new().when(vec![unchanged]).and_then(vec![then]);
            self.with(|mut c| async move { c.txn(txn).await }).await?;
            Ok(())
        }
        .await;
        if let Err(e) = outcome {
            tracing::warn!(%hostname, error = %e, "the certificate lease could not be given back; it ends with its etcd lease");
        }
    }

    /// Writes the certificate where every node installs it from, then gives the lease back.
    async fn publish(&self, gateway: &Gateway, secrets: &SecretBox, hostname: &str, lease_id: &str, issued: &Issued) -> anyhow::Result<()> {
        let id = certificate_name(hostname);
        let snapshot = gateway.snapshot();
        let bare = hostname.trim_start_matches("*.");
        // The certificate belongs to the workspace that owns the name; a base domain's wildcard to the system workspace.
        let workspace = snapshot.host_owner(&hostname.to_ascii_lowercase()).or_else(|| snapshot.host_owner(bare)).or_else(|| snapshot.system_workspace()).map(str::to_string);
        let data = json!({
            "name": id,
            "cert_pem": issued.cert_pem,
            "key_ciphertext": secrets.seal(issued.key_pem.as_bytes(), &format!("certificate:{id}")),
            "source": "acme",
        });
        let key = self.settings.resource_key("certificate", &id);
        let value = crate::etcd::resource_value(workspace.as_deref(), &data);
        self.with(|mut c| async move { c.put(key, value, None).await }).await?;
        self.release(hostname, lease_id, Duration::ZERO).await;
        Ok(())
    }

    /// Publishes an HTTP-01 answer to every node. Returns the etcd revision that wrote it.
    async fn present(&self, token: &str, key_authorization: &str) -> anyhow::Result<u64> {
        use etcd_client::PutOptions;
        let expires = crate::source_api::chrono_now_plus(ETCD_CHALLENGE_SECS as u64);
        let granted = self.with(|mut c| async move { c.lease_grant(ETCD_CHALLENGE_SECS, None).await }).await?.id();
        let key = self.settings.resource_key("acme_challenge", token);
        let value = crate::etcd::resource_value(None, &json!({ "token": token, "key_authorization": key_authorization, "expires_at": expires }));
        let put = self.with(|mut c| async move { c.put(key, value, Some(PutOptions::new().with_lease(granted))).await }).await?;
        put.header().map(|h| h.revision().max(0) as u64).ok_or_else(|| anyhow::anyhow!("etcd answered without a revision"))
    }

    async fn withdraw(&self, token: &str) {
        let key = self.settings.resource_key("acme_challenge", token);
        let _ = self.with(|mut c| async move { c.delete(key, None).await }).await;
    }

    /// True when every live node has applied revision `seq`.
    async fn every_node_applied(&self, seq: u64) -> anyhow::Result<bool> {
        let mut client = self.client().await?;
        let applied = crate::source_etcd::applied_by_node(&mut client, &self.settings).await?;
        Ok(applied.iter().all(|(_, at)| *at >= seq))
    }

    /// The fleet's account for this directory, creating it if nobody has yet.
    /// Two nodes racing to register end up sharing whichever was stored first.
    async fn account(&self, http: reqwest::Client, settings: &Settings, email: &str, secrets: &SecretBox) -> anyhow::Result<Client> {
        use etcd_client::{Compare, CompareOp, Txn, TxnOp};
        let aad = format!("acme_account:{}", settings.directory_url);
        let key = self.settings.acme_account_key(&settings.directory_url);
        let stored = || {
            let key = key.clone();
            async move { self.with(|mut c| async move { c.get(key, None).await }).await }
        };
        let open = |sealed: &[u8]| -> anyhow::Result<Credentials> {
            let sealed = std::str::from_utf8(sealed)?;
            Ok(serde_json::from_slice(&secrets.open(sealed, &aad).map_err(|e| anyhow::anyhow!("the stored ACME account: {e}"))?)?)
        };
        if let Some(kv) = stored().await?.kvs().first() {
            return Client::with_credentials(http, &open(kv.value())?).await;
        }
        let fresh = Client::register(http.clone(), &settings.directory_url, email).await?;
        let sealed = secrets.seal(&serde_json::to_vec(&fresh.credentials()?)?, &aad);
        let txn = Txn::new().when(vec![Compare::create_revision(key.clone(), CompareOp::Equal, 0)]).and_then(vec![TxnOp::put(key.clone(), sealed, None)]);
        self.with(|mut c| async move { c.txn(txn).await }).await?;
        let winner = stored().await?;
        let winner = open(winner.kvs().first().ok_or_else(|| anyhow::anyhow!("the ACME account vanished from etcd"))?.value())?;
        if winner == fresh.credentials()? { Ok(fresh) } else { Client::with_credentials(http, &winner).await }
    }
}

/// Where issuance state lives and who else has to know about a challenge.
pub enum Coordination {
    /// File mode: this node alone (spec TLS-12).
    Local { data_dir: PathBuf },
    Fleet(Fleet),
    /// No control plane, a fleet sharing one etcd.
    Etcd(Box<EtcdFleet>),
}

impl Coordination {
    fn is_fleet(&self) -> bool {
        !matches!(self, Self::Local { .. })
    }
}

/// Waits until this node and every other live node hold what was written at `seq`.
async fn wait_for_fleet<F, Fut>(gateway: &Gateway, seq: u64, every_node_applied: F) -> anyhow::Result<()>
where
    F: Fn(u64) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<bool>>,
{
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        if gateway.applied_seq() >= seq && every_node_applied(seq).await? {
            return Ok(());
        }
        if Instant::now() > deadline {
            anyhow::bail!("not every node received the challenge within 90 seconds");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

struct ManagerSolver<'a> {
    manager: &'a Manager,
}

#[async_trait]
impl Solver for ManagerSolver<'_> {
    async fn present(&self, challenge: &Challenge) -> anyhow::Result<()> {
        let m = self.manager;
        match (challenge, &m.coordination) {
            (Challenge::Dns { fqdn, value }, _) => {
                let dns = m.settings.dns.as_ref().ok_or_else(|| anyhow::anyhow!("no DNS provider is configured"))?;
                dns.call(&m.http, "present", fqdn, value).await?;
                tokio::time::sleep(dns.propagation()).await;
                Ok(())
            }
            (Challenge::Http { token, key_authorization }, Coordination::Local { .. }) => {
                m.gateway.set_local_challenge(token, Some(key_authorization));
                Ok(())
            }
            (Challenge::Http { token, key_authorization }, Coordination::Fleet(fleet)) => {
                // The authority may reach any node, so every node must hold the
                // answer before it is asked to look (spec TLS-10).
                let res = fleet.request(reqwest::Method::POST, "/acme/challenges").json(&json!({ "token": token, "key_authorization": key_authorization, "ttl_secs": 900 })).send().await?;
                if !res.status().is_success() {
                    anyhow::bail!("the control plane answered {} to the challenge", res.status());
                }
                let seq = res.json::<Value>().await?.get("seq").and_then(Value::as_u64).ok_or_else(|| anyhow::anyhow!("the control plane returned no sequence number for the challenge"))?;
                wait_for_fleet(&m.gateway, seq, |seq| fleet.every_node_applied(seq)).await
            }
            (Challenge::Http { token, key_authorization }, Coordination::Etcd(fleet)) => {
                let seq = fleet.present(token, key_authorization).await?;
                wait_for_fleet(&m.gateway, seq, |seq| fleet.every_node_applied(seq)).await
            }
        }
    }

    async fn cleanup(&self, challenge: &Challenge) {
        let m = self.manager;
        match (challenge, &m.coordination) {
            (Challenge::Dns { fqdn, value }, _) => {
                if let Some(dns) = &m.settings.dns
                    && let Err(e) = dns.call(&m.http, "cleanup", fqdn, value).await
                {
                    tracing::warn!(%fqdn, error = %e, "the challenge record was not removed");
                }
            }
            (Challenge::Http { token, .. }, Coordination::Local { .. }) => m.gateway.set_local_challenge(token, None),
            (Challenge::Http { token, .. }, Coordination::Fleet(fleet)) => {
                let _ = fleet.request(reqwest::Method::DELETE, &format!("/acme/challenges/{token}")).send().await;
            }
            (Challenge::Http { token, .. }, Coordination::Etcd(fleet)) => fleet.withdraw(token).await,
        }
    }
}

impl Fleet {
    async fn every_node_applied(&self, seq: u64) -> anyhow::Result<bool> {
        let res = self.request(reqwest::Method::GET, "/nodes/applied").send().await?;
        if !res.status().is_success() {
            anyhow::bail!("the control plane answered {} when asked what nodes have applied", res.status());
        }
        let body: Value = res.json().await?;
        // No live node is known to the control plane yet: this node's own state decides.
        Ok(body.get("min_applied_seq").and_then(Value::as_u64).is_none_or(|min| min >= seq))
    }
}

// ── Deciding what to issue, and when ─────────────────────────────────────────

/// Process-level ACME settings (spec TLS-8, Appendix B).
#[derive(Debug, Clone)]
pub struct Settings {
    pub email: Option<String>,
    pub directory_url: String,
    /// Test mode: do not verify the directory's TLS certificate.
    pub insecure_directory: bool,
    /// How DNS challenge records are published; without one, names that need a DNS challenge get no certificate.
    pub dns: Option<DnsProvider>,
}

pub const LETS_ENCRYPT: &str = "https://acme-v02.api.letsencrypt.org/directory";

impl Default for Settings {
    fn default() -> Self {
        Self { email: None, directory_url: LETS_ENCRYPT.to_string(), insecure_directory: false, dns: None }
    }
}

/// True when a name has no certificate or one that expires within the renewal window.
pub fn needs_certificate(not_after: Option<i64>, now: i64) -> bool {
    not_after.is_none_or(|expires| expires - now < RENEW_BEFORE_SECS)
}

/// The wait before the next try after `failures` consecutive failures.
pub fn backoff(failures: u32) -> Duration {
    BACKOFF_FIRST.saturating_mul(1u32 << failures.saturating_sub(1).min(16)).min(BACKOFF_MAX)
}

/// The wait after a failure: the backoff, or longer when the authority said
/// when to come back. Ordering before then only spends more of a rate limit.
pub fn wait_after(failures: u32, retry_after: Option<i64>, now: i64) -> Duration {
    let told = retry_after.map_or(Duration::ZERO, |at| Duration::from_secs((at - now).max(0) as u64 + 60).min(RETRY_AFTER_MAX));
    backoff(failures).max(told)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn file_name(hostname: &str) -> String {
    hostname.replace('*', "_wildcard").chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect()
}

/// Writes a file only its owner can read.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents)
}

pub struct Manager {
    pub settings: Settings,
    pub gateway: Arc<Gateway>,
    pub tls: Arc<TlsStore>,
    pub secrets: Option<Arc<SecretBox>>,
    pub coordination: Coordination,
    http: reqwest::Client,
}

impl Manager {
    pub fn new(settings: Settings, gateway: Arc<Gateway>, tls: Arc<TlsStore>, secrets: Option<Arc<SecretBox>>, coordination: Coordination) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("valkv-apg/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .danger_accept_invalid_certs(settings.insecure_directory)
            .build()?;
        Ok(Self { settings, gateway, tls, secrets, coordination, http })
    }

    /// Seals a value for local storage when a secret key is configured.
    fn seal_local(&self, plain: &[u8], aad: &str) -> Vec<u8> {
        match &self.secrets {
            Some(secrets) => secrets.seal(plain, aad).into_bytes(),
            None => plain.to_vec(),
        }
    }

    fn open_local(&self, stored: &[u8], aad: &str) -> anyhow::Result<Vec<u8>> {
        if !stored.starts_with(b"v1:") {
            return Ok(stored.to_vec());
        }
        let secrets = self.secrets.as_ref().ok_or_else(|| anyhow::anyhow!("the file is sealed and APG_SECRET_KEY is not set"))?;
        secrets.open(std::str::from_utf8(stored)?, aad).map_err(|e| anyhow::anyhow!(e))
    }

    /// Installs the certificates this node issued in earlier runs (file mode).
    pub fn load_issued(&self) -> usize {
        let Coordination::Local { data_dir } = &self.coordination else { return 0 };
        let Ok(entries) = std::fs::read_dir(data_dir.join("acme").join("certs")) else { return 0 };
        let mut loaded = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
            let outcome = std::fs::read(&path)
                .map_err(anyhow::Error::from)
                .and_then(|stored| self.open_local(&stored, &format!("acme_certificate:{name}")))
                .and_then(|plain| Ok(serde_json::from_slice::<Value>(&plain)?))
                .and_then(|doc| {
                    let part = |k: &str| doc.get(k).and_then(Value::as_str).map(|s| s.as_bytes().to_vec()).ok_or_else(|| anyhow::anyhow!("missing {k}"));
                    CertPair::new(part("cert_pem")?, part("key_pem")?).map_err(|e| anyhow::anyhow!(e))
                })
                .and_then(|pair| self.tls.add_issued(pair).map_err(|e| anyhow::anyhow!(e)));
            match outcome {
                Ok(()) => loaded += 1,
                Err(e) => tracing::error!(file = %path.display(), error = %e, "a stored certificate could not be loaded"),
            }
        }
        loaded
    }

    async fn local_account(&self, data_dir: &Path, email: &str) -> anyhow::Result<Client> {
        let path = data_dir.join("acme").join("account.json");
        let aad = format!("acme_account:{}", self.settings.directory_url);
        if let Ok(stored) = std::fs::read(&path) {
            let credentials: Credentials = serde_json::from_slice(&self.open_local(&stored, &aad)?)?;
            // An account belongs to one authority; a changed directory needs a new one.
            if credentials.directory_url == self.settings.directory_url {
                return Client::with_credentials(self.http.clone(), &credentials).await;
            }
        }
        let client = Client::register(self.http.clone(), &self.settings.directory_url, email).await?;
        write_private(&path, &self.seal_local(&serde_json::to_vec(&client.credentials()?)?, &aad))?;
        Ok(client)
    }

    /// Why nothing can be issued at all right now, if that is the case.
    fn blocked(&self) -> Option<&'static str> {
        if self.settings.email.is_none() {
            return Some("APG_ACME_EMAIL is not set");
        }
        // Keys travel to the other nodes sealed with the fleet's key.
        if self.coordination.is_fleet() && self.secrets.is_none() {
            return Some("APG_SECRET_KEY is not set on this node");
        }
        None
    }

    /// Obtains a certificate for one hostname. `Ok(false)` means another node
    /// is doing it. `failures` counts this attempt, should it fail.
    async fn obtain(&self, host: &AcmeHost, failures: u32) -> Result<bool, Failure> {
        let email = self.settings.email.clone().unwrap_or_default();
        if host.dns01 && self.settings.dns.is_none() {
            return Err(Failure { reason: "config", error: anyhow::anyhow!("the name needs a DNS challenge and no DNS provider is configured (APG_ACME_DNS_PROVIDER)") });
        }
        let solver = ManagerSolver { manager: self };
        match &self.coordination {
            Coordination::Local { data_dir } => {
                let client = self.local_account(data_dir, &email).await.stage("account")?;
                let issued = client.issue(&host.hostname, host.dns01, &solver).await?;
                let pair = CertPair::new(issued.cert_pem.clone().into_bytes(), issued.key_pem.clone().into_bytes()).map_err(|e| anyhow::anyhow!(e)).stage("install")?;
                let name = file_name(&host.hostname);
                let stored = self.seal_local(json!({ "cert_pem": issued.cert_pem, "key_pem": issued.key_pem }).to_string().as_bytes(), &format!("acme_certificate:{name}"));
                write_private(&data_dir.join("acme").join("certs").join(format!("{name}.json")), &stored).stage("install")?;
                self.tls.add_issued(pair).map_err(|e| anyhow::anyhow!(e)).stage("install")?;
                Ok(true)
            }
            Coordination::Fleet(fleet) => {
                let Some(lease) = fleet.lease(&host.hostname).await.stage("lease")? else { return Ok(false) };
                let secrets = self.secrets.as_ref().expect("checked by blocked()");
                let attempt = async {
                    let client = fleet.account(self.http.clone(), &self.settings, &email, secrets).await.stage("account")?;
                    let issued = client.issue(&host.hostname, host.dns01, &solver).await?;
                    // The control plane seals the key and sends the certificate to every node, this one included.
                    fleet.publish(&host.hostname, &lease, &issued).await.stage("publish")
                };
                let result = attempt.await;
                if let Err(failure) = &result {
                    // Held for as long as this node will wait, so the backoff is the fleet's, not just this node's.
                    fleet.release(&host.hostname, &lease, wait_after(failures, failure.retry_after(), now_unix())).await;
                }
                result.map(|()| true)
            }
            Coordination::Etcd(fleet) => {
                let Some(lease) = fleet.lease(&host.hostname).await.stage("lease")? else { return Ok(false) };
                let secrets = self.secrets.as_ref().expect("checked by blocked()");
                let attempt = async {
                    let client = fleet.account(self.http.clone(), &self.settings, &email, secrets).await.stage("account")?;
                    let issued = client.issue(&host.hostname, host.dns01, &solver).await?;
                    // Every node, this one included, installs it from its watch.
                    fleet.publish(&self.gateway, secrets, &host.hostname, &lease, &issued).await.stage("publish")
                };
                let result = attempt.await;
                if let Err(failure) = &result {
                    fleet.release(&host.hostname, &lease, wait_after(failures, failure.retry_after(), now_unix())).await;
                }
                result.map(|()| true)
            }
        }
    }

    /// Runs for the life of the node.
    pub async fn run(self) {
        let loaded = self.load_issued();
        if loaded > 0 {
            tracing::info!(certificates = loaded, "certificates issued earlier were loaded from the data directory");
        }
        // Hostname to (consecutive failures, earliest next try).
        let mut retry: HashMap<String, (u32, Instant)> = HashMap::new();
        let mut complaint: Option<Vec<String>> = None;
        let mut warned_single_node = false;
        loop {
            let wanted = self.gateway.snapshot().acme_hosts().to_vec();
            self.tls.export_expiry();
            retry.retain(|hostname, _| wanted.iter().any(|w| &w.hostname == hostname));
            let now = now_unix();
            let due: Vec<&AcmeHost> = wanted
                .iter()
                .filter(|h| needs_certificate(self.tls.not_after(&h.hostname), now) && retry.get(&h.hostname).is_none_or(|(_, at)| Instant::now() >= *at))
                .collect();

            if !wanted.is_empty() && matches!(self.coordination, Coordination::Local { .. }) && !warned_single_node {
                warned_single_node = true;
                tracing::warn!("ACME in file mode works on one node only: nothing shares challenges or certificates between nodes. Use a control plane, or manual certificates, for a fleet.");
            }

            if let Some(why) = self.blocked().filter(|_| !due.is_empty()) {
                // Said once per set of names, not on every pass.
                let names: Vec<String> = due.iter().map(|h| h.hostname.clone()).collect();
                if complaint.as_ref() != Some(&names) {
                    metrics::ACME_FAILURES.with_label_values(&["config"]).inc();
                    tracing::error!(reason = why, hostnames = ?names, "certificates cannot be requested; handshakes for these names get the fallback certificate");
                    complaint = Some(names);
                }
            } else {
                complaint = None;
                for host in due {
                    // An earlier name in this pass may have taken minutes; skip a name
                    // deleted meanwhile, or one another node has covered.
                    let current = self.gateway.snapshot();
                    if !current.acme_hosts().iter().any(|h| h.hostname == host.hostname) || !needs_certificate(self.tls.not_after(&host.hostname), now_unix()) {
                        continue;
                    }
                    let failures = retry.get(&host.hostname).map_or(0, |(n, _)| *n) + 1;
                    match self.obtain(host, failures).await {
                        Ok(true) => {
                            metrics::ACME_ISSUANCES.inc();
                            tracing::info!(hostname = %host.hostname, "certificate issued");
                            // From a fleet the certificate comes back through the config source; give it a moment.
                            retry.insert(host.hostname.clone(), (0, Instant::now() + Duration::from_secs(30)));
                        }
                        Ok(false) => {
                            tracing::debug!(hostname = %host.hostname, "another node is obtaining this certificate");
                            retry.insert(host.hostname.clone(), (0, Instant::now() + Duration::from_secs(20)));
                        }
                        Err(failure) => {
                            let wait = wait_after(failures, failure.retry_after(), now_unix());
                            metrics::ACME_FAILURES.with_label_values(&[failure.reason]).inc();
                            tracing::warn!(hostname = %host.hostname, reason = failure.reason, error = %failure.error, retry_in_secs = wait.as_secs(), "certificate request failed; the fallback certificate is served meanwhile");
                            retry.insert(host.hostname.clone(), (failures, Instant::now() + wait));
                        }
                    }
                }
            }

            // Wake for a configuration change, a due retry, or the periodic renewal check.
            let next_retry = retry.values().map(|(_, at)| at.saturating_duration_since(Instant::now())).min().unwrap_or(Duration::from_secs(3600));
            let periodic = Duration::from_secs(3300 + random() % 600);
            tokio::select! {
                _ = self.gateway.changed.notified() => tokio::time::sleep(Duration::from_millis(500)).await,
                _ = tokio::time::sleep(next_retry.min(periodic).max(Duration::from_secs(1))) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // spec TLS-6
    #[test]
    fn a_certificate_is_wanted_when_missing_or_inside_the_renewal_window() {
        let now = 1_800_000_000;
        assert!(needs_certificate(None, now));
        assert!(needs_certificate(Some(now - 1), now), "expired");
        assert!(needs_certificate(Some(now + 29 * 86_400), now));
        assert!(!needs_certificate(Some(now + 31 * 86_400), now));
    }

    // spec TLS-7
    #[test]
    fn retries_back_off_from_a_minute_to_six_hours() {
        assert_eq!(backoff(1), Duration::from_secs(60));
        assert_eq!(backoff(2), Duration::from_secs(120));
        assert_eq!(backoff(5), Duration::from_secs(960));
        assert_eq!(backoff(10), Duration::from_secs(6 * 3600));
        assert_eq!(backoff(1000), Duration::from_secs(6 * 3600));
    }

    #[test]
    fn the_authoritys_retry_after_is_read_from_the_header_or_the_detail() {
        let now = 1_800_000_000;
        assert_eq!(parse_retry_after(Some("120"), "", now), Some(now + 120));
        // 2026-11-16 05:36:27 UTC
        let at = 1_794_807_387;
        assert_eq!(parse_retry_after(Some("Mon, 16 Nov 2026 05:36:27 GMT"), "", now), Some(at));
        let detail = "too many certificates (5) already issued for this exact set of identifiers in the last 168h0m0s, retry after 2026-11-16 05:36:27 UTC: see https://letsencrypt.org/docs/rate-limits/";
        assert_eq!(parse_retry_after(None, detail, now), Some(at));
        assert_eq!(parse_retry_after(Some("garbage"), detail, now), Some(at), "a header that cannot be read falls back to the detail");
        assert_eq!(parse_retry_after(None, "too many certificates", now), None);
        assert_eq!(parse_retry_after(None, "retry after soon", now), None);
    }

    #[test]
    fn a_failure_waits_until_the_authority_said_to_come_back() {
        let now = 1_800_000_000;
        assert_eq!(wait_after(1, None, now), Duration::from_secs(60));
        assert_eq!(wait_after(1, Some(now + 2 * 86_400), now), Duration::from_secs(2 * 86_400 + 60));
        assert_eq!(wait_after(10, Some(now + 10), now), Duration::from_secs(6 * 3600), "a nearer time does not shorten the backoff");
        assert_eq!(wait_after(1, Some(now + 365 * 86_400), now), RETRY_AFTER_MAX, "bounded");

        let refused = Failure { reason: "order", error: Refused { status: StatusCode::TOO_MANY_REQUESTS, detail: "x".into(), retry_after: Some(now + 5) }.into() };
        assert_eq!(refused.retry_after(), Some(now + 5));
        assert!(refused.error.to_string().starts_with("the authority answered 429 Too Many Requests: x"));
        assert_eq!(Failure { reason: "order", error: anyhow::anyhow!("other") }.retry_after(), None);
    }

    #[test]
    fn signatures_and_thumbprints_follow_the_jose_forms() {
        let key = new_key().unwrap();
        let signature = sign(&key, b"protected.payload").unwrap();
        assert_eq!(signature.len(), 64, "r and s, 32 bytes each");
        let parsed = EcdsaSig::from_private_components(BigNum::from_slice(&signature[..32]).unwrap(), BigNum::from_slice(&signature[32..]).unwrap()).unwrap();
        assert!(parsed.verify(&sha256(b"protected.payload"), &key).unwrap());
        assert!(!parsed.verify(&sha256(b"something else"), &key).unwrap());

        let (x, y) = jwk(&key).unwrap();
        assert_eq!((B64.decode(&x).unwrap().len(), B64.decode(&y).unwrap().len()), (32, 32));
        assert!(!x.contains('=') && !x.contains('+') && !x.contains('/'), "URL-safe, unpadded");
    }

    #[test]
    fn a_certificate_request_names_the_host_and_is_signed_by_its_new_key() {
        let (der, key_pem) = certificate_request("shop.example.com").unwrap();
        let request = X509Req::from_der(&der).unwrap();
        let key = PKey::private_key_from_pem(key_pem.as_bytes()).unwrap();
        assert!(request.verify(&key).unwrap());
        assert!(key_pem.starts_with("-----BEGIN PRIVATE KEY-----"), "PKCS#8, which the control plane accepts");
        let text = String::from_utf8_lossy(&request.to_text().unwrap()).into_owned();
        assert!(text.contains("DNS:shop.example.com"), "{text}");
        // A wildcard and a name too long for a common name still work.
        assert!(certificate_request("*.apps.example.com").is_ok());
        assert!(certificate_request(&format!("{}.example.com", "a".repeat(60))).is_ok());
        // Each request gets its own key.
        assert_ne!(certificate_request("shop.example.com").unwrap().1, key_pem);
    }

    #[test]
    fn problems_from_the_authority_are_summarised() {
        assert_eq!(problem(br#"{"type":"urn:ietf:params:acme:error:rateLimited","detail":"too many certificates"}"#), "too many certificates");
        assert_eq!(problem(b"plain text"), "plain text");
        assert_eq!(problem("x".repeat(1000).as_bytes()).len(), 300);
    }

    #[test]
    fn stored_file_names_are_safe() {
        assert_eq!(file_name("shop.example.com"), "shop.example.com");
        assert_eq!(file_name("*.apps.example.com"), "_wildcard.apps.example.com");
        assert_eq!(file_name("../../etc/passwd"), ".._.._etc_passwd");
    }

    // spec TLS-5
    #[tokio::test]
    async fn the_dns_webhook_is_called_with_a_signature_the_endpoint_can_check() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let mut seen = Vec::new();
            loop {
                let n = socket.read(&mut buf).await.unwrap();
                seen.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&seen).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n")
                    && body.ends_with('}')
                {
                    socket.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n").await.unwrap();
                    return (head.to_ascii_lowercase(), body.to_string());
                }
            }
        });
        let hook = DnsWebhook { url: format!("http://{addr}/dns"), secret: Some("s3cret".into()), propagation: Duration::ZERO };
        hook.call(&reqwest::Client::new(), "present", "_acme-challenge.example.com", "abc123").await.unwrap();
        let (head, body) = received.await.unwrap();
        let sent: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(sent, json!({ "action": "present", "fqdn": "_acme-challenge.example.com", "value": "abc123" }));
        let expected = hmac_hex("s3cret", body.as_bytes()).unwrap();
        assert!(head.contains(&format!("x-apg-signature: sha256={expected}")), "{head}");
        assert_eq!(expected.len(), 64);
        // RFC 4231 test case 2.
        assert_eq!(hmac_hex("Jefe", b"what do ya want for nothing?").unwrap(), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    /// A stand-in for Cloudflare's API: answers each request from `answer` and records it.
    async fn fake_cloudflare(answer: fn(&str) -> String) -> (String, Arc<parking_lot::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let mut buf = vec![0u8; 8192];
                let mut request = Vec::new();
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    request.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    let length: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0))).unwrap_or(0);
                    if body.len() < length && n > 0 {
                        continue;
                    }
                    let line = format!("{} {}", head.lines().next().unwrap_or("").trim_end_matches(" HTTP/1.1"), body);
                    assert!(head.to_ascii_lowercase().contains("authorization: bearer cf-token"), "{head}");
                    let reply = answer(&line);
                    log.lock().push(line);
                    let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await;
                    break;
                }
            }
        });
        (format!("http://{addr}"), seen)
    }

    // spec TLS-5
    #[tokio::test]
    async fn cloudflare_finds_the_zone_adds_the_record_beside_others_and_removes_only_its_own() {
        let (api, seen) = fake_cloudflare(|line| {
            if line.starts_with("GET /zones?name=_acme-challenge.shop.example.com") || line.starts_with("GET /zones?name=shop.example.com") {
                json!({ "success": true, "result": [] }).to_string()
            } else if line.starts_with("GET /zones?name=example.com") {
                json!({ "success": true, "result": [{ "id": "zone1" }] }).to_string()
            } else if line.starts_with("GET /zones/zone1/dns_records") {
                // Someone else's record under the same name, and this node's from an earlier order.
                json!({ "success": true, "result": [{ "id": "other", "content": "\"another-value\"" }, { "id": "mine", "content": "\"old-value\"" }] }).to_string()
            } else {
                json!({ "success": true, "result": {} }).to_string()
            }
        })
        .await;
        let provider = DnsProvider::Cloudflare(Cloudflare { token: "cf-token".into(), api, propagation: Duration::ZERO });
        let http = reqwest::Client::new();
        let name = "_acme-challenge.shop.example.com";

        provider.call(&http, "present", name, "new-value").await.unwrap();
        let calls = std::mem::take(&mut *seen.lock());
        assert_eq!(calls.iter().filter(|c| c.starts_with("GET /zones?name=")).count(), 3, "the zone is found by walking up the name: {calls:?}");
        let created = calls.iter().find(|c| c.starts_with("POST /zones/zone1/dns_records")).expect("a record is created");
        let body: Value = serde_json::from_str(created.split_once(' ').unwrap().1.split_once(' ').unwrap().1).unwrap();
        assert_eq!(body, json!({ "type": "TXT", "name": name, "content": "\"new-value\"", "ttl": 60 }));
        assert!(!calls.iter().any(|c| c.starts_with("DELETE")), "presenting never removes a record");

        // Already there (a retry): nothing is created twice.
        provider.call(&http, "present", name, "old-value").await.unwrap();
        assert!(!std::mem::take(&mut *seen.lock()).iter().any(|c| c.starts_with("POST")));

        // Cleaning up removes this value's record and leaves the other alone.
        provider.call(&http, "cleanup", name, "old-value").await.unwrap();
        let calls = std::mem::take(&mut *seen.lock());
        let deleted: Vec<&String> = calls.iter().filter(|c| c.starts_with("DELETE")).collect();
        assert_eq!(deleted.len(), 1);
        assert!(deleted[0].starts_with("DELETE /zones/zone1/dns_records/mine"), "{deleted:?}");
    }

    #[tokio::test]
    async fn cloudflare_failures_say_what_cloudflare_said() {
        let (api, _) = fake_cloudflare(|_| json!({ "success": false, "errors": [{ "code": 10000, "message": "Authentication error" }], "result": null }).to_string()).await;
        let provider = DnsProvider::Cloudflare(Cloudflare { token: "cf-token".into(), api, propagation: Duration::ZERO });
        let err = provider.call(&reqwest::Client::new(), "present", "_acme-challenge.example.com", "v").await.unwrap_err().to_string();
        assert!(err.contains("Authentication error (10000)"), "{err}");

        let (api, _) = fake_cloudflare(|_| json!({ "success": true, "result": [] }).to_string()).await;
        let provider = DnsProvider::Cloudflare(Cloudflare { token: "cf-token".into(), api, propagation: Duration::ZERO });
        let err = provider.call(&reqwest::Client::new(), "present", "_acme-challenge.example.com", "v").await.unwrap_err().to_string();
        assert!(err.contains("no Cloudflare zone"), "{err}");
    }

    #[test]
    fn local_state_is_sealed_when_a_secret_key_is_set_and_plain_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::new("n".into(), "file", 30);
        let tls = Arc::new(TlsStore::new(None).unwrap());
        let secrets = Arc::new(SecretBox::from_base64("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", None).unwrap());
        let sealed = Manager::new(Settings::default(), gateway.clone(), tls.clone(), Some(secrets), Coordination::Local { data_dir: dir.path().to_path_buf() }).unwrap();
        let plain = Manager::new(Settings::default(), gateway, tls.clone(), None, Coordination::Local { data_dir: dir.path().to_path_buf() }).unwrap();

        let stored = sealed.seal_local(b"key material", "x");
        assert!(stored.starts_with(b"v1:") && !String::from_utf8_lossy(&stored).contains("key material"));
        assert_eq!(sealed.open_local(&stored, "x").unwrap(), b"key material");
        assert!(plain.open_local(&stored, "x").unwrap_err().to_string().contains("APG_SECRET_KEY"));
        assert_eq!(plain.open_local(&plain.seal_local(b"key material", "x"), "x").unwrap(), b"key material");

        // A certificate stored by an earlier run is served again after a restart.
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["kept.example.com".to_string()]).unwrap().self_signed(&key).unwrap();
        let doc = json!({ "cert_pem": cert.pem(), "key_pem": key.serialize_pem() }).to_string();
        write_private(&dir.path().join("acme/certs/kept.example.com.json"), &sealed.seal_local(doc.as_bytes(), "acme_certificate:kept.example.com")).unwrap();
        write_private(&dir.path().join("acme/certs/broken.json"), b"not json").unwrap();
        assert_eq!(sealed.load_issued(), 1);
        assert!(tls.covers("kept.example.com"));
        assert_eq!(sealed.blocked(), Some("APG_ACME_EMAIL is not set"));
    }

    /// The etcd fleet's primitives against a real etcd (see `source_etcd::tests`).
    #[tokio::test]
    async fn an_etcd_fleet_shares_one_lease_per_name_and_publishes_through_resources() {
        use crate::source_etcd::tests::{endpoint, settings};
        let Some(endpoint) = endpoint() else { return };
        let s = settings(&endpoint, "acme");
        let (a, b) = (EtcdFleet::new(s.clone(), "a".into()), EtcdFleet::new(s.clone(), "b".into()));
        let mut client = s.connect().await.unwrap();

        // One node at a time orders a name.
        let lease = a.lease("api.example.com").await.unwrap().expect("a takes the free lease");
        assert!(b.lease("api.example.com").await.unwrap().is_none(), "b is kept out while a holds it");
        assert!(b.lease("other.example.com").await.unwrap().is_some(), "leases are per name");
        // Releasing someone else's lease does nothing.
        b.release("api.example.com", "not-the-lease", Duration::ZERO).await;
        assert!(b.lease("api.example.com").await.unwrap().is_none());
        // A hold keeps others out until the next try is due.
        a.release("api.example.com", &lease, Duration::from_secs(60)).await;
        assert!(b.lease("api.example.com").await.unwrap().is_none(), "held after a failure");
        let lease = a.lease("ws.example.com").await.unwrap().unwrap();
        a.release("ws.example.com", &lease, Duration::ZERO).await;
        assert!(b.lease("ws.example.com").await.unwrap().is_some(), "free after a plain release");

        // HTTP-01 answers are resources every node applies, withdrawn after.
        let revision = a.present("tok", "tok.thumb").await.unwrap();
        assert!(revision > 0);
        let stored = client.get(s.resource_key("acme_challenge", "tok"), None).await.unwrap();
        let kv = stored.kvs().first().expect("the challenge is stored");
        assert_ne!(kv.lease(), 0, "under a lease, so a crashed node's answer expires");
        let value: Value = serde_json::from_slice(kv.value()).unwrap();
        assert_eq!(value["data"]["key_authorization"], "tok.thumb");
        a.withdraw("tok").await;
        assert!(client.get(s.resource_key("acme_challenge", "tok"), None).await.unwrap().kvs().is_empty());

        // Every live node must have applied a revision before the CA is told to look.
        client.put(format!("{}a", s.nodes_prefix()), json!({ "applied_seq": 10 }).to_string(), None).await.unwrap();
        client.put(format!("{}b", s.nodes_prefix()), json!({ "applied_seq": 7 }).to_string(), None).await.unwrap();
        assert!(a.every_node_applied(7).await.unwrap());
        assert!(!a.every_node_applied(8).await.unwrap());

        // The certificate goes where every node reads it, its key sealed.
        let gateway = Gateway::new("n".into(), "etcd", 30);
        let mut r = apg_core::resources::Resources::new();
        r.apply(&apg_core::model::ChangeEvent::upsert("workspace", "w", None, json!({ "name": "default", "slug": "default", "system": true })));
        gateway.install(&r, 1);
        let secrets = SecretBox::from_base64("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", None).unwrap();
        let lease = b.lease("new.example.com").await.unwrap().unwrap();
        let issued = Issued { cert_pem: "CERT".into(), key_pem: "KEY".into() };
        b.publish(&gateway, &secrets, "new.example.com", &lease, &issued).await.unwrap();
        let stored = client.get(s.resource_key("certificate", "acme-new.example.com"), None).await.unwrap();
        let value: Value = serde_json::from_slice(stored.kvs()[0].value()).unwrap();
        assert_eq!((value["workspace_id"].as_str(), value["data"]["cert_pem"].as_str(), value["data"]["source"].as_str()), (Some("w"), Some("CERT"), Some("acme")));
        let opened = secrets.open(value["data"]["key_ciphertext"].as_str().unwrap(), "certificate:acme-new.example.com").unwrap();
        assert_eq!(opened, b"KEY");
        assert!(a.lease("new.example.com").await.unwrap().is_some(), "publishing gives the lease back");

        let _ = client.delete(s.prefix.clone(), Some(etcd_client::DeleteOptions::new().with_prefix())).await;
    }
}
