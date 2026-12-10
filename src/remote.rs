//! Remote cache access. `Remote` is the seam the mirror/GC logic is tested
//! through; `S3Remote` is the real implementation (R2, GCS or any S3
//! endpoint) over ureq, with no SDK for the transport. Requests are SigV4
//! presigned, or carry an OAuth bearer token with `auth=gcp` (ADR-0017).

use anyhow::{Context, Result, bail};
use rusty_s3::actions::{DeleteObjects, DeleteObjectsResponse, ObjectIdentifier};
use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};
use std::borrow::Cow;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

/// Concurrent requests a caller may fan out over one remote. Remote sweeps are
/// round-trip-latency bound, not CPU or bandwidth bound, so this sits far above
/// the core count; the connection pool below is sized to match.
pub const FANOUT: usize = 32;

/// Keys per `DeleteObjects` request; the S3 API caps it at 1000.
const DELETE_BATCH: usize = 1000;

/// Run `f` over `items` on `FANOUT` workers, logging `label` with a running
/// count every `every` items. Results come back in completion order, not input
/// order. Every worker is joined even after one fails, so a partial sweep
/// finishes what it started; the first error seen wins.
pub fn fan_out<T: Sync, R: Send>(
    items: &[T],
    every: usize,
    label: &str,
    f: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    fan_out_n(items, FANOUT, every, label, f)
}

/// `fan_out` on `workers` workers, for work that holds more than a request.
pub fn fan_out_n<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    every: usize,
    label: &str,
    f: impl Fn(&T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let next = AtomicUsize::new(0);
    let done = AtomicUsize::new(0);
    let f = &f;
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..workers.max(1).min(items.len()))
            .map(|_| {
                scope.spawn(|| -> Result<Vec<R>> {
                    let mut out = Vec::new();
                    while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                        out.push(f(item)?);
                        let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                        if n.is_multiple_of(every) {
                            tracing::info!(done = n, total = items.len(), "{label}");
                        }
                    }
                    Ok(out)
                })
            })
            .collect();
        let mut out = Vec::new();
        let mut first_err = None;
        for w in workers {
            match w.join().expect("fan_out worker panicked") {
                Ok(v) => out.extend(v),
                Err(e) if first_err.is_none() => first_err = Some(e),
                Err(_) => {}
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(out),
        }
    })
}

pub trait Remote: Send + Sync {
    /// Keys under a prefix with their LastModified stamps.
    fn list(&self, prefix: &str) -> Result<Vec<(String, SystemTime)>>;
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// The first `len` bytes of an object, for reading a manifest's header
    /// without its closure.
    fn get_prefix(&self, key: &str, len: usize) -> Result<Option<Vec<u8>>> {
        Ok(self.get(key)?.map(|mut b| {
            b.truncate(len);
            b
        }))
    }
    /// Streaming variant for large objects (nars).
    fn get_stream(&self, key: &str) -> Result<Option<Box<dyn std::io::Read + '_>>>;
    fn exists(&self, key: &str) -> Result<bool>;
    fn put(&self, key: &str, body: &[u8]) -> Result<()>;
    /// `put` for an object that is overwritten in place (the latest alias):
    /// `Cache-Control: no-store`, or a public bucket's default max-age (an
    /// hour on GCS) serves the old copy after an update.
    fn put_no_store(&self, key: &str, body: &[u8]) -> Result<()> {
        self.put(key, body)
    }
    fn delete(&self, key: &str) -> Result<()>;
    /// Delete many keys. One round trip per key by default; S3 overrides it
    /// with batched `DeleteObjects`.
    fn delete_many(&self, keys: &[String]) -> Result<()> {
        for key in keys {
            self.delete(key)?;
        }
        Ok(())
    }
}

const SIGN_TTL: Duration = Duration::from_secs(600);

/// A fresh OAuth access token on every call; the source caches and refreshes.
pub trait TokenSource: Send + Sync {
    fn token(&self) -> Result<String>;
}

#[derive(Clone)]
enum Auth {
    /// HMAC keys sign each request URL.
    SigV4(Credentials),
    /// Plain URLs with an `Authorization: Bearer` header.
    Bearer(Arc<dyn TokenSource>),
}

impl Auth {
    /// rusty-s3 builds plain URLs, without a signature, when given none.
    fn creds(&self) -> Option<&Credentials> {
        match self {
            Auth::SigV4(c) => Some(c),
            Auth::Bearer(_) => None,
        }
    }

    /// The `Authorization` value to send, fetched once per operation: the
    /// source refreshes well ahead of expiry, so retries can reuse it.
    fn header(&self) -> Result<Option<String>> {
        match self {
            Auth::SigV4(_) => Ok(None),
            Auth::Bearer(t) => Ok(Some(format!("Bearer {}", t.token()?))),
        }
    }
}

fn authorize<B>(req: ureq::RequestBuilder<B>, auth: &Option<String>) -> ureq::RequestBuilder<B> {
    match auth {
        Some(v) => req.header("authorization", v),
        None => req,
    }
}

pub struct S3Remote {
    bucket: Bucket,
    auth: Auth,
    agent: ureq::Agent,
}

impl S3Remote {
    /// Parse a nix-style S3 target: `s3://bucket?endpoint=HOST&region=R`.
    /// Credentials from AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY, or with
    /// `&auth=gcp` a bearer token from Google Application Default Credentials.
    pub fn from_url(url: &str) -> Result<Self> {
        let rest = url
            .strip_prefix("s3://")
            .with_context(|| format!("remote must be s3://…, got {url}"))?;
        let (name, query) = rest.split_once('?').unwrap_or((rest, ""));
        if name.is_empty() || name.contains('/') {
            bail!("remote bucket must be bare (s3://bucket?…): {url}");
        }
        let mut endpoint = None;
        let mut region = "auto".to_string();
        let mut auth = None;
        for p in query.split('&').filter(|p| !p.is_empty()) {
            match p.split_once('=') {
                Some(("endpoint", v)) => {
                    endpoint = Some(if v.contains("://") {
                        v.to_string()
                    } else {
                        format!("https://{v}")
                    })
                }
                Some(("region", v)) => region = v.to_string(),
                Some(("auth", v)) => auth = Some(v),
                _ => {}
            }
        }
        let endpoint = endpoint.context("remote URL needs ?endpoint=…")?;
        let bucket = Bucket::new(
            endpoint.parse().context("endpoint URL")?,
            UrlStyle::Path,
            name.to_string(),
            region,
        )
        .context("bucket")?;
        let auth = match auth {
            None => {
                let key = std::env::var("AWS_ACCESS_KEY_ID").context("AWS_ACCESS_KEY_ID")?;
                let secret =
                    std::env::var("AWS_SECRET_ACCESS_KEY").context("AWS_SECRET_ACCESS_KEY")?;
                Auth::SigV4(Credentials::new(key, secret))
            }
            Some("gcp") => Auth::Bearer(Arc::new(crate::gcp::Adc::new()?)),
            Some(other) => bail!("remote auth={other} is unknown, expected auth=gcp: {url}"),
        };
        Ok(Self::new(bucket, auth))
    }

    fn new(bucket: Bucket, auth: Auth) -> Self {
        Self {
            bucket,
            auth,
            agent: ureq::Agent::config_builder()
                .max_idle_connections(FANOUT)
                .max_idle_connections_per_host(FANOUT)
                .build()
                .into(),
        }
    }

    /// GET requests for object keys, as a URL and an `Authorization` value,
    /// for a caller that brings its own HTTP agent and timeouts.
    pub fn requester(
        &self,
    ) -> impl Fn(&str) -> Result<(String, Option<String>)> + Send + Sync + 'static {
        let (bucket, auth) = (self.bucket.clone(), self.auth.clone());
        move |key| {
            let url = bucket.get_object(auth.creds(), key).sign(SIGN_TTL);
            Ok((url.into(), auth.header()?))
        }
    }
}

impl S3Remote {
    fn put_with(&self, key: &str, body: &[u8], cache_control: Option<&str>) -> Result<()> {
        let url = self
            .bucket
            .put_object(self.auth.creds(), key)
            .sign(SIGN_TTL);
        let auth = self.auth.header()?;
        with_retry("PUT", key, || {
            let mut req = authorize(self.agent.put(url.as_str()), &auth);
            // Presigned URLs sign only `host`, so an unsigned header is fine.
            if let Some(cc) = cache_control {
                req = req.header("cache-control", cc);
            }
            req.send(body)
        })
        .with_context(|| format!("PUT {key}"))?;
        Ok(())
    }
}

fn status_of(e: &ureq::Error) -> Option<u16> {
    match e {
        ureq::Error::StatusCode(c) => Some(*c),
        _ => None,
    }
}

/// Attempts after the first before a request is given up on.
const RETRIES: u32 = 6;
const BACKOFF_BASE: Duration = Duration::from_millis(500);

/// A sweep of a large bucket fans out enough requests to trip the endpoint's
/// rate limit (R2 answers 429), and a rate limit is not a failure — it is a
/// request to come back later.
fn retryable(e: &ureq::Error) -> bool {
    match e {
        ureq::Error::StatusCode(c) => matches!(c, 429 | 500 | 502 | 503 | 504),
        ureq::Error::Io(_) | ureq::Error::Timeout(_) | ureq::Error::ConnectionFailed => true,
        _ => false,
    }
}

/// Presigned URLs stay valid for `SIGN_TTL`, well past the total backoff, so a
/// retry can replay the same signed request.
fn with_retry<T>(
    what: &str,
    key: &str,
    mut f: impl FnMut() -> Result<T, ureq::Error>,
) -> Result<T, ureq::Error> {
    for attempt in 0..RETRIES {
        match f() {
            Err(e) if retryable(&e) => {
                let wait = BACKOFF_BASE * 2u32.pow(attempt);
                tracing::warn!(
                    what,
                    key,
                    attempt = attempt + 1,
                    wait_ms = wait.as_millis(),
                    error = format!("{e}"),
                    "request failed, retrying"
                );
                std::thread::sleep(wait);
            }
            r => return r,
        }
    }
    f()
}

impl Remote for S3Remote {
    fn list(&self, prefix: &str) -> Result<Vec<(String, SystemTime)>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut action = self.bucket.list_objects_v2(self.auth.creds());
            action.with_prefix(prefix);
            if let Some(t) = &token {
                action.with_continuation_token(t);
            }
            let url = action.sign(SIGN_TTL);
            let auth = self.auth.header()?;
            let text = with_retry("LIST", prefix, || {
                authorize(self.agent.get(url.as_str()), &auth).call()
            })
            .context("list")?
            .body_mut()
            .read_to_string()?;
            let parsed = rusty_s3::actions::ListObjectsV2::parse_response(&with_aws_list_ns(&text))
                .context("list XML")?;
            for c in parsed.contents {
                // Unknown age counts as fresh: GC only deletes objects past grace.
                let t = c
                    .last_modified
                    .as_deref()
                    .and_then(|s| crate::timestamp::parse_rfc3339(s).ok())
                    .unwrap_or_else(SystemTime::now);
                out.push((c.key, t));
            }
            token = parsed.next_continuation_token;
            if token.is_none() {
                break;
            }
        }
        Ok(out)
    }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match self.get_stream(key)? {
            Some(mut r) => {
                let mut buf = Vec::new();
                r.read_to_end(&mut buf)?;
                Ok(Some(buf))
            }
            None => Ok(None),
        }
    }

    fn get_stream(&self, key: &str) -> Result<Option<Box<dyn std::io::Read + '_>>> {
        let url = self
            .bucket
            .get_object(self.auth.creds(), key)
            .sign(SIGN_TTL);
        let auth = self.auth.header()?;
        match with_retry("GET", key, || {
            authorize(self.agent.get(url.as_str()), &auth).call()
        }) {
            Ok(resp) => Ok(Some(Box::new(resp.into_body().into_reader()))),
            Err(e) if status_of(&e) == Some(404) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("GET {key}")),
        }
    }

    fn get_prefix(&self, key: &str, len: usize) -> Result<Option<Vec<u8>>> {
        let url = self
            .bucket
            .get_object(self.auth.creds(), key)
            .sign(SIGN_TTL);
        let auth = self.auth.header()?;
        // Presigned URLs sign only `host`, so an unsigned Range header is fine.
        let range = format!("bytes=0-{}", len.saturating_sub(1));
        match with_retry("GET", key, || {
            authorize(self.agent.get(url.as_str()), &auth)
                .header("range", &range)
                .call()
        }) {
            Ok(resp) => {
                // `take` covers an endpoint that ignores Range and answers 200.
                let mut buf = Vec::new();
                resp.into_body()
                    .into_reader()
                    .take(len as u64)
                    .read_to_end(&mut buf)?;
                Ok(Some(buf))
            }
            Err(e) if status_of(&e) == Some(404) => Ok(None),
            // An empty object has no byte 0 to range over.
            Err(e) if status_of(&e) == Some(416) => Ok(Some(Vec::new())),
            Err(e) => Err(e).with_context(|| format!("GET {key}")),
        }
    }

    fn exists(&self, key: &str) -> Result<bool> {
        let url = self
            .bucket
            .head_object(self.auth.creds(), key)
            .sign(SIGN_TTL);
        let auth = self.auth.header()?;
        match with_retry("HEAD", key, || {
            authorize(self.agent.head(url.as_str()), &auth).call()
        }) {
            Ok(_) => Ok(true),
            Err(e) if matches!(status_of(&e), Some(404) | Some(403)) => Ok(false),
            Err(e) => Err(e).with_context(|| format!("HEAD {key}")),
        }
    }

    fn put(&self, key: &str, body: &[u8]) -> Result<()> {
        self.put_with(key, body, None)
    }

    fn put_no_store(&self, key: &str, body: &[u8]) -> Result<()> {
        self.put_with(key, body, Some("no-store"))
    }

    fn delete(&self, key: &str) -> Result<()> {
        let url = self
            .bucket
            .delete_object(self.auth.creds(), key)
            .sign(SIGN_TTL);
        let auth = self.auth.header()?;
        with_retry("DELETE", key, || {
            authorize(self.agent.delete(url.as_str()), &auth).call()
        })
        .with_context(|| format!("DELETE {key}"))?;
        Ok(())
    }

    fn delete_many(&self, keys: &[String]) -> Result<()> {
        let batches: Vec<&[String]> = keys.chunks(DELETE_BATCH).collect();
        fan_out(&batches, 1, "deleting object batches", |chunk| {
            let ids: Vec<ObjectIdentifier> = chunk
                .iter()
                .map(|k| ObjectIdentifier::new(k.clone()))
                .collect();
            let (url, body, md5) = sign_delete_objects(&self.bucket, self.auth.creds(), &ids);
            let auth = self.auth.header()?;
            let text = with_retry("DeleteObjects", &chunk[0], || {
                authorize(self.agent.post(&url), &auth)
                    .header("content-md5", &md5)
                    .send(body.as_bytes())
            })
            .context("DeleteObjects")?
            .body_mut()
            .read_to_string()?;
            match DeleteObjectsResponse::parse(&text) {
                Ok(resp) if resp.errors.is_empty() => {}
                Ok(resp) => {
                    let e = &resp.errors[0];
                    bail!(
                        "DeleteObjects: {} of {} keys failed, first {}: {} {}",
                        resp.errors.len(),
                        chunk.len(),
                        e.key,
                        e.code,
                        e.message
                    );
                }
                // A 2xx with an unparseable body means the deletes went
                // through but per-key errors can't be read; the sweep is
                // idempotent, so a later run catches whatever survived.
                Err(err) => tracing::warn!(
                    error = format!("{err}"),
                    body = text.chars().take(200).collect::<String>(),
                    "DeleteObjects response unparseable"
                ),
            }
            Ok(())
        })?;
        Ok(())
    }
}

/// Google Cloud Storage's XML API declares `ListBucketResult` in
/// `http://doc.s3.amazonaws.com/2006-03-01`, which rusty-s3 rejects.
fn with_aws_list_ns(xml: &str) -> Cow<'_, str> {
    const ALT_NS: &str = "http://doc.s3.amazonaws.com/2006-03-01";
    const AWS_NS: &str = "http://s3.amazonaws.com/doc/2006-03-01/";
    // The root's xmlns precedes every key, so the first match is the namespace.
    if xml.contains(ALT_NS) {
        Cow::Owned(xml.replacen(ALT_NS, AWS_NS, 1))
    } else {
        Cow::Borrowed(xml)
    }
}

/// Sign one batched `DeleteObjects` POST, returning the presigned URL, the XML
/// body, and its Content-MD5. The body must be known before signing: S3 covers
/// Content-MD5 in the signature, so it is built from a clone and signed after.
/// The header name must be lowercase — rusty-s3 copies it verbatim into
/// `X-Amz-SignedHeaders`, and SigV4 only accepts lowercase names there.
fn sign_delete_objects(
    bucket: &Bucket,
    creds: Option<&Credentials>,
    ids: &[ObjectIdentifier],
) -> (String, String, String) {
    let mut action = DeleteObjects::new(bucket, creds, ids.iter());
    let (body, md5) = action.clone().body_with_md5();
    action.headers_mut().insert("content-md5", md5.clone());
    (action.sign(SIGN_TTL).to_string(), body, md5)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn parses_list_in_alternative_namespace() {
        let xml = r#"<?xml version='1.0' encoding='UTF-8'?><ListBucketResult xmlns='http://doc.s3.amazonaws.com/2006-03-01'><Name>example-bucket</Name><Prefix>roots/</Prefix><NextContinuationToken>CglhLm5hcmluZm8=</NextContinuationToken><KeyCount>2</KeyCount><MaxKeys>2</MaxKeys><IsTruncated>true</IsTruncated><EncodingType>url</EncodingType><Contents><Key>roots/a.json</Key><Generation>1700000000000001</Generation><MetaGeneration>1</MetaGeneration><LastModified>2024-01-02T03:04:05.678Z</LastModified><ETag>"d41d8cd98f00b204e9800998ecf8427e"</ETag><Size>0</Size></Contents><Contents><Key>roots/b+c%2Bd.json</Key><Generation>1700000000000002</Generation><MetaGeneration>1</MetaGeneration><LastModified>2024-01-02T03:04:06.000Z</LastModified><ETag>"d41d8cd98f00b204e9800998ecf8427e"</ETag><Size>0</Size></Contents></ListBucketResult>"#;
        let parsed =
            rusty_s3::actions::ListObjectsV2::parse_response(&with_aws_list_ns(xml)).unwrap();
        let keys: Vec<_> = parsed.contents.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(keys, ["roots/a.json", "roots/b c+d.json"]);
        assert_eq!(
            parsed.next_continuation_token.as_deref(),
            Some("CglhLm5hcmluZm8=")
        );
        assert!(matches!(
            with_aws_list_ns("<ListBucketResult/>"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn retries_rate_limits_then_succeeds() {
        let calls = Cell::new(0);
        let out = with_retry("DELETE", "x.narinfo", || {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err(ureq::Error::StatusCode(429))
            } else {
                Ok(calls.get())
            }
        })
        .unwrap();
        assert_eq!((out, calls.get()), (3, 3));
    }

    #[test]
    fn gives_up_on_non_retryable_status() {
        let calls = Cell::new(0);
        let err = with_retry("DELETE", "x.narinfo", || {
            calls.set(calls.get() + 1);
            Err::<(), _>(ureq::Error::StatusCode(403))
        })
        .unwrap_err();
        assert_eq!((status_of(&err), calls.get()), (Some(403), 1));
    }

    #[test]
    fn fan_out_visits_every_item_exactly_once() {
        let items: Vec<usize> = (0..5000).collect();
        let mut got = fan_out(&items, 100, "test", |i| Ok(*i)).unwrap();
        got.sort_unstable();
        assert_eq!(got, items);
    }

    #[test]
    fn fan_out_surfaces_worker_error() {
        let items: Vec<usize> = (0..5000).collect();
        let err = fan_out(&items, 100, "test", |i| {
            if *i == 4999 { bail!("boom") } else { Ok(*i) }
        })
        .unwrap_err();
        assert_eq!(err.to_string(), "boom");
    }

    #[test]
    fn delete_objects_signs_lowercase_header_name() {
        let bucket = Bucket::new(
            "https://acc.r2.cloudflarestorage.com".parse().unwrap(),
            UrlStyle::Path,
            "b".to_string(),
            "auto".to_string(),
        )
        .unwrap();
        let ids = [ObjectIdentifier::new("a.narinfo".to_string())];
        let (url, _, _) = sign_delete_objects(&bucket, Some(&Credentials::new("k", "s")), &ids);
        assert!(
            url.contains("X-Amz-SignedHeaders=content-md5%3Bhost"),
            "SigV4 rejects uppercase signed header names: {url}"
        );
    }

    #[test]
    fn parses_gcs_delete_result() {
        // GCS's answer to a quiet DeleteObjects, as captured on 2026-11-30.
        let xml = "<?xml version='1.0' encoding='UTF-8'?><DeleteResult xmlns='http://s3.amazonaws.com/doc/2006-03-01/'/>";
        let resp = DeleteObjectsResponse::parse(xml).unwrap();
        assert!(resp.errors.is_empty());
    }

    /// Hands out `t1`, `t2`, … so a test sees which call fetched which token.
    struct CountingTokens(AtomicUsize);

    impl TokenSource for CountingTokens {
        fn token(&self) -> Result<String> {
            Ok(format!("t{}", self.0.fetch_add(1, Ordering::Relaxed) + 1))
        }
    }

    #[test]
    fn bearer_mode_sends_unsigned_urls_with_the_current_token() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr().to_ip().unwrap());
        let seen = std::thread::spawn(move || {
            (0..5)
                .map(|_| {
                    let req = server.recv().unwrap();
                    let auth = req
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("authorization"))
                        .map(|h| h.value.to_string());
                    let line = format!("{} {} {auth:?}", req.method(), req.url());
                    req.respond(tiny_http::Response::from_string("body"))
                        .unwrap();
                    line
                })
                .collect::<Vec<_>>()
        });
        let bucket = Bucket::new(
            base.parse().unwrap(),
            UrlStyle::Path,
            "b".to_string(),
            "auto".to_string(),
        )
        .unwrap();
        let tokens = Arc::new(CountingTokens(AtomicUsize::new(0)));
        let remote = S3Remote::new(bucket, Auth::Bearer(tokens));
        remote.put("a.narinfo", b"x").unwrap();
        assert_eq!(remote.get("a.narinfo").unwrap().unwrap(), b"body");
        assert!(remote.exists("a.narinfo").unwrap());
        remote.delete("a.narinfo").unwrap();
        let (url, auth) = remote.requester()("nar/a.nar").unwrap();
        assert_eq!(auth.as_deref(), Some("Bearer t5"));
        assert_eq!(
            remote
                .agent
                .get(&url)
                .header("authorization", auth.unwrap())
                .call()
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            seen.join().unwrap(),
            [
                r#"PUT /b/a.narinfo Some("Bearer t1")"#,
                r#"GET /b/a.narinfo Some("Bearer t2")"#,
                r#"HEAD /b/a.narinfo Some("Bearer t3")"#,
                r#"DELETE /b/a.narinfo Some("Bearer t4")"#,
                r#"GET /b/nar/a.nar Some("Bearer t5")"#,
            ]
        );
    }

    #[test]
    fn rejects_unknown_auth_mode() {
        let err = S3Remote::from_url("s3://b?endpoint=storage.googleapis.com&auth=aws")
            .err()
            .unwrap();
        assert!(err.to_string().contains("auth=aws is unknown"), "{err}");
    }
}

/// In-memory remote for tests.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    #[derive(Default)]
    pub struct FakeRemote {
        pub objects: Mutex<BTreeMap<String, (Vec<u8>, SystemTime)>>,
        gets: std::sync::atomic::AtomicUsize,
    }

    impl FakeRemote {
        pub fn insert(&self, key: &str, body: &[u8]) {
            self.insert_at(key, body, SystemTime::now());
        }
        pub fn insert_at(&self, key: &str, body: &[u8], t: SystemTime) {
            self.objects
                .lock()
                .unwrap()
                .insert(key.into(), (body.to_vec(), t));
        }
        pub fn keys(&self) -> Vec<String> {
            self.objects.lock().unwrap().keys().cloned().collect()
        }
        /// GET round trips so far (streams included).
        pub fn gets(&self) -> usize {
            self.gets.load(std::sync::atomic::Ordering::Relaxed)
        }
    }

    impl Remote for FakeRemote {
        fn list(&self, prefix: &str) -> Result<Vec<(String, SystemTime)>> {
            Ok(self
                .objects
                .lock()
                .unwrap()
                .iter()
                .filter(|(k, _)| k.starts_with(prefix))
                .map(|(k, (_, t))| (k.clone(), *t))
                .collect())
        }
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self
                .objects
                .lock()
                .unwrap()
                .get(key)
                .map(|(b, _)| b.clone()))
        }
        fn get_stream(&self, key: &str) -> Result<Option<Box<dyn std::io::Read + '_>>> {
            Ok(self
                .get(key)?
                .map(|b| Box::new(std::io::Cursor::new(b)) as Box<dyn std::io::Read>))
        }
        fn exists(&self, key: &str) -> Result<bool> {
            Ok(self.objects.lock().unwrap().contains_key(key))
        }
        fn put(&self, key: &str, body: &[u8]) -> Result<()> {
            self.insert(key, body);
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.objects.lock().unwrap().remove(key);
            Ok(())
        }
    }
}
