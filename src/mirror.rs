//! Eager bidirectional replica workers.
//!
//! Down: discover remote manifests, fetch the listed closure paths that exist
//! (remote first, then upstream caches), record per-path misses as gaps —
//! expected steady state, never an error. Local manifests absent from the
//! remote listing are removed (reflecting the remote retention decision),
//! except unmirrored local-origin gens.
//!
//! Up: everything the remote lacks from local-origin generations; manifest
//! published last, then the gen is marked mirrored (GC guard lifts).

use anyhow::{Context, Result};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

use crate::manifest::Manifest;
use crate::narinfo::{NarInfo, PubKey, store_hash_of};
use crate::remote::Remote;
use crate::server::Counters;
use crate::store::Store;

pub struct Mirror<'a> {
    pub store: &'a Store,
    pub remote: &'a dyn Remote,
    /// Upstream binary-cache base URLs (e.g. https://cache.nixos.org).
    pub upstreams: Vec<String>,
    pub keys: &'a [PubKey],
    pub agent: ureq::Agent,
    /// Store hashes no source could supply, with when that was learned.
    /// Gaps tend to persist (a path no source carries or vouches for) and are
    /// shared by many manifests, so each is retried once per `MISS_RETRY`
    /// rather than once per manifest per cycle. Keep one `Mirror` across cycles.
    pub misses: RefCell<HashMap<String, Instant>>,
    pub counters: &'a Counters,
    /// Re-encodes a path before mirror-up uploads it; None when off.
    pub reencode: Option<&'a crate::reencode::Reencoder>,
    /// Latest-alias writes that failed after their generation was mirrored,
    /// by alias group, newest manifest only; retried each mirror-up.
    // shortcut: in memory, so a restart forgets them until the group's next
    // generation; persist them if a stale alias after a restart ever matters.
    pub alias_pending: RefCell<HashMap<AliasGroup, (Manifest, Vec<u8>)>>,
}

/// (flake, branch, attr).
type AliasGroup = (String, String, String);

const MISS_RETRY: Duration = Duration::from_secs(3600);

#[derive(Debug, Default, PartialEq)]
pub struct DownReport {
    /// flake -> unresolved gap count across its manifests.
    pub gaps: HashMap<String, usize>,
    /// (flake, branch) -> newest generation on the box.
    pub newest: HashMap<(String, String), Newest>,
    pub fetched_paths: usize,
}

/// Freshness of a flake branch: when its newest generation was published, and
/// when the box last stored a new one (manifest mtime, so it survives restarts).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Newest {
    pub published: SystemTime,
    pub arrived: SystemTime,
}

fn manifest_key(flake: &str, gen_id: &str) -> String {
    format!("roots/{flake}/{gen_id}.json")
}

impl Mirror<'_> {
    pub fn down(&self) -> Result<DownReport> {
        let listing = self.remote.list("roots/")?;
        let remote_keys: std::collections::HashSet<&str> =
            listing.iter().map(|(k, _)| k.as_str()).collect();

        // New manifests: fetch, keep only valid v3.
        for (key, _) in &listing {
            let Some((flake, gen_id)) = parse_manifest_key(key) else {
                continue;
            };
            // One key the store refuses must not stop the others.
            let local = match self.store.manifest_path(flake, gen_id) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!(key, error = %e, "ignoring manifest with an unusable name");
                    continue;
                }
            };
            if local.exists() {
                continue;
            }
            let Some(bytes) = self.remote.get(key)? else {
                continue;
            };
            match Manifest::parse(&bytes) {
                // A push of the same generation may have landed since the
                // check above; it wins.
                Ok(m) => {
                    if self.store.put_manifest_if_absent(&m, &bytes)? {
                        tracing::info!(flake, gen = gen_id, "new remote generation");
                    }
                }
                Err(e) => tracing::warn!(key, error = %e, "ignoring non-v3 manifest"),
            }
        }

        // Deletions: reflect remote retention, guard unmirrored local pushes.
        for (flake, gen_id, path) in self.store.manifest_files()? {
            if remote_keys.contains(manifest_key(&flake, &gen_id).as_str()) {
                continue;
            }
            // The revision this decision is about: a push of the same
            // generation from here on makes it obsolete.
            let Ok(seen) = std::fs::read(&path) else {
                continue;
            };
            if self.store.is_local_origin(&flake, &gen_id) {
                if !self.store.is_mirrored(&flake, &gen_id) {
                    continue; // box may hold the only copy
                }
                // Mirror-up runs in its own thread and may have published it
                // after the listing above was taken.
                if self.remote.exists(&manifest_key(&flake, &gen_id))? {
                    continue;
                }
            }
            if self
                .store
                .remove_manifest_if_unchanged(&flake, &gen_id, &seen)?
            {
                tracing::info!(path = %path.display(), "manifest gone remotely, dropped");
            }
        }

        // Gap fill: fetch what exists, count what doesn't. A fetched path
        // enters the index, so later manifests no longer list it as a gap.
        // Only box-retained generations: the remote keeps more, and a path
        // only those list would go at the next box sweep and come back after.
        let files = self.store.manifest_files()?;
        let keep = crate::gc::retained(self.store, &files, SystemTime::now())?.unwrap_or_default();
        let mut misses = self.misses.borrow_mut();
        misses.retain(|_, t| t.elapsed() < MISS_RETRY);
        let mut report = DownReport::default();
        for (flake, gen_id, path) in files {
            let Some(m) = self.store.load_manifest(&path)? else {
                continue;
            };
            let arrived = std::fs::metadata(&path).and_then(|md| md.modified());
            if let (Ok(published), Ok(arrived)) = (m.time(), arrived) {
                let e = report
                    .newest
                    .entry((flake.clone(), m.branch.clone()))
                    .or_insert(Newest { published, arrived });
                e.published = e.published.max(published);
                e.arrived = e.arrived.max(arrived);
            }
            if !keep.contains(&format!("{flake}/{gen_id}")) {
                continue;
            }
            let mut unresolved = 0;
            for path in self.store.gaps(&m) {
                let hash = store_hash_of(&path);
                if misses.contains_key(hash) {
                    unresolved += 1;
                    continue;
                }
                match self.fetch_path(&path) {
                    Ok(true) => {
                        report.fetched_paths += 1;
                        continue;
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!(path, error = %e, "fetch failed"),
                }
                misses.insert(hash.to_string(), Instant::now());
                unresolved += 1;
            }
            *report.gaps.entry(flake).or_default() += unresolved;
        }
        Ok(report)
    }

    /// Try each source (remote, then upstreams) for a narinfo+nar *pair* —
    /// nar keys are compression-specific, so the pair must come from one
    /// source. Returns false when no source has it (a gap, not an error).
    fn fetch_path(&self, store_path: &str) -> Result<bool> {
        let hash = store_hash_of(store_path);
        let narinfo_key = format!("{hash}.narinfo");
        for (i, source) in self.sources().into_iter().enumerate() {
            let Some(raw) = source.get(&narinfo_key)? else {
                continue;
            };
            let text = match std::str::from_utf8(&raw) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let info = match NarInfo::parse(text) {
                Ok(i) => i,
                Err(e) => {
                    tracing::warn!(hash, error = %e, "bad narinfo from source");
                    continue;
                }
            };
            if !info.verify(self.keys) {
                tracing::warn!(
                    hash,
                    sig_keys = ?info.sig_key_names(),
                    ca = info.ca.as_deref(),
                    "narinfo neither trusted-signed nor content-addressed, skipping source"
                );
                continue;
            }
            let file = info
                .url
                .strip_prefix("nar/")
                .with_context(|| format!("unexpected nar URL {}", info.url))?;
            // A stored NAR of that name is kept, never replaced: `URL` is
            // unsigned, so a source could name any NAR in the store, and a
            // pulled-through one has the name an upstream may use for its own
            // zstd file. A wrong pairing only fails this path's NarHash check
            // on the consumer.
            if !self.store.nar_path(file)?.is_file() {
                let Some(mut nar) = source.get_stream(&info.url)? else {
                    tracing::debug!(hash, url = info.url, "narinfo without nar on source");
                    continue;
                };
                let n = self.store.put_nar_new(file, &mut nar)?;
                let bytes = if i == 0 {
                    &self.counters.bytes_down_remote
                } else {
                    &self.counters.bytes_down_upstream
                };
                bytes.fetch_add(n, Ordering::Relaxed);
                // 0: a NAR of that name appeared meanwhile and was kept.
                if n > 0 {
                    self.counters.nars_down.bump(&info.compression);
                }
            }
            // Nar first: index never dangles. Required, so a NAR removed since
            // the check above leaves the path a gap, not a narinfo without it.
            self.store.put_narinfo_of_stored_nar(&info, &raw)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// The remote first: `fetch_path` counts index 0 as remote bytes.
    fn sources(&self) -> Vec<Box<dyn ObjectSource + '_>> {
        let mut v: Vec<Box<dyn ObjectSource>> = vec![Box::new(RemoteSource(self.remote))];
        for up in &self.upstreams {
            v.push(Box::new(HttpSource {
                base: up,
                agent: &self.agent,
            }));
        }
        v
    }

    /// Returns the number of still-pending local-origin generations.
    pub fn up(&self) -> Result<usize> {
        let retry: Vec<_> = self
            .alias_pending
            .borrow_mut()
            .drain()
            .map(|(_, v)| v)
            .collect();
        for (m, raw) in retry {
            // Only while the remote still holds exactly these bytes as the
            // generation: a later re-push under the same gen id, or its
            // removal, makes them obsolete, and restoring them would point
            // the alias at a closure retention may no longer keep.
            match self.remote.get(&manifest_key(&m.flake, &m.gen_id)) {
                Ok(Some(current)) if current == raw => self.publish_alias(&m, &raw),
                Ok(_) => {
                    tracing::info!(flake = m.flake, gen = m.gen_id, "latest alias retry dropped: manifest changed")
                }
                Err(e) => {
                    tracing::warn!(flake = m.flake, gen = m.gen_id, error = %e, "latest alias retry deferred");
                    let group = (m.flake.clone(), m.branch.clone(), m.attr.clone());
                    self.alias_pending
                        .borrow_mut()
                        .entry(group)
                        .or_insert((m, raw));
                }
            }
        }
        let queue: Vec<_> = self
            .store
            .manifest_files()?
            .into_iter()
            .filter(|(f, g, _)| self.store.is_local_origin(f, g) && !self.store.is_mirrored(f, g))
            .map(|(_, _, path)| path)
            .collect();
        let queued = &self.counters.mirror_up_queued;
        queued.store(queue.len() as u64, Ordering::Relaxed);
        let result = self.push_queue(queue);
        queued.store(0, Ordering::Relaxed);
        result
    }

    fn push_queue(&self, queue: Vec<std::path::PathBuf>) -> Result<usize> {
        let c = self.counters;
        let mut pending = 0;
        for path in queue {
            // One read serves the upload and the mirrored marker, so a
            // manifest re-pushed mid-upload is not marked as mirrored.
            if let Some((m, raw)) = self.store.load_manifest_raw(&path)? {
                match self.push_gen(&m, &raw) {
                    Ok(()) => c.mirror_up_mirrored.fetch_add(1, Ordering::Relaxed),
                    Err(e) => {
                        tracing::warn!(flake = m.flake, gen = m.gen_id, error = %e, "mirror-up deferred");
                        pending += 1;
                        c.mirror_up_deferred.fetch_add(1, Ordering::Relaxed)
                    }
                };
            }
            c.mirror_up_queued.fetch_sub(1, Ordering::Relaxed);
        }
        Ok(pending)
    }

    fn push_gen(&self, m: &Manifest, manifest_raw: &[u8]) -> Result<()> {
        let gaps = self.store.gaps(m);
        anyhow::ensure!(
            gaps.is_empty(),
            "local push incomplete ({} paths missing)",
            gaps.len()
        );
        for path in &m.closure {
            let hash = store_hash_of(path);
            let key = format!("{hash}.narinfo");
            if self.remote.exists(&key)? {
                self.counters
                    .mirror_up_present
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.upload_path(hash)?;
        }
        // Manifest last: readers/GC only see complete generations.
        self.remote
            .put(&manifest_key(&m.flake, &m.gen_id), manifest_raw)?;
        let published = SystemTime::now();
        // Before `mark_mirrored`, so box GC keeps the generation's paths on
        // disk if we wait out a sweep and need to re-upload any it deleted.
        self.repair_after_sweep(&m.closure, published);
        self.store
            .mark_mirrored(&m.flake, &m.gen_id, manifest_raw)?;
        tracing::info!(flake = m.flake, gen = m.gen_id, "generation mirrored up");
        // After the mark: a failing alias must not keep the generation
        // unmirrored, which would re-upload it and pin its closure in box GC.
        self.publish_alias(m, manifest_raw);
        Ok(())
    }

    fn upload_path(&self, hash: &str) -> Result<()> {
        // The remote cache gets zstd, or every box that mirrors the path
        // down re-encodes it again. A path it cannot re-encode goes up
        // as it is.
        if let Some(r) = self.reencode {
            r.path(self.store, hash, true);
        }
        let raw = self
            .store
            .read_narinfo(hash)?
            .context("indexed narinfo vanished")?;
        let info = NarInfo::parse(&raw)?;
        // ponytail: nar buffered in memory; stream the upload if local
        // pushes ever carry multi-GB nars.
        let file = info.url.strip_prefix("nar/").context("nar URL")?;
        let nar = std::fs::read(self.store.nar_path(file)?)
            .with_context(|| format!("local nar {file}"))?;
        let key = format!("{hash}.narinfo");
        self.remote.put(&info.url, &nar)?;
        self.counters
            .bytes_up
            .fetch_add(nar.len() as u64, Ordering::Relaxed);
        self.remote.put(&key, raw.as_bytes())?; // nar first, narinfo second
        self.counters
            .mirror_up_uploaded
            .fetch_add(1, Ordering::Relaxed);
        tracing::info!(hash, "mirrored up");
        Ok(())
    }

    /// Re-uploads closure paths a concurrent remote sweep deleted (ADR-0019).
    /// Best-effort: the manifest is already on the remote, so a failure here
    /// is logged rather than leaving the generation unmirrored.
    fn repair_after_sweep(&self, closure: &[String], published: SystemTime) {
        let missing = match crate::lease::settle(
            self.remote,
            closure,
            published,
            &SystemTime::now,
            &std::thread::sleep,
        ) {
            Ok(None) => return,
            Ok(Some(missing)) => missing,
            Err(e) => {
                tracing::warn!("cannot check the closure against a concurrent sweep: {e:#}");
                return;
            }
        };
        let mut uploaded = 0;
        for path in &missing {
            let hash = store_hash_of(path);
            match self.upload_path(hash) {
                Ok(()) => uploaded += 1,
                Err(e) => tracing::warn!(
                    hash,
                    error = format!("{e:#}"),
                    "re-uploading path a concurrent sweep deleted"
                ),
            }
        }
        if uploaded > 0 {
            tracing::info!(
                paths = uploaded,
                "re-uploaded paths a concurrent sweep deleted"
            );
        }
    }

    fn publish_alias(&self, m: &Manifest, raw: &[u8]) {
        let Err(e) = crate::manifest::publish_latest(self.remote, m, raw) else {
            return;
        };
        tracing::warn!(flake = m.flake, gen = m.gen_id, error = %e, "latest alias deferred");
        let group = (m.flake.clone(), m.branch.clone(), m.attr.clone());
        let mut pending = self.alias_pending.borrow_mut();
        let newer = |(old, _): &(Manifest, Vec<u8>)| {
            let (a, b) = (old.time().ok(), m.time().ok());
            (a, old.gen_id.as_str()) > (b, m.gen_id.as_str())
        };
        if !pending.get(&group).is_some_and(newer) {
            pending.insert(group, (m.clone(), raw.to_vec()));
        }
    }
}

/// `roots/<flake>/<gen>.json`; a flake name may have `/` segments, a gen id
/// has none.
fn parse_manifest_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix("roots/")?;
    let (flake, file) = rest.rsplit_once('/')?;
    Some((flake, file.strip_suffix(".json")?))
}

/// One place a narinfo+nar pair can come from.
trait ObjectSource {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    fn get_stream(&self, key: &str) -> Result<Option<Box<dyn Read + '_>>>;
}

struct RemoteSource<'a>(&'a dyn Remote);
impl ObjectSource for RemoteSource<'_> {
    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.0.get(key)
    }
    fn get_stream(&self, key: &str) -> Result<Option<Box<dyn Read + '_>>> {
        self.0.get_stream(key)
    }
}

struct HttpSource<'a> {
    base: &'a str,
    agent: &'a ureq::Agent,
}
impl ObjectSource for HttpSource<'_> {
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
    fn get_stream(&self, key: &str) -> Result<Option<Box<dyn Read + '_>>> {
        match self.agent.get(format!("{}/{}", self.base, key)).call() {
            Ok(resp) => Ok(Some(Box::new(resp.into_body().into_reader()))),
            Err(ureq::Error::StatusCode(404)) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("upstream GET {}/{}", self.base, key)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::fake::FakeRemote;
    use data_encoding::BASE64;
    use ed25519_dalek::{Signer, SigningKey};
    use std::path::PathBuf;

    fn keypair() -> (SigningKey, PubKey) {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let pk = PubKey::parse(&format!(
            "test-1:{}",
            BASE64.encode(sk.verifying_key().as_bytes())
        ))
        .unwrap();
        (sk, pk)
    }

    /// A signed narinfo + nar body for a fake store path `<c*32>-<name>`.
    fn object(sk: &SigningKey, c: char, name: &str) -> (String, String, Vec<u8>) {
        let hash: String = std::iter::repeat_n(c, 32).collect();
        let body = format!(
            "StorePath: /nix/store/{hash}-{name}\n\
URL: nar/{hash}.nar.xz\n\
Compression: xz\n\
NarHash: sha256:00g966jlz9h37xkb9pmr3rc700i4k19mkyqm3gmwvlaik16qam5x\n\
NarSize: 8\n\
References: \n"
        );
        let info = NarInfo::parse(&body).unwrap();
        let sig = sk.sign(info.fingerprint().as_bytes());
        (
            hash.clone(),
            format!("{body}Sig: test-1:{}\n", BASE64.encode(&sig.to_bytes())),
            format!("NAR-{c}").into_bytes(),
        )
    }

    fn manifest(gen_id: &str, branch: &str, paths: &[&str]) -> Vec<u8> {
        serde_json::json!({
            "version": 3, "flake": "znix", "gen": gen_id, "branch": branch,
            "attr": "x", "timestamp": "2026-08-20T10:00:00Z",
            "closure": paths,
        })
        .to_string()
        .into_bytes()
    }

    fn tmp() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "kasha-mirror-{:?}-{}",
            std::thread::current().id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn mirror<'a>(store: &'a Store, remote: &'a dyn Remote, keys: &'a [PubKey]) -> Mirror<'a> {
        Mirror {
            store,
            remote,
            upstreams: vec![],
            keys,
            agent: ureq::Agent::new_with_defaults(),
            misses: Default::default(),
            alias_pending: Default::default(),
            counters: Box::leak(Box::default()),
            reencode: None,
        }
    }

    #[test]
    fn down_fetches_new_generation_and_reports_gaps() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();

        let (ha, ia, na) = object(&sk, 'a', "pkg-a");
        remote.insert(&format!("{ha}.narinfo"), ia.as_bytes());
        remote.insert(&format!("nar/{ha}.nar.xz"), &na);
        // Manifest lists a second path nobody has: a gap, not a failure.
        let missing = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-pkg-b";
        remote.insert(
            "roots/znix/main-1-x.json",
            &manifest(
                "main-1-x",
                "main",
                &[&format!("/nix/store/{ha}-pkg-a"), missing],
            ),
        );

        let m = mirror(&store, &remote, &keys);
        let report = m.down().unwrap();
        assert!(store.has(&ha));
        assert_eq!(report.fetched_paths, 1);
        assert_eq!(report.gaps["znix"], 1);
        let newest = report.newest[&("znix".to_string(), "main".to_string())];
        assert_eq!(
            newest.published,
            crate::timestamp::parse_rfc3339("2026-08-20T10:00:00Z").unwrap()
        );
        assert!(m.counters.bytes_down_remote.load(Ordering::Relaxed) > 0);
        assert_eq!(m.counters.nars_down.get("xz"), 1);

        // Second cycle: idempotent, gap still quietly reported.
        let report = m.down().unwrap();
        assert_eq!(report.fetched_paths, 0);
        assert_eq!(report.gaps["znix"], 1);

        // A path shared by a second manifest is not re-fetched in the cycle.
        remote.insert(
            "roots/znix/main-2-x.json",
            &manifest("main-2-x", "main", &[missing]),
        );
        let gets = remote.gets();
        let report = m.down().unwrap();
        assert_eq!(report.gaps["znix"], 2);
        assert_eq!(remote.gets() - gets, 1); // the new manifest only

        // The missing object appears later: gap fills once the miss expires.
        m.misses.borrow_mut().clear();
        let (hb, ib, nb) = object(&sk, 'b', "pkg-b");
        remote.insert(&format!("{hb}.narinfo"), ib.as_bytes());
        remote.insert(&format!("nar/{hb}.nar.xz"), &nb);
        let report = m.down().unwrap();
        assert_eq!(report.fetched_paths, 1);
        assert_eq!(report.gaps["znix"], 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn down_mirrors_owner_repo_flake_names() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();
        let (ha, ia, na) = object(&sk, 'a', "pkg-a");
        remote.insert(&format!("{ha}.narinfo"), ia.as_bytes());
        remote.insert(&format!("nar/{ha}.nar.xz"), &na);
        let raw = String::from_utf8(manifest(
            "main-1-x",
            "main",
            &[&format!("/nix/store/{ha}-pkg-a")],
        ))
        .unwrap()
        .replace(r#""flake":"znix""#, r#""flake":"acme/tools""#);
        remote.insert("roots/acme/tools/main-1-x.json", raw.as_bytes());

        let m = mirror(&store, &remote, &keys);
        let report = m.down().unwrap();
        assert!(store.has(&ha));
        assert_eq!(report.gaps["acme/tools"], 0);
        let files = store.manifest_files().unwrap();
        assert_eq!(
            files
                .iter()
                .map(|(f, g, _)| (f.as_str(), g.as_str()))
                .collect::<Vec<_>>(),
            [("acme/tools", "main-1-x")]
        );
        // Still listed remotely: the next cycle keeps it.
        m.down().unwrap();
        assert_eq!(store.manifest_files().unwrap().len(), 1);

        // A key the store refuses is skipped, not fatal to the cycle.
        remote.insert(
            "roots/acme/../g.json",
            &manifest("g", "main", &[&format!("/nix/store/{ha}-pkg-a")]),
        );
        remote.insert(
            "roots/znix/main-2-x.json",
            &manifest("main-2-x", "main", &[&format!("/nix/store/{ha}-pkg-a")]),
        );
        m.down().unwrap();
        assert_eq!(store.manifest_files().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn manifest_keys_split_at_the_last_slash() {
        assert_eq!(parse_manifest_key("roots/znix/g.json"), Some(("znix", "g")));
        assert_eq!(
            parse_manifest_key("roots/acme/tools/g.json"),
            Some(("acme/tools", "g"))
        );
        assert_eq!(parse_manifest_key("roots/g.json"), None);
    }

    /// The remote keeps more generations than the box (`Policy::remote` over
    /// `Policy::boxed`). Filling an older one's gaps would store paths the
    /// next box sweep deletes, and the cycle after it fetches again.
    #[test]
    fn down_fills_gaps_only_in_generations_the_box_retains() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();

        let mut hashes = Vec::new();
        for (i, c) in ['a', 'b', 'c', 'd'].into_iter().enumerate() {
            let (h, info, nar) = object(&sk, c, "pkg");
            remote.insert(&format!("{h}.narinfo"), info.as_bytes());
            remote.insert(&format!("nar/{h}.nar.xz"), &nar);
            let gen_id = format!("main-{i}-x");
            let mut m: serde_json::Value = serde_json::from_slice(&manifest(
                &gen_id,
                "main",
                &[&format!("/nix/store/{h}-pkg")],
            ))
            .unwrap();
            m["timestamp"] = format!("2026-08-2{i}T10:00:00Z").into();
            remote.insert(
                &format!("roots/znix/{gen_id}.json"),
                m.to_string().as_bytes(),
            );
            hashes.push(h);
        }

        let m = mirror(&store, &remote, &keys);
        let report = m.down().unwrap();
        assert_eq!(report.fetched_paths, 3);
        assert!(
            !store.has(&hashes[0]),
            "oldest of four main gens is not box-retained"
        );
        assert_eq!(report.gaps["znix"], 0);
        // Freshness still sees every manifest the box holds.
        assert_eq!(store.manifest_files().unwrap().len(), 4);

        let swept = crate::gc::box_sweep(&store, SystemTime::now(), Duration::ZERO, false).unwrap();
        assert!(swept.deleted.is_empty(), "swept {:?}", swept.deleted);
        assert_eq!(m.down().unwrap().fetched_paths, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn down_keeps_a_stored_nar_of_that_name() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();

        // A NAR the box already stores, under the name the source's narinfo
        // gives for another file: a pulled-through NAR whose name an
        // upstream also uses, or a URL aimed at it on purpose.
        let (ha, ia, na) = object(&sk, 'a', "pkg-a");
        let file = format!("{ha}.nar.xz");
        store.put_nar(&file, &b"STORED"[..]).unwrap();
        remote.insert(&format!("{ha}.narinfo"), ia.as_bytes());
        remote.insert(&format!("nar/{file}"), &na);
        remote.insert(
            "roots/znix/main-1-x.json",
            &manifest("main-1-x", "main", &[&format!("/nix/store/{ha}-pkg-a")]),
        );

        let m = mirror(&store, &remote, &keys);
        let gets = remote.gets();
        let report = m.down().unwrap();
        assert_eq!(report.fetched_paths, 1);
        assert!(store.has(&ha));
        assert_eq!(
            std::fs::read(store.nar_path(&file).unwrap()).unwrap(),
            b"STORED"
        );
        // The manifest and the narinfo, not the NAR.
        assert_eq!(remote.gets() - gets, 2);
        assert_eq!(m.counters.bytes_down_remote.load(Ordering::Relaxed), 0);
        assert_eq!(m.counters.nars_down.get("xz"), 0);

        // With nothing stored under the name, the source's NAR is stored.
        let (hb, ib, nb) = object(&sk, 'b', "pkg-b");
        remote.insert(&format!("{hb}.narinfo"), ib.as_bytes());
        remote.insert(&format!("nar/{hb}.nar.xz"), &nb);
        remote.insert(
            "roots/znix/main-2-x.json",
            &manifest("main-2-x", "main", &[&format!("/nix/store/{hb}-pkg-b")]),
        );
        m.down().unwrap();
        let stored = std::fs::read(store.nar_path(&format!("{hb}.nar.xz")).unwrap()).unwrap();
        assert_eq!(stored, nb);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn down_rejects_untrusted_and_syncs_deletions() {
        let (_, pk) = keypair();
        let other = SigningKey::from_bytes(&[9u8; 32]);
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();

        // Object signed by an untrusted key: never ingested.
        let (ha, ia, na) = object(&other, 'a', "evil");
        remote.insert(&format!("{ha}.narinfo"), ia.as_bytes());
        remote.insert(&format!("nar/{ha}.nar.xz"), &na);
        remote.insert(
            "roots/znix/main-1-x.json",
            &manifest("main-1-x", "main", &[&format!("/nix/store/{ha}-evil")]),
        );
        let m = mirror(&store, &remote, &keys);
        let report = m.down().unwrap();
        assert!(!store.has(&ha));
        assert_eq!(report.gaps["znix"], 1);

        // Remote sweep removes the manifest: local copy follows.
        remote.delete("roots/znix/main-1-x.json").unwrap();
        m.down().unwrap();
        assert_eq!(store.manifest_files().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn down_never_drops_unmirrored_local_push() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();

        let (ha, ia, na) = object(&sk, 'a', "pkg-a");
        let info = NarInfo::parse(&ia).unwrap();
        store.put_nar(&format!("{ha}.nar.xz"), &na[..]).unwrap();
        store.put_narinfo(&info, ia.as_bytes()).unwrap();
        let mbytes = manifest("local-1-x", "feature", &[&format!("/nix/store/{ha}-pkg-a")]);
        store
            .put_manifest(&Manifest::parse(&mbytes).unwrap(), &mbytes)
            .unwrap();
        store.mark_local_origin("znix", "local-1-x").unwrap();

        // Not on the remote at all — down() must keep it.
        let m = mirror(&store, &remote, &keys);
        m.down().unwrap();
        assert_eq!(store.manifest_files().unwrap().len(), 1);

        // up() publishes nar, narinfo, then manifest; marks mirrored.
        let pending = m.up().unwrap();
        assert_eq!(pending, 0);
        assert!(store.is_mirrored("znix", "local-1-x"));
        let c = m.counters;
        assert_eq!(c.mirror_up_mirrored.load(Ordering::Relaxed), 1);
        assert_eq!(c.mirror_up_uploaded.load(Ordering::Relaxed), 1);
        assert_eq!(c.mirror_up_queued.load(Ordering::Relaxed), 0);
        assert_eq!(
            remote.keys(),
            vec![
                format!("{ha}.narinfo"),
                "latest/znix/feature/x.json".to_string(),
                format!("nar/{ha}.nar.xz"),
                "roots/znix/local-1-x.json".to_string(),
            ]
        );

        // Now that it is mirrored, a later remote deletion is honored.
        remote.delete("roots/znix/local-1-x.json").unwrap();
        m.down().unwrap();
        assert_eq!(store.manifest_files().unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A remote listing taken before the objects it now holds: what
    /// mirror-down works from when mirror-up publishes during its cycle.
    struct StaleList<'a> {
        inner: &'a FakeRemote,
        listing: Vec<(String, SystemTime)>,
    }

    impl Remote for StaleList<'_> {
        fn list(&self, p: &str) -> Result<Vec<(String, SystemTime)>> {
            Ok(self
                .listing
                .iter()
                .filter(|(k, _)| k.starts_with(p))
                .cloned()
                .collect())
        }
        fn get(&self, k: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(k)
        }
        fn get_stream(&self, k: &str) -> Result<Option<Box<dyn Read + '_>>> {
            self.inner.get_stream(k)
        }
        fn exists(&self, k: &str) -> Result<bool> {
            self.inner.exists(k)
        }
        fn put(&self, k: &str, b: &[u8]) -> Result<()> {
            self.inner.put(k, b)
        }
        fn delete(&self, k: &str) -> Result<()> {
            self.inner.delete(k)
        }
    }

    #[test]
    fn down_keeps_a_local_push_mirrored_up_after_its_listing() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let fake = FakeRemote::default();

        let (ha, ia, na) = object(&sk, 'a', "pkg-a");
        store.put_nar(&format!("{ha}.nar.xz"), &na[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&ia).unwrap(), ia.as_bytes())
            .unwrap();
        let mbytes = manifest("local-1-x", "main", &[&format!("/nix/store/{ha}-pkg-a")]);
        store
            .put_manifest(&Manifest::parse(&mbytes).unwrap(), &mbytes)
            .unwrap();
        store.mark_local_origin("znix", "local-1-x").unwrap();

        let stale = StaleList {
            inner: &fake,
            listing: fake.list("roots/").unwrap(),
        };
        assert_eq!(mirror(&store, &fake, &keys).up().unwrap(), 0);
        assert!(store.is_mirrored("znix", "local-1-x"));

        mirror(&store, &stale, &keys).down().unwrap();
        assert_eq!(store.manifest_files().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A remote that runs `hook` with the key before each `get` or `exists`:
    /// the point where a push lands while mirror-down waits on the remote.
    struct Hooked<'a> {
        inner: &'a FakeRemote,
        hook: Box<dyn Fn(&str) + Send + Sync + 'a>,
    }

    impl Remote for Hooked<'_> {
        fn list(&self, p: &str) -> Result<Vec<(String, SystemTime)>> {
            self.inner.list(p)
        }
        fn get(&self, k: &str) -> Result<Option<Vec<u8>>> {
            (self.hook)(k);
            self.inner.get(k)
        }
        fn get_stream(&self, k: &str) -> Result<Option<Box<dyn Read + '_>>> {
            self.inner.get_stream(k)
        }
        fn exists(&self, k: &str) -> Result<bool> {
            (self.hook)(k);
            self.inner.exists(k)
        }
        fn put(&self, k: &str, b: &[u8]) -> Result<()> {
            self.inner.put(k, b)
        }
        fn delete(&self, k: &str) -> Result<()> {
            self.inner.delete(k)
        }
    }

    fn push(store: &Store, raw: &[u8]) {
        store
            .put_local_manifest(&Manifest::parse(raw).unwrap(), raw)
            .unwrap();
    }

    /// Mirrored, then dropped by remote retention, and pushed again under the
    /// same id while mirror-down checks the remote: the new push is the only
    /// copy and must stay.
    #[test]
    fn down_keeps_a_push_that_lands_while_it_checks_the_remote() {
        let (_, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let fake = FakeRemote::default();
        let old = manifest("local-1-x", "main", &["/nix/store/x-old"]);
        push(&store, &old);
        store.mark_mirrored("znix", "local-1-x", &old).unwrap();

        let new = manifest("local-1-x", "main", &["/nix/store/x-new"]);
        let remote = Hooked {
            inner: &fake,
            hook: Box::new(|_| push(&store, &new)),
        };
        mirror(&store, &remote, &keys).down().unwrap();

        let path = store.manifest_path("znix", "local-1-x").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), new);
        assert!(store.is_local_origin("znix", "local-1-x"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A push of a generation mirror-down is fetching wins over the remote copy.
    #[test]
    fn down_does_not_overwrite_a_push_that_lands_while_it_fetches() {
        let (_, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let fake = FakeRemote::default();
        fake.insert(
            "roots/znix/main-1-x.json",
            &manifest("main-1-x", "main", &["/nix/store/x-remote"]),
        );

        let pushed = manifest("main-1-x", "main", &["/nix/store/x-pushed"]);
        let remote = Hooked {
            inner: &fake,
            hook: Box::new(|k| {
                if k.starts_with("roots/") {
                    push(&store, &pushed)
                }
            }),
        };
        mirror(&store, &remote, &keys).down().unwrap();

        let path = store.manifest_path("znix", "main-1-x").unwrap();
        assert_eq!(std::fs::read(path).unwrap(), pushed);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn up_mirrors_a_manifest_pushed_again_under_a_mirrored_gen() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();
        let put = |c: char, name: &str| {
            let (h, i, n) = object(&sk, c, name);
            store.put_nar(&format!("{h}.nar.xz"), &n[..]).unwrap();
            store
                .put_narinfo(&NarInfo::parse(&i).unwrap(), i.as_bytes())
                .unwrap();
            format!("/nix/store/{h}-{name}")
        };
        let a = put('a', "pkg-a");
        let b = put('b', "pkg-b");
        let push = |paths: &[&str]| {
            let mbytes = manifest("local-3-x", "feature", paths);
            store
                .put_manifest(&Manifest::parse(&mbytes).unwrap(), &mbytes)
                .unwrap();
            store.mark_local_origin("znix", "local-3-x").unwrap();
            mbytes
        };
        let m = mirror(&store, &remote, &keys);

        // A partial build first, then the full one under the same gen id.
        push(&[&a]);
        assert_eq!(m.up().unwrap(), 0);
        assert!(store.is_mirrored("znix", "local-3-x"));
        let full = push(&[&a, &b]);
        assert!(!store.is_mirrored("znix", "local-3-x"));

        assert_eq!(m.up().unwrap(), 0);
        assert!(store.is_mirrored("znix", "local-3-x"));
        assert!(
            remote
                .keys()
                .contains(&format!("{}.narinfo", store_hash_of(&b)))
        );
        assert_eq!(
            remote.get("roots/znix/local-3-x.json").unwrap().unwrap(),
            full
        );
        assert_eq!(
            remote.get("latest/znix/feature/x.json").unwrap().unwrap(),
            full
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A remote whose alias writes fail while `fail` is set.
    struct AliasDown<'a> {
        inner: &'a FakeRemote,
        fail: std::sync::atomic::AtomicBool,
    }

    impl Remote for AliasDown<'_> {
        fn list(&self, p: &str) -> Result<Vec<(String, SystemTime)>> {
            self.inner.list(p)
        }
        fn get(&self, k: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(k)
        }
        fn get_stream(&self, k: &str) -> Result<Option<Box<dyn Read + '_>>> {
            self.inner.get_stream(k)
        }
        fn exists(&self, k: &str) -> Result<bool> {
            self.inner.exists(k)
        }
        fn put(&self, k: &str, b: &[u8]) -> Result<()> {
            self.inner.put(k, b)
        }
        fn put_no_store(&self, k: &str, b: &[u8]) -> Result<()> {
            anyhow::ensure!(!self.fail.load(Ordering::Relaxed), "alias write refused");
            self.inner.put(k, b)
        }
        fn delete(&self, k: &str) -> Result<()> {
            self.inner.delete(k)
        }
    }

    #[test]
    fn alias_failure_still_marks_mirrored_and_retries() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let fake = FakeRemote::default();
        let remote = AliasDown {
            inner: &fake,
            fail: std::sync::atomic::AtomicBool::new(true),
        };
        let (h, i, n) = object(&sk, 'a', "pkg-a");
        store.put_nar(&format!("{h}.nar.xz"), &n[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&i).unwrap(), i.as_bytes())
            .unwrap();
        let mbytes = manifest("local-1-x", "main", &[&format!("/nix/store/{h}-pkg-a")]);
        store
            .put_manifest(&Manifest::parse(&mbytes).unwrap(), &mbytes)
            .unwrap();
        store.mark_local_origin("znix", "local-1-x").unwrap();
        let m = mirror(&store, &remote, &keys);

        assert_eq!(m.up().unwrap(), 0);
        assert!(store.is_mirrored("znix", "local-1-x"));
        assert!(!fake.exists("latest/znix/main/x.json").unwrap());

        remote.fail.store(false, Ordering::Relaxed);
        assert_eq!(m.up().unwrap(), 0);
        assert_eq!(
            fake.get("latest/znix/main/x.json").unwrap().unwrap(),
            mbytes
        );
        assert!(m.alias_pending.borrow().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn alias_retry_drops_bytes_the_remote_no_longer_holds() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let fake = FakeRemote::default();
        let remote = AliasDown {
            inner: &fake,
            fail: std::sync::atomic::AtomicBool::new(true),
        };
        let (h, i, n) = object(&sk, 'a', "pkg-a");
        store.put_nar(&format!("{h}.nar.xz"), &n[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&i).unwrap(), i.as_bytes())
            .unwrap();
        let old = manifest("local-1-x", "main", &[&format!("/nix/store/{h}-pkg-a")]);
        store
            .put_manifest(&Manifest::parse(&old).unwrap(), &old)
            .unwrap();
        store.mark_local_origin("znix", "local-1-x").unwrap();
        let m = mirror(&store, &remote, &keys);
        assert_eq!(m.up().unwrap(), 0);
        assert_eq!(m.alias_pending.borrow().len(), 1);

        // The generation is re-pushed (same id and second) with other bytes.
        let newer = format!("{} ", String::from_utf8(old.clone()).unwrap()).into_bytes();
        fake.insert("roots/znix/local-1-x.json", &newer);
        remote.fail.store(false, Ordering::Relaxed);
        assert_eq!(m.up().unwrap(), 0);
        assert!(!fake.exists("latest/znix/main/x.json").unwrap());
        assert!(m.alias_pending.borrow().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn up_reuploads_a_skipped_path_deleted_by_a_concurrent_sweep() {
        struct SweptMidPush<'a> {
            inner: &'a FakeRemote,
            victim: String,
        }
        impl Remote for SweptMidPush<'_> {
            fn list(&self, p: &str) -> Result<Vec<(String, SystemTime)>> {
                self.inner.list(p)
            }
            fn get(&self, k: &str) -> Result<Option<Vec<u8>>> {
                self.inner.get(k)
            }
            fn get_stream(&self, k: &str) -> Result<Option<Box<dyn Read + '_>>> {
                self.inner.get_stream(k)
            }
            fn exists(&self, k: &str) -> Result<bool> {
                self.inner.exists(k)
            }
            fn put(&self, k: &str, b: &[u8]) -> Result<()> {
                self.inner.put(k, b)?;
                if k.starts_with("roots/") {
                    // Simulate a sweep that finished deleting the skipped path
                    // just as the manifest landed.
                    self.inner.delete(&self.victim)?;
                    let now = SystemTime::now();
                    let lease = serde_json::to_vec(&crate::lease::Lease {
                        started: crate::timestamp::format_rfc3339_seconds(
                            now - Duration::from_secs(60),
                        ),
                        finished: Some(crate::timestamp::format_rfc3339_seconds(now)),
                    })?;
                    self.inner.insert(crate::lease::KEY, &lease);
                }
                Ok(())
            }
            fn delete(&self, k: &str) -> Result<()> {
                self.inner.delete(k)
            }
        }

        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let fake = FakeRemote::default();

        let (ha, ia, na) = object(&sk, 'a', "pkg-a");
        store.put_nar(&format!("{ha}.nar.xz"), &na[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&ia).unwrap(), ia.as_bytes())
            .unwrap();
        let mbytes = manifest("local-1-x", "main", &[&format!("/nix/store/{ha}-pkg-a")]);
        store
            .put_manifest(&Manifest::parse(&mbytes).unwrap(), &mbytes)
            .unwrap();
        store.mark_local_origin("znix", "local-1-x").unwrap();

        // Already present on the remote, so mirror-up skips uploading it initially.
        fake.insert(&format!("{ha}.narinfo"), ia.as_bytes());
        let remote = SweptMidPush {
            inner: &fake,
            victim: format!("{ha}.narinfo"),
        };

        let m = mirror(&store, &remote, &keys);
        assert_eq!(m.up().unwrap(), 0);
        assert!(store.is_mirrored("znix", "local-1-x"));
        assert!(fake.exists(&format!("{ha}.narinfo")).unwrap());
        assert!(fake.exists(&format!("nar/{ha}.nar.xz")).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn up_defers_incomplete_local_push() {
        let (_, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();

        let mbytes = manifest(
            "local-2-x",
            "main",
            &["/nix/store/cccccccccccccccccccccccccccccccc-pkg-c"],
        );
        store
            .put_manifest(&Manifest::parse(&mbytes).unwrap(), &mbytes)
            .unwrap();
        store.mark_local_origin("znix", "local-2-x").unwrap();

        let m = mirror(&store, &remote, &keys);
        assert_eq!(m.up().unwrap(), 1); // pending, nothing uploaded
        assert_eq!(m.counters.mirror_up_deferred.load(Ordering::Relaxed), 1);
        assert_eq!(m.counters.mirror_up_queued.load(Ordering::Relaxed), 0);
        assert!(remote.keys().is_empty());
        assert!(!store.is_mirrored("znix", "local-2-x"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn down_falls_back_to_upstream_pair() {
        let (sk, pk) = keypair();
        let keys = [pk];
        let dir = tmp();
        let updir = tmp();
        let store = Store::open(&dir).unwrap();
        let remote = FakeRemote::default();

        // Upstream = a second kasha store served over HTTP.
        let upstore = Store::open(&updir).unwrap();
        let (ha, ia, na) = object(&sk, 'a', "pkg-a");
        upstore.put_nar(&format!("{ha}.nar.xz"), &na[..]).unwrap();
        upstore
            .put_narinfo(&NarInfo::parse(&ia).unwrap(), ia.as_bytes())
            .unwrap();
        let app = std::sync::Arc::new(crate::server::App {
            store: upstore.into(),
            keys: vec![],
            token: None,
            status: std::sync::Mutex::new(crate::server::Status::default()),
            counters: Default::default(),
            ages: Default::default(),
            priority: 10,
            pull: None,
            lru: None,
            reencode: None,
        });
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr().to_ip().unwrap());
        std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                crate::server::handle(&app, req);
            }
        });

        remote.insert(
            "roots/znix/main-1-x.json",
            &manifest("main-1-x", "main", &[&format!("/nix/store/{ha}-pkg-a")]),
        );
        let m = Mirror {
            store: &store,
            remote: &remote,
            upstreams: vec![base],
            keys: &keys,
            agent: ureq::Agent::new_with_defaults(),
            misses: Default::default(),
            alias_pending: Default::default(),
            counters: Box::leak(Box::default()),
            reencode: None,
        };
        let report = m.down().unwrap();
        assert_eq!(report.fetched_paths, 1);
        assert!(store.has(&ha));
        assert_eq!(report.gaps["znix"], 0);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(updir);
    }
}
