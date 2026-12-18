//! Binary-cache HTTP endpoints + authenticated ingest + /status + /metrics.
//!
//! GET/HEAD (unauthenticated, LAN): /nix-cache-info, /<hash>.narinfo,
//! /nar/<file>, /roots/<flake>/<gen>.json, /status, /metrics (Prometheus
//! text format). 404 on miss — the consumer's substituter list falls back to
//! remote/upstream. With pull-through on (ADR-0011, `crate::pull`) a GET
//! narinfo miss is first tried on the box's sources, and a GET for a NAR
//! being fetched waits for it; a plain HEAD answers from the store alone.
//!
//! PUT (bearer or basic auth): same object paths. Every ingested narinfo must
//! carry a signature from a trusted key or a content address that reproduces
//! its store path (ADR: box holds no signing key). PUT of a manifest marks the
//! gen local-origin for mirror-up.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::gc::Lru;
use crate::manifest::Manifest;
use crate::narinfo::{NarInfo, PubKey};
use crate::pull::{Answer, INCONCLUSIVE, PEER_HEADER, Pull};
use crate::store::Store;

/// Worker-reported sync state surfaced at /status.
#[derive(Default)]
pub struct Status {
    /// flake -> (last sync, gap count).
    pub flakes: HashMap<String, (SystemTime, usize)>,
    /// (flake, branch) -> newest generation on the box.
    pub generations: HashMap<(String, String), crate::mirror::Newest>,
    pub pending_mirror_up: usize,
    /// End of the last mirror-up pass that ran to completion.
    pub last_mirror_up: Option<SystemTime>,
    /// Set when the mirror-up loop starts, which only a box with a remote
    /// cache runs.
    pub mirror_up_loop: bool,
}

/// Monotonic counters surfaced at /metrics; reset on restart, which
/// Prometheus `rate()` handles.
#[derive(Default)]
pub struct Counters {
    pub narinfo_hits: AtomicU64,
    pub narinfo_misses: AtomicU64,
    pub ingest_accepted: AtomicU64,
    pub ingest_rejected: AtomicU64,
    pub ingest_unauthorized: AtomicU64,
    pub sweep_deleted: AtomicU64,
    /// NAR bytes by direction; mirror-down split by source.
    pub bytes_down_remote: AtomicU64,
    pub bytes_down_upstream: AtomicU64,
    pub bytes_up: AtomicU64,
    pub bytes_served: AtomicU64,
    pub bytes_ingested: AtomicU64,
    /// NAR files stored by a push and by mirror-down, by their encoding.
    pub nars_ingested: ByCompression,
    pub nars_down: ByCompression,
    /// Generations of the running mirror-up pass not yet tried (a gauge, 0
    /// between passes), and the outcomes of those tried.
    pub mirror_up_queued: AtomicU64,
    pub mirror_up_mirrored: AtomicU64,
    pub mirror_up_deferred: AtomicU64,
    /// Closure paths mirror-up uploaded, and those the remote already had.
    pub mirror_up_uploaded: AtomicU64,
    pub mirror_up_present: AtomicU64,
    pub http: Mutex<Http>,
    /// Requests holding a slot, and the cap `serve` was started with (0
    /// when the box does not serve, as in tests that call `handle`).
    pub inflight: Arc<AtomicU64>,
    pub max_inflight: AtomicU64,
}

/// Responses and their durations, by low-cardinality labels.
#[derive(Default)]
pub struct Http {
    /// (method, route, code) -> responses.
    responses: BTreeMap<(&'static str, &'static str, u16), u64>,
    /// (method, route) -> handling time, from `handle` to the response written.
    durations: BTreeMap<(&'static str, &'static str), Histogram>,
}

/// The `method` label; anything else a client sends is `other`.
fn method_label(m: &Method) -> &'static str {
    match m {
        Method::Get => "GET",
        Method::Head => "HEAD",
        Method::Put => "PUT",
        _ => "other",
    }
}

/// The `route` label: what kind of object a path names, never the path, so a
/// client cannot grow the series count.
fn route_label(path: &str) -> &'static str {
    match path {
        "nix-cache-info" => "nix-cache-info",
        "status" => "status",
        "metrics" => "metrics",
        _ if path.ends_with(".narinfo") => "narinfo",
        _ if path.starts_with("nar/") => "nar",
        _ if path.starts_with("roots/") => "manifest",
        _ if path.starts_with("latest/") => "latest",
        _ => "other",
    }
}

/// The URL without its query and leading slash.
fn url_path(url: &str) -> &str {
    url.split('?').next().unwrap_or("").trim_start_matches('/')
}

/// Upper bounds of the duration buckets, in seconds: from a narinfo answered
/// from the index to a large NAR sent to a slow client.
const DURATION_BUCKETS: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 300.0,
];

/// A Prometheus histogram over `DURATION_BUCKETS`.
#[derive(Default)]
pub struct Histogram {
    /// Per bound plus +Inf, non-cumulative.
    counts: [u64; DURATION_BUCKETS.len() + 1],
    sum: f64,
}

impl Histogram {
    pub fn observe(&mut self, d: Duration) {
        let s = d.as_secs_f64();
        self.counts[DURATION_BUCKETS.partition_point(|&b| b < s)] += 1;
        self.sum += s;
    }

    /// The `_bucket`, `_sum` and `_count` lines; `labels` are the series'
    /// own, comma-separated, without braces.
    fn write(&self, o: &mut String, name: &str, labels: &str) -> std::fmt::Result {
        use std::fmt::Write;
        let mut acc = 0;
        for (i, c) in self.counts.iter().enumerate() {
            acc += c;
            let le = DURATION_BUCKETS
                .get(i)
                .map_or("+Inf".into(), f64::to_string);
            writeln!(o, "{name}_bucket{{{labels},le=\"{le}\"}} {acc}")?;
        }
        writeln!(o, "{name}_sum{{{labels}}} {}", self.sum)?;
        writeln!(o, "{name}_count{{{labels}}} {acc}")
    }
}

/// Values of the `compression` label: what the box can decode, and the rest.
pub const COMPRESSIONS: [&str; 5] = ["none", "xz", "zstd", "bzip2", "other"];

fn compression_slot(compression: &str) -> usize {
    COMPRESSIONS
        .iter()
        .position(|c| *c == compression)
        .unwrap_or(COMPRESSIONS.len() - 1)
}

/// A counter per `COMPRESSIONS` value.
#[derive(Default)]
pub struct ByCompression([AtomicU64; COMPRESSIONS.len()]);

impl ByCompression {
    pub fn bump(&self, compression: &str) {
        bump(&self.0[compression_slot(compression)]);
    }

    #[cfg(test)]
    pub fn get(&self, compression: &str) -> u64 {
        self.0[compression_slot(compression)].load(Ordering::Relaxed)
    }
}

/// How long an age scan of `nar/` is reused across scrapes.
const AGE_SCAN_TTL: Duration = Duration::from_secs(300);

/// Upper bounds of the NAR age buckets, in seconds.
const AGE_BUCKETS: [u64; 11] = [
    3600,
    6 * 3600,
    86400,
    3 * 86400,
    7 * 86400,
    14 * 86400,
    30 * 86400,
    60 * 86400,
    90 * 86400,
    180 * 86400,
    365 * 86400,
];

/// NARs on disk bucketed by age (time since the box stored them).
#[derive(Default)]
pub struct AgeStats {
    /// Per `AGE_BUCKETS` bound plus +Inf, non-cumulative (count, bytes).
    buckets: [(u64, u64); AGE_BUCKETS.len() + 1],
    oldest: Option<SystemTime>,
    newest: Option<SystemTime>,
    /// (count, bytes) per `COMPRESSIONS` value, by file name.
    compressions: [(u64, u64); COMPRESSIONS.len()],
}

impl AgeStats {
    fn scan(store: &Store, now: SystemTime) -> Self {
        let mut st = AgeStats::default();
        let files = match store.nar_files() {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "nar age scan failed");
                return st;
            }
        };
        for (name, mtime, len) in files {
            let age = now.duration_since(mtime).unwrap_or_default().as_secs();
            let i = AGE_BUCKETS.partition_point(|&b| b < age);
            st.buckets[i].0 += 1;
            st.buckets[i].1 += len;
            let c = &mut st.compressions[compression_slot(crate::store::compression_of(&name))];
            c.0 += 1;
            c.1 += len;
            st.oldest = Some(st.oldest.map_or(mtime, |o| o.min(mtime)));
            st.newest = Some(st.newest.map_or(mtime, |n| n.max(mtime)));
        }
        st
    }
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

pub struct App {
    pub store: Arc<Store>,
    pub keys: Vec<PubKey>,
    /// Write token; None disables all writes.
    pub token: Option<String>,
    pub status: Mutex<Status>,
    pub counters: Counters,
    /// Last NAR age scan; walking `nar/` on every scrape is too much.
    pub ages: Mutex<Option<(Instant, Arc<AgeStats>)>>,
    /// `Priority` advertised in /nix-cache-info.
    pub priority: u32,
    /// Pull-through mode; None when off.
    pub pull: Option<Arc<Pull>>,
    /// The cap on unlisted paths; None when unset.
    pub lru: Option<Lru>,
    /// Re-encoding stored NARs as zstd (ADR-0015); None when off.
    pub reencode: Option<crate::reencode::Reencoder>,
}

impl App {
    fn age_stats(&self) -> Arc<AgeStats> {
        let mut cache = self.ages.lock().unwrap();
        if let Some((at, st)) = cache.as_ref()
            && at.elapsed() < AGE_SCAN_TTL
        {
            return st.clone();
        }
        let st = Arc::new(AgeStats::scan(&self.store, SystemTime::now()));
        *cache = Some((Instant::now(), st.clone()));
        st
    }

    fn authorized(&self, req: &Request) -> bool {
        let Some(token) = &self.token else {
            return false;
        };
        let Some(h) = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Authorization"))
        else {
            return false;
        };
        let v = h.value.as_str();
        if let Some(t) = v.strip_prefix("Bearer ") {
            return t == token;
        }
        // netrc-driven `nix copy` sends Basic <base64(user:token)>.
        if let Some(b64) = v.strip_prefix("Basic ")
            && let Ok(creds) = data_encoding::BASE64.decode(b64.trim().as_bytes())
            && let Ok(s) = std::str::from_utf8(&creds)
        {
            return s.split_once(':').map(|(_, p)| p == token).unwrap_or(false);
        }
        false
    }
}

/// Serve until the listener dies, with at most `max_inflight` requests in
/// flight.
///
/// A response is written synchronously to its client, so an in-flight request
/// occupies its slot for the whole transfer: one NAR to one slow client can
/// hold a slot for minutes. Requests beyond the cap wait, health probes
/// included — so the cap has to exceed the concurrency a real client fleet
/// produces (nix opens `http-connections`, 25 by default, per builder), not
/// the box's core count.
///
/// The cap covers responses, not sockets: tiny_http keeps accepting and
/// parsing behind a blocked `acquire`, so a connection flood still queues in
/// its reader. Shedding those needs a depth probe tiny_http does not expose.
///
/// ponytail: a hard cap; slots are only reclaimed when the client finishes or
/// its TCP connection dies (tiny_http sets no write timeout, so a suspended
/// laptop holds a slot until keepalive reaps it). Non-blocking I/O is the
/// upgrade path if the cap is ever reached in anger.
pub fn serve(
    app: Arc<App>,
    listen: &str,
    max_inflight: usize,
    health: &crate::probe::Health,
) -> Result<()> {
    let server = Server::http(listen).map_err(|e| anyhow::anyhow!("bind {listen}: {e}"))?;
    health.set_ready();
    tracing::info!(
        listen,
        max_inflight,
        objects = app.store.len(),
        "kasha serving"
    );
    app.counters
        .max_inflight
        .store(max_inflight as u64, Ordering::Relaxed);
    let slots = Arc::new(Slots::new(max_inflight, app.counters.inflight.clone()));
    let mut failures = 0u32;
    loop {
        let req = match server.recv() {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, "accept failed");
                failures += 1;
                if failures >= MAX_ACCEPT_FAILURES {
                    anyhow::bail!("listener failed {failures} times in a row: {e}");
                }
                // A wedged listener errors instantly; without this the loop
                // spins a core and floods the log.
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        };
        failures = 0;
        health.waiting(true);
        let slot = slots.acquire();
        health.waiting(false);
        let app = app.clone();
        // Handlers block on I/O rather than recurse, so they need far less
        // than the 8 MiB default a full cap would reserve.
        let spawned = std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                let _slot = slot;
                handle(&app, req);
            });
        if let Err(e) = spawned {
            // Slot released with the closure; shed the request rather than
            // unwinding the accept loop, which would take the server down.
            tracing::error!(error = %e, "spawn failed, shedding request");
        }
    }
}

/// Consecutive accept failures tolerated before `serve` gives up and lets the
/// supervisor restart the process.
const MAX_ACCEPT_FAILURES: u32 = 100;

/// A counting semaphore over the in-flight request slots.
struct Slots {
    used: Mutex<usize>,
    freed: Condvar,
    max: usize,
    /// Mirrors `used` for /metrics, which cannot reach the slots.
    gauge: Arc<AtomicU64>,
}

impl Slots {
    fn new(max: usize, gauge: Arc<AtomicU64>) -> Self {
        Slots {
            used: Mutex::new(0),
            freed: Condvar::new(),
            max: max.max(1),
            gauge,
        }
    }

    fn acquire(self: &Arc<Self>) -> Slot {
        let mut used = self
            .freed
            .wait_while(self.used.lock().unwrap(), |used| *used >= self.max)
            .unwrap();
        *used += 1;
        self.gauge.store(*used as u64, Ordering::Relaxed);
        Slot(Arc::clone(self))
    }
}

/// Releases its slot on drop, so a panicking handler cannot leak one.
struct Slot(Arc<Slots>);

impl Drop for Slot {
    fn drop(&mut self) {
        let mut used = self.0.used.lock().unwrap();
        *used -= 1;
        self.0.gauge.store(*used as u64, Ordering::Relaxed);
        self.0.freed.notify_one();
    }
}

/// Returns whether the response reached the client.
fn respond<R: Read>(app: &App, req: Request, resp: Response<R>) -> bool {
    let method = req.method().clone();
    let url = req.url().to_string();
    let code = resp.status_code().0;
    let key = (method_label(&method), route_label(url_path(&url)), code);
    *app.counters
        .http
        .lock()
        .unwrap()
        .responses
        .entry(key)
        .or_default() += 1;
    let sent = match req.respond(resp) {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!(error = %e, "client went away");
            false
        }
    };
    tracing::debug!(%method, url, code, "request");
    sent
}

/// Whether the query holds `pair`: `lookup=1` asks a narinfo `HEAD` to look
/// the path up on the pull-through sources (ADR-0018), `peer=1` marks a
/// request from a peer (ADR-0021).
fn query_has(url: &str, pair: &str) -> bool {
    url.split_once('?')
        .is_some_and(|(_, query)| query.split('&').any(|p| p == pair))
}

fn text(code: u32, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body).with_status_code(code as u16)
}

pub fn handle(app: &App, req: Request) {
    let start = Instant::now();
    let key = (method_label(req.method()), route_label(url_path(req.url())));
    dispatch(app, req);
    app.counters
        .http
        .lock()
        .unwrap()
        .durations
        .entry(key)
        .or_default()
        .observe(start.elapsed());
}

fn dispatch(app: &App, mut req: Request) {
    let url = req.url().to_string();
    let path = url_path(&url);
    match req.method() {
        Method::Get | Method::Head => respond_get(app, req, path),
        Method::Put => {
            if !app.authorized(&req) {
                tracing::warn!(path, "unauthorized write");
                bump(&app.counters.ingest_unauthorized);
                // Challenge lets libcurl (nix copy + netrc) retry with Basic
                // when it did not send credentials preemptively.
                let resp = text(401, "unauthorized").with_header(
                    Header::from_bytes("WWW-Authenticate", "Basic realm=\"kasha\"").unwrap(),
                );
                respond(app, req, resp);
                return;
            }
            match ingest(app, &mut req, path) {
                Ok(msg) => {
                    bump(&app.counters.ingest_accepted);
                    respond(app, req, text(201, &msg));
                }
                Err(e) => {
                    tracing::warn!(path, error = %e, "rejected ingest");
                    bump(&app.counters.ingest_rejected);
                    respond(app, req, text(400, &format!("{e:#}")));
                }
            }
        }
        _ => {
            respond(app, req, text(405, "method not allowed"));
        }
    }
}

fn respond_get(app: &App, req: Request, path: &str) {
    match path {
        "nix-cache-info" => {
            let info = format!(
                "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: {}\n",
                app.priority
            );
            respond(app, req, text(200, &info));
            return;
        }
        "status" => {
            let st = app.status.lock().unwrap();
            let body = serde_json::json!({
                "objects": app.store.len(),
                "store_bytes": app.store.disk_usage(),
                "pending_mirror_up": st.pending_mirror_up,
                "flakes": st.flakes.iter().map(|(f, (t, gaps))| {
                    let t = crate::timestamp::format_rfc3339_seconds(*t);
                    (f.clone(), serde_json::json!({"last_sync": t, "gaps": gaps}))
                }).collect::<serde_json::Map<_, _>>(),
            });
            let resp = Response::from_string(body.to_string())
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap());
            respond(app, req, resp);
            return;
        }
        "metrics" => {
            let mut body = String::new();
            metrics(app, &mut body).expect("writing to a String cannot fail");
            let resp = Response::from_string(body).with_header(
                Header::from_bytes("Content-Type", "text/plain; version=0.0.4").unwrap(),
            );
            respond(app, req, resp);
            return;
        }
        _ => {}
    }
    // Decoded whole before routing, as a bucket turns a URL into a key, so
    // one URL names the same alias here and in the remote cache (ADR-0020).
    let key = percent_decode(path);
    if let Some(rest) = key.as_deref().and_then(|k| k.strip_prefix("latest/")) {
        // The answer changes with every generation, and a miss may not last:
        // neither may be cached on the way to the reader.
        let no_store = Header::from_bytes("Cache-Control", "no-store").unwrap();
        match latest_file(&app.store, rest) {
            Ok(Some(f)) => respond(app, req, Response::from_file(f).with_header(no_store)),
            Ok(None) => respond(app, req, text(404, "not found").with_header(no_store)),
            Err(e) => {
                tracing::error!(path, error = %e, "latest lookup failed");
                respond(app, req, text(500, "io error").with_header(no_store))
            }
        };
        return;
    }
    let stored = || object_path(&app.store, path).filter(|p| p.is_file());
    let mut file = stored();
    let mut answer = None;
    let peer = query_has(req.url(), "peer=1");
    if file.is_none()
        && let Some(pull) = &app.pull
    {
        match req.method() {
            Method::Get => {
                if let Some(hash) = path.strip_suffix(".narinfo") {
                    answer = Some(pull.narinfo(hash, peer));
                } else if let Some(name) = path.strip_prefix("nar/") {
                    pull.join(name);
                    file = stored();
                }
            }
            // A plain HEAD reports what the store holds; writers decide what
            // to upload by it (ADR-0011).
            Method::Head if query_has(req.url(), "lookup=1") => {
                if let Some(hash) = path.strip_suffix(".narinfo") {
                    answer = Some(pull.lookup_only(hash, peer));
                }
            }
            _ => {}
        }
    }
    let found = matches!(answer, Some(Answer::Found(_)));
    if path.ends_with(".narinfo") {
        bump(if file.is_some() || found {
            &app.counters.narinfo_hits
        } else {
            &app.counters.narinfo_misses
        });
    }
    match answer {
        Some(Answer::Found(narinfo)) => {
            respond(app, req, text(200, &narinfo));
            return;
        }
        // Nix may only ever see `404` for a miss (ADR-0011); a peer learns
        // that the lookup decided nothing, so it goes on (ADR-0021).
        Some(Answer::Inconclusive) if peer => {
            let header = Header::from_bytes(PEER_HEADER, INCONCLUSIVE).unwrap();
            respond(app, req, text(503, "inconclusive").with_header(header));
            return;
        }
        _ => {}
    }
    // Only NAR bodies count as served bytes; narinfos are noise next to them.
    let nar = *req.method() == Method::Get && path.starts_with("nar/");
    match file {
        Some(p) => match std::fs::File::open(&p) {
            Ok(f) => {
                // A read is a use, which eviction goes by; a manifest is not
                // a path.
                if app.lru.is_some() && !path.starts_with("roots/") {
                    crate::store::mark_used(&f);
                }
                let len = f.metadata().map_or(0, |m| m.len());
                if respond(app, req, Response::from_file(f)) && nar {
                    app.counters.bytes_served.fetch_add(len, Ordering::Relaxed);
                }
            }
            Err(e) => {
                tracing::error!(path, error = %e, "open failed");
                respond(app, req, text(500, "io error"));
            }
        },
        None => {
            respond(app, req, text(404, "not found"));
        }
    }
}

/// Prometheus text exposition (format 0.0.4). Leaves out `store_bytes`: it
/// walks the whole store, which a scrape every few seconds should not do. The
/// NAR age scan only reads `nar/`, and is cached for `AGE_SCAN_TTL`.
fn metrics(app: &App, o: &mut String) -> std::fmt::Result {
    use std::fmt::Write;
    fn head(o: &mut String, name: &str, kind: &str, help: &str) -> std::fmt::Result {
        writeln!(o, "# HELP {name} {help}\n# TYPE {name} {kind}")
    }
    let secs = |t: SystemTime| t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let c = &app.counters;

    head(
        o,
        "kasha_build_info",
        "gauge",
        "Always 1; the version label is the running kasha's.",
    )?;
    writeln!(
        o,
        "kasha_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    )?;

    head(o, "kasha_objects", "gauge", "Narinfos in the box's index.")?;
    writeln!(o, "kasha_objects {}", app.store.len())?;

    match app.store.filesystem() {
        Ok((size, avail)) => {
            for (name, help, v) in [
                (
                    "kasha_store_filesystem_size_bytes",
                    "Size of the filesystem holding the store root.",
                    size,
                ),
                (
                    "kasha_store_filesystem_avail_bytes",
                    "Bytes of the filesystem holding the store root that the box can still write.",
                    avail,
                ),
            ] {
                head(o, name, "gauge", help)?;
                writeln!(o, "{name} {v}")?;
            }
        }
        Err(e) => tracing::warn!(error = %e, "statvfs of the store root failed"),
    }

    {
        let http = c.http.lock().unwrap();
        head(
            o,
            "kasha_http_responses_total",
            "counter",
            "Responses by method, route (narinfo, nar, manifest, nix-cache-info, status, metrics, other) and status code.",
        )?;
        for ((method, route, code), v) in &http.responses {
            writeln!(
                o,
                "kasha_http_responses_total{{method=\"{method}\",route=\"{route}\",code=\"{code}\"}} {v}"
            )?;
        }
        head(
            o,
            "kasha_http_request_duration_seconds",
            "histogram",
            "Time from taking a request on to its response written, by method and route: pull-through waits and the transfer to the client included, waiting for a slot not.",
        )?;
        for ((method, route), h) in &http.durations {
            h.write(
                o,
                "kasha_http_request_duration_seconds",
                &format!("method=\"{method}\",route=\"{route}\""),
            )?;
        }
    }
    let max_inflight = n(&c.max_inflight);
    if max_inflight > 0 {
        head(
            o,
            "kasha_http_inflight_requests",
            "gauge",
            "Requests holding one of the KASHA_MAX_INFLIGHT slots.",
        )?;
        writeln!(o, "kasha_http_inflight_requests {}", n(&c.inflight))?;
        head(
            o,
            "kasha_http_max_inflight_requests",
            "gauge",
            "The cap on requests in flight (KASHA_MAX_INFLIGHT).",
        )?;
        writeln!(o, "kasha_http_max_inflight_requests {max_inflight}")?;
    }

    {
        let st = app.status.lock().unwrap();
        head(
            o,
            "kasha_pending_mirror_up",
            "gauge",
            "Local-origin generations the last mirror-up pass could not mirror up.",
        )?;
        writeln!(o, "kasha_pending_mirror_up {}", st.pending_mirror_up)?;
        // Only on a box that mirrors: 0 would read as "idle" on one without a remote.
        if st.mirror_up_loop {
            let queued = n(&c.mirror_up_queued);
            head(
                o,
                "kasha_mirror_up_in_progress",
                "gauge",
                "1 while a mirror-up pass is uploading generations.",
            )?;
            writeln!(o, "kasha_mirror_up_in_progress {}", u8::from(queued > 0))?;
            head(
                o,
                "kasha_mirror_up_queued_generations",
                "gauge",
                "Generations the running mirror-up pass has not finished yet, the one uploading included.",
            )?;
            writeln!(o, "kasha_mirror_up_queued_generations {queued}")?;
            // Absent until the first pass ends: 0 would read as "stale since 1970".
            if let Some(t) = st.last_mirror_up {
                head(
                    o,
                    "kasha_mirror_up_last_pass_timestamp_seconds",
                    "gauge",
                    "End of the last mirror-up pass that ran to completion.",
                )?;
                writeln!(o, "kasha_mirror_up_last_pass_timestamp_seconds {}", secs(t))?;
            }
            head(
                o,
                "kasha_mirror_up_generations_total",
                "counter",
                "Local-origin generations mirror-up tried, by result (mirrored, deferred: retried next pass).",
            )?;
            for (result, v) in [
                ("mirrored", &c.mirror_up_mirrored),
                ("deferred", &c.mirror_up_deferred),
            ] {
                writeln!(
                    o,
                    "kasha_mirror_up_generations_total{{result=\"{result}\"}} {}",
                    n(v)
                )?;
            }
            head(
                o,
                "kasha_mirror_up_paths_total",
                "counter",
                "Closure paths mirror-up checked, by result (uploaded, present: the remote already had it).",
            )?;
            for (result, v) in [
                ("uploaded", &c.mirror_up_uploaded),
                ("present", &c.mirror_up_present),
            ] {
                writeln!(
                    o,
                    "kasha_mirror_up_paths_total{{result=\"{result}\"}} {}",
                    n(v)
                )?;
            }
        }
        head(
            o,
            "kasha_flake_last_sync_timestamp_seconds",
            "gauge",
            "End of the last mirror-down cycle that covered the flake.",
        )?;
        for (f, (t, _)) in &st.flakes {
            let f = label(f);
            writeln!(
                o,
                "kasha_flake_last_sync_timestamp_seconds{{flake=\"{f}\"}} {}",
                secs(*t)
            )?;
        }
        head(
            o,
            "kasha_flake_gaps",
            "gauge",
            "Closure paths in the flake's manifests that no source could supply.",
        )?;
        for (f, (_, gaps)) in &st.flakes {
            writeln!(o, "kasha_flake_gaps{{flake=\"{}\"}} {gaps}", label(f))?;
        }
        head(
            o,
            "kasha_generation_published_timestamp_seconds",
            "gauge",
            "Manifest timestamp of the newest generation on the box, per flake and branch.",
        )?;
        for ((f, b), g) in &st.generations {
            writeln!(
                o,
                "kasha_generation_published_timestamp_seconds{{flake=\"{}\",branch=\"{}\"}} {}",
                label(f),
                label(b),
                secs(g.published)
            )?;
        }
        head(
            o,
            "kasha_generation_arrived_timestamp_seconds",
            "gauge",
            "When the box last stored a new generation, per flake and branch.",
        )?;
        for ((f, b), g) in &st.generations {
            writeln!(
                o,
                "kasha_generation_arrived_timestamp_seconds{{flake=\"{}\",branch=\"{}\"}} {}",
                label(f),
                label(b),
                secs(g.arrived)
            )?;
        }
    }

    head(
        o,
        "kasha_narinfo_requests_total",
        "counter",
        "Narinfo GET/HEAD requests by result.",
    )?;
    writeln!(
        o,
        "kasha_narinfo_requests_total{{result=\"hit\"}} {}",
        n(&c.narinfo_hits)
    )?;
    writeln!(
        o,
        "kasha_narinfo_requests_total{{result=\"miss\"}} {}",
        n(&c.narinfo_misses)
    )?;
    head(
        o,
        "kasha_ingest_requests_total",
        "counter",
        "PUT requests by result.",
    )?;
    for (result, v) in [
        ("accepted", &c.ingest_accepted),
        ("rejected", &c.ingest_rejected),
        ("unauthorized", &c.ingest_unauthorized),
    ] {
        writeln!(
            o,
            "kasha_ingest_requests_total{{result=\"{result}\"}} {}",
            n(v)
        )?;
    }

    // Absent until the store's first sweep: 0 would read as "stale since 1970".
    if let Some(t) = app.store.last_sweep() {
        head(
            o,
            "kasha_last_sweep_timestamp_seconds",
            "gauge",
            "Start of the last box GC sweep attempt.",
        )?;
        writeln!(o, "kasha_last_sweep_timestamp_seconds {}", secs(t))?;
    }
    head(
        o,
        "kasha_sweep_deleted_objects_total",
        "counter",
        "Narinfos and NARs deleted by box GC sweeps since start.",
    )?;
    writeln!(
        o,
        "kasha_sweep_deleted_objects_total {}",
        n(&c.sweep_deleted)
    )?;

    if let Some(lru) = &app.lru {
        head(
            o,
            "kasha_unlisted_max_bytes",
            "gauge",
            "The cap on unlisted paths (KASHA_UNLISTED_MAX_BYTES).",
        )?;
        writeln!(o, "kasha_unlisted_max_bytes {}", lru.max_bytes)?;
        for (name, kind, help, v) in [
            (
                "kasha_unlisted_bytes",
                "gauge",
                "Bytes of unlisted paths (narinfos no retained manifest lists, and the NARs only they name) after the last eviction pass.",
                &lru.bytes,
            ),
            (
                "kasha_unlisted_paths",
                "gauge",
                "Unlisted paths after the last eviction pass.",
                &lru.paths,
            ),
            (
                "kasha_unlisted_evictions_total",
                "counter",
                "Unlisted paths evicted since start.",
                &lru.evicted,
            ),
            (
                "kasha_unlisted_evicted_bytes_total",
                "counter",
                "Bytes of the narinfos and NARs eviction removed since start.",
                &lru.evicted_bytes,
            ),
        ] {
            head(o, name, kind, help)?;
            writeln!(o, "{name} {}", n(v))?;
        }
    }

    head(
        o,
        "kasha_nar_bytes_total",
        "counter",
        "NAR bytes moved, by direction (down/up: mirror, pull: pull-through, served: to clients, ingest: pushed in).",
    )?;
    for (labels, v) in [
        ("direction=\"down\",source=\"remote\"", &c.bytes_down_remote),
        (
            "direction=\"down\",source=\"upstream\"",
            &c.bytes_down_upstream,
        ),
        ("direction=\"up\"", &c.bytes_up),
        ("direction=\"served\"", &c.bytes_served),
        ("direction=\"ingest\"", &c.bytes_ingested),
    ] {
        writeln!(o, "kasha_nar_bytes_total{{{labels}}} {}", n(v))?;
    }

    if let Some(pull) = &app.pull {
        let p = &pull.stats;
        for (labels, v) in [
            ("direction=\"pull\",source=\"remote\"", &p.bytes_remote),
            ("direction=\"pull\",source=\"upstream\"", &p.bytes_upstream),
            ("direction=\"pull\",source=\"peer\"", &p.bytes_peer),
        ] {
            writeln!(o, "kasha_nar_bytes_total{{{labels}}} {}", n(v))?;
        }
        head(
            o,
            "kasha_pull_through_lookups_total",
            "counter",
            "Narinfo misses handled by pull-through, by result (found: a source had it, miss: no source had it, negative: a remembered miss, failed: a source could not answer, capped: over the pending cap, busy: too many narinfo requests already wait on a lookup).",
        )?;
        for (result, v) in [
            ("found", &p.found),
            ("miss", &p.missed),
            ("negative", &p.negative),
            ("failed", &p.failed),
            ("capped", &p.capped),
            ("busy", &p.busy),
        ] {
            writeln!(
                o,
                "kasha_pull_through_lookups_total{{result=\"{result}\"}} {}",
                n(v)
            )?;
        }
        head(
            o,
            "kasha_pull_through_peer_lookups_total",
            "counter",
            "This box's narinfo requests to peers of its cluster, by result (found, miss: the peer had it from no source, inconclusive: the peer could not decide, failed: no answer, the peer is marked down, skipped: marked down, not asked).",
        )?;
        for (result, v) in [
            ("found", &p.peer_found),
            ("miss", &p.peer_miss),
            ("inconclusive", &p.peer_inconclusive),
            ("failed", &p.peer_failed),
            ("skipped", &p.peer_skipped),
        ] {
            writeln!(
                o,
                "kasha_pull_through_peer_lookups_total{{result=\"{result}\"}} {}",
                n(v)
            )?;
        }
        head(
            o,
            "kasha_pull_through_nar_waits_total",
            "counter",
            "NAR requests for a download in flight, by result (waited: held until it ended, busy: turned away, too many already wait).",
        )?;
        for (result, v) in [("waited", &p.nar_waited), ("busy", &p.nar_busy)] {
            writeln!(
                o,
                "kasha_pull_through_nar_waits_total{{result=\"{result}\"}} {}",
                n(v)
            )?;
        }
        head(
            o,
            "kasha_pull_through_fetches_total",
            "counter",
            "Background fetches ended, by result (abandoned: the path was stored by another route first).",
        )?;
        for (result, v) in [
            ("stored", &p.stored),
            ("failed", &p.fetch_failed),
            ("abandoned", &p.abandoned),
        ] {
            writeln!(
                o,
                "kasha_pull_through_fetches_total{{result=\"{result}\"}} {}",
                n(v)
            )?;
        }
        let (pending, queued, down) = pull.gauges();
        head(
            o,
            "kasha_pull_through_pending",
            "gauge",
            "Narinfos answered whose NAR is not stored yet.",
        )?;
        writeln!(o, "kasha_pull_through_pending {pending}")?;
        head(
            o,
            "kasha_pull_through_queued",
            "gauge",
            "Pending narinfos whose download has not started.",
        )?;
        writeln!(o, "kasha_pull_through_queued {queued}")?;
        head(
            o,
            "kasha_pull_through_sources_down",
            "gauge",
            "Sources whose last narinfo request failed; lookups skip them for 30 s at a time.",
        )?;
        writeln!(o, "kasha_pull_through_sources_down {down}")?;
        head(
            o,
            "kasha_pull_through_lookup_duration_seconds",
            "histogram",
            "Narinfo lookups on a source, by source (remote: the remote cache, peer: any peer of the cluster, else the upstream's host), whatever the answer.",
        )?;
        for (source, h) in p.lookup_durations.lock().unwrap().iter() {
            h.write(
                o,
                "kasha_pull_through_lookup_duration_seconds",
                &format!("source=\"{}\"", label(source)),
            )?;
        }
    }

    if let Some(r) = &app.reencode {
        let s = &r.stats;
        head(
            o,
            "kasha_reencode_paths_total",
            "counter",
            "Paths whose NAR the re-encoder took on, by result (reencoded: stored as zstd and the narinfo swapped, failed: the NAR failed its check or cannot be decoded, not tried again until restart, lost: the narinfo changed meanwhile, error: a store error, tried again).",
        )?;
        for (result, v) in [
            ("reencoded", &s.reencoded),
            ("failed", &s.failed),
            ("lost", &s.lost),
            ("error", &s.errors),
        ] {
            writeln!(
                o,
                "kasha_reencode_paths_total{{result=\"{result}\"}} {}",
                n(v)
            )?;
        }
        head(
            o,
            "kasha_reencode_bytes_total",
            "counter",
            "Bytes of re-encoded NAR files (old: the file as stored before, new: the zstd file the narinfo names now).",
        )?;
        for (file, v) in [("old", &s.bytes_old), ("new", &s.bytes_new)] {
            writeln!(o, "kasha_reencode_bytes_total{{file=\"{file}\"}} {}", n(v))?;
        }
    }

    head(
        o,
        "kasha_nar_stored_total",
        "counter",
        "NAR files stored, by how they arrived (ingest: pushed in, by file name; down: mirror-down; pull: pull-through, stored as zstd) and the encoding they arrived in.",
    )?;
    let pulled = app.pull.as_ref().map(|p| ("pull", &p.stats.nars_stored));
    for (direction, by) in [("ingest", &c.nars_ingested), ("down", &c.nars_down)]
        .into_iter()
        .chain(pulled)
    {
        for (compression, v) in COMPRESSIONS.iter().zip(&by.0) {
            writeln!(
                o,
                "kasha_nar_stored_total{{direction=\"{direction}\",compression=\"{compression}\"}} {}",
                n(v)
            )?;
        }
    }

    let ages = app.age_stats();
    head(
        o,
        "kasha_nar_age_objects",
        "gauge",
        "NARs on disk by age since the box stored them (cumulative, le in seconds).",
    )?;
    let le = |i: usize| AGE_BUCKETS.get(i).map_or("+Inf".into(), u64::to_string);
    let mut acc = 0;
    for (i, (count, _)) in ages.buckets.iter().enumerate() {
        acc += count;
        writeln!(o, "kasha_nar_age_objects{{le=\"{}\"}} {acc}", le(i))?;
    }
    head(
        o,
        "kasha_nar_age_bytes",
        "gauge",
        "NAR bytes on disk by age since the box stored them (cumulative, le in seconds).",
    )?;
    let mut acc = 0;
    for (i, (_, bytes)) in ages.buckets.iter().enumerate() {
        acc += bytes;
        writeln!(o, "kasha_nar_age_bytes{{le=\"{}\"}} {acc}", le(i))?;
    }
    for (name, help, pick) in [
        (
            "kasha_nar_compression_objects",
            "NARs on disk by the encoding their file name says, from the same scan as kasha_nar_age_objects.",
            (|c: &(u64, u64)| c.0) as fn(&(u64, u64)) -> u64,
        ),
        (
            "kasha_nar_compression_bytes",
            "NAR bytes on disk by the encoding their file name says.",
            |c: &(u64, u64)| c.1,
        ),
    ] {
        head(o, name, "gauge", help)?;
        for (compression, c) in COMPRESSIONS.iter().zip(&ages.compressions) {
            writeln!(o, "{name}{{compression=\"{compression}\"}} {}", pick(c))?;
        }
    }
    // Absent on an empty store, like the sweep stamp.
    if let (Some(oldest), Some(newest)) = (ages.oldest, ages.newest) {
        head(
            o,
            "kasha_nar_oldest_timestamp_seconds",
            "gauge",
            "mtime of the oldest NAR on disk.",
        )?;
        writeln!(o, "kasha_nar_oldest_timestamp_seconds {}", secs(oldest))?;
        head(
            o,
            "kasha_nar_newest_timestamp_seconds",
            "gauge",
            "mtime of the newest NAR on disk.",
        )?;
        writeln!(o, "kasha_nar_newest_timestamp_seconds {}", secs(newest))?;
    }
    Ok(())
}

/// Escape a Prometheus label value; flake names come from remote manifests.
fn label(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

/// Map a URL path onto a store file, refusing traversal.
fn object_path(store: &Store, path: &str) -> Option<std::path::PathBuf> {
    if let Some(hash) = path.strip_suffix(".narinfo") {
        return store.narinfo_path(hash).ok();
    }
    if let Some(file) = path.strip_prefix("nar/") {
        return store.nar_path(file).ok();
    }
    if let Some(rest) = path.strip_prefix("roots/") {
        let (flake, file) = rest.rsplit_once('/')?;
        let gen_id = file.strip_suffix(".json")?;
        return store.manifest_path(flake, gen_id).ok();
    }
    None
}

/// The newest stored manifest for the alias key `latest/<rest>`, already
/// percent-decoded.
fn latest_file(store: &Store, rest: &str) -> Result<Option<std::fs::File>> {
    let Some((flake, branch, attr)) = crate::manifest::latest_group(rest) else {
        return Ok(None);
    };
    store.latest_manifest(&flake, &branch, &attr)
}

/// `%XX` escapes to bytes; `None` for a malformed escape or non-UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn ingest(app: &App, req: &mut Request, path: &str) -> Result<String> {
    if let Some(hash) = path.strip_suffix(".narinfo") {
        let mut raw = Vec::new();
        req.as_reader().read_to_end(&mut raw)?;
        let text = std::str::from_utf8(&raw).context("narinfo not utf-8")?;
        let info = NarInfo::parse(text)?;
        anyhow::ensure!(
            info.store_hash() == hash,
            "narinfo StorePath hash {} does not match URL {}",
            info.store_hash(),
            hash
        );
        anyhow::ensure!(
            info.verify(&app.keys),
            "neither a trusted signature nor a valid content address on {} (sig keys: {:?}, CA: {:?})",
            info.store_path,
            info.sig_key_names(),
            info.ca
        );
        app.store.put_narinfo(&info, &raw)?;
        tracing::info!(hash, "ingested narinfo");
        return Ok("narinfo stored".into());
    }
    if let Some(file) = path.strip_prefix("nar/") {
        let n = app.store.put_nar(file, req.as_reader())?;
        app.counters.bytes_ingested.fetch_add(n, Ordering::Relaxed);
        // Its narinfo may not be here yet, so the name tells the encoding.
        app.counters
            .nars_ingested
            .bump(crate::store::compression_of(file));
        tracing::info!(file, bytes = n, "ingested nar");
        return Ok("nar stored".into());
    }
    if let Some(rest) = path.strip_prefix("roots/") {
        let (flake, file) = rest
            .rsplit_once('/')
            .context("manifest path must be roots/<flake>/<gen>.json")?;
        let gen_id = file
            .strip_suffix(".json")
            .context("manifest must be .json")?;
        let mut raw = Vec::new();
        req.as_reader().read_to_end(&mut raw)?;
        let m = Manifest::parse(&raw)?;
        anyhow::ensure!(
            m.flake == flake && m.gen_id == gen_id,
            "manifest fields ({}, {}) do not match URL ({flake}, {gen_id})",
            m.flake,
            m.gen_id
        );
        app.store.put_local_manifest(&m, &raw)?;
        tracing::info!(flake, gen = gen_id, "ingested manifest (local-origin)");
        return Ok("manifest stored".into());
    }
    anyhow::bail!("no such write endpoint: /{path}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use data_encoding::BASE64;
    use ed25519_dalek::{Signer, SigningKey};

    /// Spin a real server on an ephemeral port; return its base URL.
    fn spawn(app: Arc<App>) -> String {
        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                handle(&app, req)
            }
        });
        format!("http://{addr}")
    }

    fn signed_narinfo(sk: &SigningKey) -> (String, String) {
        let body = "StorePath: /nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-pkg-1.0\n\
URL: nar/deadbeef.nar.xz\n\
Compression: xz\n\
NarHash: sha256:00g966jlz9h37xkb9pmr3rc700i4k19mkyqm3gmwvlaik16qam5x\n\
NarSize: 42\n\
References: \n";
        let n = NarInfo::parse(body).unwrap();
        let sig = sk.sign(n.fingerprint().as_bytes());
        (
            format!("{body}Sig: test-1:{}\n", BASE64.encode(&sig.to_bytes())),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
        )
    }

    #[test]
    fn slots_bound_concurrency_and_release_on_drop() {
        use std::time::Duration;
        let gauge = Arc::new(AtomicU64::new(0));
        let slots = Arc::new(Slots::new(1, gauge.clone()));
        let held = slots.acquire();
        assert_eq!(gauge.load(Ordering::Relaxed), 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = Arc::clone(&slots);
        std::thread::spawn(move || {
            let _slot = waiting.acquire();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "acquire handed out more slots than the cap"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("dropping a slot did not release it");
        // The waiter took the freed slot and has dropped it again.
        eventually_zero(&gauge);
    }

    fn eventually_zero(gauge: &AtomicU64) {
        for _ in 0..250 {
            if gauge.load(Ordering::Relaxed) == 0 {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("in-flight gauge stuck at {}", gauge.load(Ordering::Relaxed));
    }

    #[test]
    fn histogram_writes_cumulative_buckets_sum_and_count() {
        let mut h = Histogram::default();
        for ms in [1, 200, 1_000_000] {
            h.observe(Duration::from_millis(ms));
        }
        let mut o = String::new();
        h.write(&mut o, "x", "a=\"b\"").unwrap();
        for line in [
            "x_bucket{a=\"b\",le=\"0.005\"} 1",
            "x_bucket{a=\"b\",le=\"0.1\"} 1",
            "x_bucket{a=\"b\",le=\"0.25\"} 2",
            "x_bucket{a=\"b\",le=\"300\"} 2",
            "x_bucket{a=\"b\",le=\"+Inf\"} 3",
            "x_sum{a=\"b\"} 1000.201",
            "x_count{a=\"b\"} 3",
        ] {
            assert!(o.lines().any(|l| l == line), "missing {line:?} in:\n{o}");
        }
    }

    #[test]
    fn route_label_never_carries_the_path() {
        for (path, route) in [
            ("abc.narinfo", "narinfo"),
            ("nar/x.nar.zst", "nar"),
            ("roots/f/g.json", "manifest"),
            ("latest/f/main/a.json", "latest"),
            ("metrics", "metrics"),
            ("anything/else", "other"),
        ] {
            assert_eq!(route_label(path), route);
        }
        assert_eq!(url_path("/a.narinfo?x=1"), "a.narinfo");
    }

    #[test]
    fn lookup_is_requested_only_by_the_exact_pair() {
        assert!(query_has("/a.narinfo?lookup=1", "lookup=1"));
        assert!(query_has("/a.narinfo?x=1&lookup=1", "lookup=1"));
        assert!(!query_has("/a.narinfo", "lookup=1"));
        assert!(!query_has("/a.narinfo?lookup=0", "lookup=1"));
        assert!(!query_has("/a.narinfo?lookup", "lookup=1"));
        assert!(!query_has("/lookup=1.narinfo", "lookup=1"));
    }

    #[test]
    fn latest_route_serves_the_newest_manifest_of_the_group() {
        let dir = std::env::temp_dir().join(format!("kasha-latest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&dir).unwrap();
        for (gen_id, branch, ts) in [
            ("g1", "feat/x", "2026-08-20T10:00:00Z"),
            ("g2", "feat/x", "2026-08-21T10:00:00Z"),
            ("g3", "main", "2026-08-22T10:00:00Z"),
            ("g4", "main", "2026-08-23T10:00:00Z"),
            ("g5", "main", "2026-08-24T10:00:00Z"),
        ] {
            let m = crate::manifest::Manifest {
                version: 3,
                flake: if gen_id == "g5" {
                    "github.com/zebradil/znix".into()
                } else {
                    "znix".into()
                },
                gen_id: gen_id.into(),
                branch: branch.into(),
                attr: if gen_id == "g4" {
                    "host debug".into()
                } else {
                    "checks.x86_64-linux.a".into()
                },
                timestamp: ts.into(),
                closure: vec!["/nix/store/v4f0jj9sz97ckskvacf40llz4nfr19jf-hello-2.12.3".into()],
            };
            store
                .put_manifest(&m, &serde_json::to_vec(&m).unwrap())
                .unwrap();
        }
        let gen_of = |p: &str| {
            let key = percent_decode(p)?;
            latest_file(&store, key.strip_prefix("latest/").unwrap())
                .unwrap()
                .map(|mut f| {
                    let mut raw = Vec::new();
                    f.read_to_end(&mut raw).unwrap();
                    crate::manifest::Manifest::parse(&raw).unwrap().gen_id
                })
        };
        assert_eq!(
            gen_of("latest/znix/-/feat/x/checks.x86_64-linux.a.json").as_deref(),
            Some("g2")
        );
        assert_eq!(
            gen_of("latest/znix/-/feat%2Fx/checks.x86_64-linux.a.json").as_deref(),
            Some("g2")
        );
        assert_eq!(
            gen_of("latest/znix/-/main/checks.x86_64-linux.a.json").as_deref(),
            Some("g3")
        );
        assert_eq!(
            gen_of("latest/znix/-/main/host%20debug.json").as_deref(),
            Some("g4")
        );
        assert_eq!(gen_of("latest/znix/-/main/other.json"), None);
        assert_eq!(gen_of("latest/znix/-/x/../main/host%20debug.json"), None);
        assert_eq!(gen_of("latest/znix/-/main/a%2Fb.json"), None);
        assert_eq!(gen_of("latest/znix/-/main/bad%zz.json"), None);
        assert_eq!(gen_of("latest/znix.json"), None);
        for url in [
            "latest/github.com/zebradil/znix/-/main/checks.x86_64-linux.a.json",
            "latest/github.com%2Fzebradil/znix/-/main/checks.x86_64-linux.a.json",
        ] {
            assert_eq!(gen_of(url).as_deref(), Some("g5"), "{url}");
        }
        assert_eq!(percent_decode("a%20b%2f"), Some("a b/".into()));
        assert_eq!(percent_decode("%+1"), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn label_escapes_quote_backslash_newline() {
        assert_eq!(label("a\"b\\c\nd"), r#"a\"b\\c\nd"#);
    }

    #[test]
    fn push_and_serve_owner_repo_manifest() {
        let dir = std::env::temp_dir().join(format!("kasha-srv-nested-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let app = Arc::new(App {
            store: Arc::new(Store::open(&dir).unwrap()),
            keys: vec![],
            token: Some("s3cret".into()),
            status: Mutex::new(Status::default()),
            counters: Counters::default(),
            ages: Default::default(),
            priority: 10,
            pull: None,
            lru: None,
            reencode: None,
        });
        let base = spawn(app.clone());
        let agent = ureq::Agent::new_with_defaults();
        let nested = serde_json::json!({
            "version": 3, "flake": "acme/tools", "gen": "main-abc-x", "branch": "main",
            "attr": "x", "timestamp": "2026-08-20T10:00:00Z",
            "closure": ["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-pkg-1.0"],
        });
        agent
            .put(format!("{base}/roots/acme/tools/main-abc-x.json"))
            .header("Authorization", "Bearer s3cret")
            .send(nested.to_string().as_bytes())
            .unwrap();
        assert!(app.store.is_local_origin("acme/tools", "main-abc-x"));
        let served = agent
            .get(format!("{base}/roots/acme/tools/main-abc-x.json"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        assert_eq!(served, nested.to_string());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn push_then_substitute_roundtrip() {
        let dir = std::env::temp_dir().join(format!("kasha-srv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sk = SigningKey::from_bytes(&[3u8; 32]);
        let pk = format!("test-1:{}", BASE64.encode(sk.verifying_key().as_bytes()));
        let app = Arc::new(App {
            store: Arc::new(Store::open(&dir).unwrap()),
            keys: vec![PubKey::parse(&pk).unwrap()],
            token: Some("s3cret".into()),
            status: Mutex::new(Status::default()),
            counters: Counters::default(),
            ages: Default::default(),
            priority: 10,
            pull: None,
            lru: None,
            reencode: None,
        });
        let base = spawn(app.clone());
        let agent = ureq::Agent::new_with_defaults();

        // Cache info + 404 miss.
        let info = agent
            .get(format!("{base}/nix-cache-info"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        assert!(info.contains("StoreDir: /nix/store"));
        assert_eq!(
            agent
                .get(format!("{base}/nope.narinfo"))
                .call()
                .unwrap_err_status(),
            404
        );

        let (narinfo, hash) = signed_narinfo(&sk);

        // Unauthenticated PUT refused.
        assert_eq!(
            agent
                .put(format!("{base}/{hash}.narinfo"))
                .send(narinfo.as_bytes())
                .unwrap_err_status(),
            401
        );

        // Authenticated PUTs: nar, narinfo, manifest.
        let auth = ("Authorization", "Bearer s3cret");
        agent
            .put(format!("{base}/nar/deadbeef.nar.xz"))
            .header(auth.0, auth.1)
            .send(&b"NARBYTES"[..])
            .unwrap();
        agent
            .put(format!("{base}/{hash}.narinfo"))
            .header(auth.0, auth.1)
            .send(narinfo.as_bytes())
            .unwrap();
        let manifest = serde_json::json!({
            "version": 3, "flake": "znix", "gen": "main-abc-x", "branch": "main",
            "attr": "x", "timestamp": "2026-08-20T10:00:00Z",
            "closure": ["/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-pkg-1.0"],
        });
        agent
            .put(format!("{base}/roots/znix/main-abc-x.json"))
            .header(auth.0, auth.1)
            .send(manifest.to_string().as_bytes())
            .unwrap();
        assert!(app.store.is_local_origin("znix", "main-abc-x"));

        // Basic auth (netrc-style: any user, password = token).
        let basic = data_encoding::BASE64.encode(b"nix:s3cret");
        agent
            .put(format!("{base}/nar/other.nar.xz"))
            .header("Authorization", format!("Basic {basic}"))
            .send(&b"X"[..])
            .unwrap();

        // Tampered narinfo (bad sig) refused.
        let bad = narinfo.replace("NarSize: 42", "NarSize: 43");
        assert_eq!(
            agent
                .put(format!("{base}/{hash}.narinfo"))
                .header(auth.0, auth.1)
                .send(bad.as_bytes())
                .unwrap_err_status(),
            400
        );

        // Substitute path: GET narinfo + nar back byte-identical.
        let got = agent
            .get(format!("{base}/{hash}.narinfo"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        assert_eq!(got, narinfo);
        let mut nar = Vec::new();
        agent
            .get(format!("{base}/nar/deadbeef.nar.xz"))
            .call()
            .unwrap()
            .body_mut()
            .as_reader()
            .read_to_end(&mut nar)
            .unwrap();
        assert_eq!(nar, b"NARBYTES");

        // Traversal refused.
        assert_eq!(
            agent
                .get(format!("{base}/nar/..%2f..%2fetc"))
                .call()
                .unwrap_err_status(),
            404
        );

        // Status JSON.
        let st = agent
            .get(format!("{base}/status"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&st).unwrap();
        assert_eq!(v["objects"], 1);

        // Metrics: counters reflect the requests above.
        app.status.lock().unwrap().flakes.insert(
            "znix".into(),
            (
                UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000),
                2,
            ),
        );
        app.status.lock().unwrap().generations.insert(
            ("znix".into(), "main".into()),
            crate::mirror::Newest {
                published: UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000),
                arrived: UNIX_EPOCH + std::time::Duration::from_secs(1_650_000_000),
            },
        );
        app.status.lock().unwrap().mirror_up_loop = true;
        app.status.lock().unwrap().last_mirror_up =
            Some(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_100));
        app.counters.mirror_up_queued.store(3, Ordering::Relaxed);
        app.counters.mirror_up_present.store(5, Ordering::Relaxed);
        // Served bytes are counted after the response is written, so the NAR
        // GET's handler can still be finishing when the client has its body.
        // Durations too, recorded once the response is out.
        let served = "kasha_nar_bytes_total{direction=\"served\"} 8";
        let nar_gets = "kasha_http_request_duration_seconds_count{method=\"GET\",route=\"nar\"} 2";
        let mut m = String::new();
        for _ in 0..50 {
            let resp = agent.get(format!("{base}/metrics")).call().unwrap();
            assert_eq!(resp.status(), 200);
            m = resp.into_body().read_to_string().unwrap();
            if [served, nar_gets]
                .iter()
                .all(|w| m.lines().any(|l| l == *w))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        for line in [
            "# TYPE kasha_objects gauge",
            "kasha_objects 1",
            "kasha_pending_mirror_up 0",
            "kasha_mirror_up_in_progress 1",
            "kasha_mirror_up_queued_generations 3",
            "kasha_mirror_up_last_pass_timestamp_seconds 1700000100",
            "kasha_mirror_up_generations_total{result=\"mirrored\"} 0",
            "kasha_mirror_up_paths_total{result=\"present\"} 5",
            "kasha_flake_last_sync_timestamp_seconds{flake=\"znix\"} 1700000000",
            "kasha_flake_gaps{flake=\"znix\"} 2",
            "# TYPE kasha_narinfo_requests_total counter",
            "kasha_narinfo_requests_total{result=\"hit\"} 1",
            "kasha_narinfo_requests_total{result=\"miss\"} 1",
            "kasha_ingest_requests_total{result=\"accepted\"} 4",
            "kasha_ingest_requests_total{result=\"rejected\"} 1",
            "kasha_ingest_requests_total{result=\"unauthorized\"} 1",
            "kasha_sweep_deleted_objects_total 0",
            "kasha_generation_published_timestamp_seconds{flake=\"znix\",branch=\"main\"} 1600000000",
            "kasha_generation_arrived_timestamp_seconds{flake=\"znix\",branch=\"main\"} 1650000000",
            "# TYPE kasha_nar_bytes_total counter",
            served,
            "kasha_nar_bytes_total{direction=\"ingest\"} 9",
            "kasha_nar_bytes_total{direction=\"down\",source=\"remote\"} 0",
            "kasha_nar_age_objects{le=\"3600\"} 2",
            "kasha_nar_age_objects{le=\"+Inf\"} 2",
            "kasha_nar_age_bytes{le=\"+Inf\"} 9",
            "# TYPE kasha_nar_stored_total counter",
            "kasha_nar_stored_total{direction=\"ingest\",compression=\"xz\"} 2",
            "kasha_nar_stored_total{direction=\"ingest\",compression=\"zstd\"} 0",
            "kasha_nar_stored_total{direction=\"down\",compression=\"xz\"} 0",
            "# TYPE kasha_nar_compression_objects gauge",
            "kasha_nar_compression_objects{compression=\"xz\"} 2",
            "kasha_nar_compression_objects{compression=\"zstd\"} 0",
            "kasha_nar_compression_bytes{compression=\"xz\"} 9",
            &format!(
                "kasha_build_info{{version=\"{}\"}} 1",
                env!("CARGO_PKG_VERSION")
            ),
            "# TYPE kasha_http_responses_total counter",
            "kasha_http_responses_total{method=\"GET\",route=\"nix-cache-info\",code=\"200\"} 1",
            "kasha_http_responses_total{method=\"GET\",route=\"narinfo\",code=\"200\"} 1",
            "kasha_http_responses_total{method=\"GET\",route=\"narinfo\",code=\"404\"} 1",
            "kasha_http_responses_total{method=\"PUT\",route=\"narinfo\",code=\"201\"} 1",
            "kasha_http_responses_total{method=\"PUT\",route=\"narinfo\",code=\"400\"} 1",
            "kasha_http_responses_total{method=\"PUT\",route=\"narinfo\",code=\"401\"} 1",
            "kasha_http_responses_total{method=\"PUT\",route=\"nar\",code=\"201\"} 2",
            "kasha_http_responses_total{method=\"PUT\",route=\"manifest\",code=\"201\"} 1",
            "kasha_http_responses_total{method=\"GET\",route=\"nar\",code=\"200\"} 1",
            "kasha_http_responses_total{method=\"GET\",route=\"nar\",code=\"404\"} 1",
            "kasha_http_responses_total{method=\"GET\",route=\"status\",code=\"200\"} 1",
            "# TYPE kasha_http_request_duration_seconds histogram",
            nar_gets,
            "kasha_http_request_duration_seconds_bucket{method=\"GET\",route=\"nar\",le=\"+Inf\"} 2",
            "# TYPE kasha_store_filesystem_size_bytes gauge",
            "# TYPE kasha_store_filesystem_avail_bytes gauge",
        ] {
            assert!(m.lines().any(|l| l == line), "missing {line:?} in:\n{m}");
        }
        assert!(!m.contains("direction=\"pull\",compression"));
        assert!(!m.contains("kasha_last_sweep_timestamp_seconds"));
        // `handle` without `serve` has no slots to report.
        assert!(!m.contains("kasha_http_inflight_requests"));
        let fs = |name: &str| -> u64 {
            let line = m
                .lines()
                .find(|l| l.starts_with(&format!("{name} ")))
                .unwrap();
            line.split(' ').nth(1).unwrap().parse().unwrap()
        };
        let size = fs("kasha_store_filesystem_size_bytes");
        assert!(size > 0 && fs("kasha_store_filesystem_avail_bytes") <= size);
        assert!(m.contains("kasha_nar_oldest_timestamp_seconds "));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_responses_are_never_cached() {
        let dir = std::env::temp_dir().join(format!("kasha-srv-latest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let app = Arc::new(App {
            store: Arc::new(Store::open(&dir).unwrap()),
            keys: vec![],
            token: None,
            status: Mutex::new(Status::default()),
            counters: Counters::default(),
            ages: Default::default(),
            priority: 10,
            pull: None,
            lru: None,
            reencode: None,
        });
        let base = spawn(app.clone());
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let url = format!("{base}/latest/znix/-/main/host%20debug.json");
        let cache = |r: &ureq::http::Response<ureq::Body>| {
            r.headers()
                .get("cache-control")
                .map(|v| v.to_str().unwrap().to_string())
        };

        let miss = agent.get(&url).call().unwrap();
        assert_eq!(
            (miss.status().as_u16(), cache(&miss).as_deref()),
            (404, Some("no-store"))
        );

        let m = crate::manifest::Manifest {
            version: 3,
            flake: "znix".into(),
            gen_id: "g1".into(),
            branch: "main".into(),
            attr: "host debug".into(),
            timestamp: "2026-08-20T10:00:00Z".into(),
            closure: vec!["/nix/store/v4f0jj9sz97ckskvacf40llz4nfr19jf-hello-2.12.3".into()],
        };
        let raw = serde_json::to_vec(&m).unwrap();
        app.store.put_manifest(&m, &raw).unwrap();
        // An encoded first slash names the same key, as in a bucket.
        let encoded = format!("{base}/latest%2Fznix/-/main/host%20debug.json");
        for hit in [
            agent.get(&url).call().unwrap(),
            agent.head(&url).call().unwrap(),
            agent.get(&encoded).call().unwrap(),
        ] {
            assert_eq!(
                (hit.status().as_u16(), cache(&hit).as_deref()),
                (200, Some("no-store"))
            );
        }
        let body = agent
            .get(&url)
            .call()
            .unwrap()
            .body_mut()
            .read_to_vec()
            .unwrap();
        assert_eq!(body, raw);
        let _ = std::fs::remove_dir_all(dir);
    }

    trait ErrStatus {
        fn unwrap_err_status(self) -> u16;
    }
    impl<E> ErrStatus for std::result::Result<ureq::http::Response<ureq::Body>, E>
    where
        E: std::fmt::Debug,
    {
        fn unwrap_err_status(self) -> u16 {
            match self {
                Ok(r) => panic!("expected error status, got {}", r.status()),
                Err(e) => {
                    let s = format!("{e:?}");
                    // ureq 3 returns Error::StatusCode(u16) for non-2xx.
                    s.split(|c: char| !c.is_ascii_digit())
                        .find(|t| t.len() == 3)
                        .and_then(|t| t.parse().ok())
                        .unwrap_or_else(|| panic!("no status in {s}"))
                }
            }
        }
    }
}
