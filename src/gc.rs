//! Garbage collection: box sweep (in-process, between sync cycles) and remote
//! sweep (CI).
//!
//! Both mark-sweep from surviving manifests via the shared retention
//! selector. Mark set = union of retained manifests' closure lists (no
//! transitive narinfo walk); live nar keys come from retained narinfos'
//! URL fields. A 24h grace window skips young objects, which — together
//! with manifest-published-last ordering — makes the sweep race-safe for
//! what writers upload, and idempotent without a lock across processes. A
//! writer that skips a path the remote holds roots an old object instead;
//! for those the remote sweep re-reads the manifests before deleting and
//! holds the sweep lease that `kasha emit` and box mirror-up check (ADR-0019).
//!
//! Under a cap (ADR-0013) the box keeps unlisted paths, those no retained
//! manifest lists, by use instead: `evict` removes the least recently used
//! while they take more than the cap, from `serve`'s maintenance thread.

use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::manifest::{HEAD_BYTES, Head, Manifest};
use crate::narinfo::store_hash_of;
use crate::remote::{Remote, fan_out};
use crate::retention::{Gen, Policy, Verdict, retain, verdicts};
use crate::server::App;
use crate::store::Store;

pub const GRACE: Duration = Duration::from_secs(24 * 3600);

/// A remote sweep reads one object per retained narinfo, so a large bucket runs
/// for minutes even fanned out. Report progress this often to keep a slow sweep
/// distinguishable from a wedged one.
const PROGRESS_EVERY: usize = 1000;

/// Bytes `ls` reads per manifest; `kasha emit` headers fit with room to
/// spare, and a longer one costs a full GET, not a wrong answer.

#[derive(Debug, Default)]
pub struct SweepReport {
    pub retained_manifests: usize,
    pub deleted: Vec<String>,
    pub skipped_young: usize,
    /// Narinfos kept because a manifest published during the sweep lists them.
    pub rescued: usize,
}

fn to_gen(id: String, m: &Manifest) -> Gen {
    Gen {
        id,
        gen_id: m.gen_id.clone(),
        flake: m.flake.clone(),
        branch: m.branch.clone(),
        attr: m.attr.clone(),
        time: m.time().unwrap_or(SystemTime::UNIX_EPOCH),
    }
}

/// Box GC: deletes no manifests (mirror-down reflects remote retention);
/// marks from the newest-N manifests per group plus every unmirrored
/// local-origin gen (box may hold the only copy), then sweeps objects.
/// With `lru`, unlisted narinfos are left to `evict` instead of swept by age.
pub fn box_sweep(
    store: &Store,
    now: SystemTime,
    grace: Duration,
    lru: bool,
) -> Result<SweepReport> {
    sweep(store, now, grace, lru, || ())
}

/// Generations the box retains, as `<flake>/<gen>`: the newest N per group,
/// plus every unmirrored local-origin gen (box may hold the only copy).
/// `None` when the store has no manifest at all. Mirror-down fills gaps of
/// these only, so it never fetches what the sweep would delete.
pub(crate) fn retained(
    store: &Store,
    files: &[(String, String, std::path::PathBuf)],
    now: SystemTime,
) -> Result<Option<HashSet<String>>> {
    let mut gens = Vec::new();
    for (flake, gen_id, path) in files {
        if let Some(m) = store.load_manifest(path)? {
            gens.push(to_gen(format!("{flake}/{gen_id}"), &m));
        }
    }
    if gens.is_empty() {
        return Ok(None);
    }
    let mut keep = retain(&gens, &Policy::boxed(), now);
    for (flake, gen_id, _) in files {
        if store.is_local_origin(flake, gen_id) && !store.is_mirrored(flake, gen_id) {
            keep.insert(format!("{flake}/{gen_id}"));
        }
    }
    Ok(Some(keep))
}

/// Store hashes the retained manifests list, with the number of those
/// manifests; `None` when the store has no manifest at all.
pub(crate) fn marked(store: &Store, now: SystemTime) -> Result<Option<(usize, HashSet<String>)>> {
    // Two passes so only one closure is in memory at a time: retention needs
    // every manifest's header, marking only the retained closures.
    let files = store.manifest_files()?;
    let Some(keep) = retained(store, &files, now)? else {
        return Ok(None);
    };

    let mut mark: HashSet<String> = HashSet::new();
    for (flake, gen_id, path) in &files {
        if keep.contains(&format!("{flake}/{gen_id}"))
            && let Some(m) = store.load_manifest(path)?
        {
            mark.extend(m.closure.iter().map(|p| store_hash_of(p).to_string()));
        }
    }
    Ok(Some((keep.len(), mark)))
}

/// `box_sweep`, with `nars_listed` called once the NARs are listed and
/// before any is removed: the point where a test lets a writer in.
fn sweep(
    store: &Store,
    now: SystemTime,
    grace: Duration,
    lru: bool,
    nars_listed: impl FnOnce(),
) -> Result<SweepReport> {
    // No manifests means no mark set, which would sweep the whole store. That
    // is never a retention decision — it is a store that has not synced yet
    // (fresh volume, restored backup), so leave it alone.
    let Some((retained, mark)) = marked(store, now)? else {
        tracing::info!("box sweep skipped: no manifests to mark from");
        return Ok(SweepReport::default());
    };
    let mut live_nars: HashSet<String> = mark.iter().filter_map(|h| nar_of(store, h)).collect();

    let mut report = SweepReport {
        retained_manifests: retained,
        ..Default::default()
    };
    for (hash, mtime, _) in store.narinfo_files()? {
        if mark.contains(&hash) {
            continue;
        }
        let young = now.duration_since(mtime).unwrap_or(Duration::ZERO) < grace;
        if young || lru {
            report.skipped_young += usize::from(young);
            // Its NAR can be older than the narinfo, past grace already: a
            // pulled-through path that reuses a stored NAR. A narinfo the
            // sweep keeps must keep its NAR.
            live_nars.extend(nar_of(store, &hash));
            continue;
        }
        store.remove_narinfo(&hash)?;
        report.deleted.push(format!("{hash}.narinfo"));
    }
    let nars = store.nar_files()?;
    nars_listed();
    let young = |mtime: SystemTime| now.duration_since(mtime).unwrap_or(Duration::ZERO) < grace;
    for (file, mtime, _) in nars {
        if live_nars.contains(&file) {
            continue;
        }
        // Read again right before removing: a narinfo that names this NAR
        // resets its age, and may have done so since the listing, from this
        // process or from `serve` beside `kasha sweep`.
        if young(mtime) || !store.remove_nar_unless(&file, young)? {
            report.skipped_young += 1;
            continue;
        }
        report.deleted.push(format!("nar/{file}"));
    }
    tracing::info!(
        retained = report.retained_manifests,
        deleted = report.deleted.len(),
        skipped_young = report.skipped_young,
        "box sweep done"
    );
    Ok(report)
}

/// The NAR file a stored narinfo names, from the index.
fn nar_of(store: &Store, hash: &str) -> Option<String> {
    store
        .url_of(hash)
        .and_then(|u| u.strip_prefix("nar/").map(str::to_string))
}

/// A path used this recently is never evicted: a client that fetched its
/// narinfo may not have asked for the NAR yet.
const RECENT: Duration = Duration::from_secs(600);

/// How often `maintain` runs an eviction pass, whatever was stored since.
const PASS_EVERY: Duration = Duration::from_secs(300);

/// How often `serve`'s maintenance thread wakes.
pub const POLL: Duration = Duration::from_secs(5);

/// The cap on unlisted paths (ADR-0013) and what eviction did under it.
#[derive(Default)]
pub struct Lru {
    pub max_bytes: u64,
    /// Since start: narinfos evicted, and bytes of every file eviction
    /// removed.
    pub evicted: AtomicU64,
    pub evicted_bytes: AtomicU64,
    /// Bytes and number of unlisted paths after the last pass.
    pub bytes: AtomicU64,
    pub paths: AtomicU64,
}

impl Lru {
    pub fn new(max_bytes: u64) -> Self {
        Lru {
            max_bytes,
            ..Default::default()
        }
    }
}

#[derive(Debug, Default)]
pub struct EvictReport {
    /// Files eviction removed, as `<hash>.narinfo` and `nar/<file>`.
    pub evicted: Vec<String>,
    /// NARs no narinfo named, removed past the grace window.
    pub orphans: Vec<String>,
}

/// One eviction pass: while unlisted paths take more than the cap, remove
/// the least recently used, down to 90% of it. `busy` names NAR files a
/// fetch in flight produces or reuses; they stay.
pub fn evict(
    store: &Store,
    now: SystemTime,
    lru: &Lru,
    busy: &dyn Fn(&str) -> bool,
) -> Result<EvictReport> {
    evict_with(store, now, lru, busy, || ())
}

/// `evict`, with `listed` called once the store is listed and before
/// anything is removed: the point where a test lets a writer in.
fn evict_with(
    store: &Store,
    now: SystemTime,
    lru: &Lru,
    busy: &dyn Fn(&str) -> bool,
    listed: impl FnOnce(),
) -> Result<EvictReport> {
    // This runs beside mirror-down. Manifests are written by rename, and one
    // removed after the listing counts as absent; at worst a path goes just
    // as a new manifest lists it, and mirror-down fetches it as a gap.
    let mark = marked(store, now)?
        .map(|(_, mark)| mark)
        .unwrap_or_default();
    // A use in the future, beyond what clock skew explains (a clock step,
    // restored files), would make a path the most recent forever.
    let recent = |t: SystemTime| match now.duration_since(t) {
        Ok(age) => age < RECENT,
        Err(ahead) => ahead.duration() < RECENT,
    };
    let nars: HashMap<String, (SystemTime, u64)> = store
        .nar_files()?
        .into_iter()
        .map(|(file, mtime, size)| (file, (mtime, size)))
        .collect();
    let nar_size = |file: &str| nars.get(file).map_or(0, |&(_, size)| size);
    // Narinfos naming each NAR, listed or not: a NAR goes with the last.
    let mut refs: HashMap<String, usize> = HashMap::new();
    let mut listed_nars: HashSet<String> = HashSet::new();
    // (last use, store hash, narinfo size, NAR file) per unlisted path.
    let mut unlisted = Vec::new();
    for (hash, mtime, size) in store.narinfo_files()? {
        let nar = nar_of(store, &hash);
        if let Some(file) = &nar {
            *refs.entry(file.clone()).or_default() += 1;
        }
        if mark.contains(&hash) {
            listed_nars.extend(nar);
            continue;
        }
        let used = nar
            .as_ref()
            .and_then(|file| nars.get(file))
            .map_or(mtime, |&(nar_mtime, _)| mtime.max(nar_mtime));
        let used = if used > now && !recent(used) {
            SystemTime::UNIX_EPOCH
        } else {
            used
        };
        unlisted.push((used, hash, size, nar));
    }
    // A NAR counts once, and not at all while a listed path keeps it.
    let counted: HashSet<&str> = unlisted
        .iter()
        .filter_map(|(_, _, _, nar)| nar.as_deref())
        .filter(|file| !listed_nars.contains(*file))
        .collect();
    let mut bytes = unlisted.iter().map(|(_, _, size, _)| size).sum::<u64>()
        + counted.iter().map(|file| nar_size(file)).sum::<u64>();
    let mut paths = unlisted.len() as u64;
    listed();

    let mut report = EvictReport::default();
    let mut freed = 0;
    // A removal that fails stops the pass: going on would evict path after
    // path while freeing nothing.
    let mut failed = None;
    if bytes > lru.max_bytes {
        // Below the cap, so that the next pass is not due at the next path
        // stored.
        let target = lru.max_bytes / 10 * 9;
        unlisted.sort();
        for (used, hash, size, nar) in unlisted {
            if bytes <= target || recent(used) {
                break;
            }
            // Its narinfo goes with it, or the pass frees nothing for it and
            // evicts other paths instead.
            if nar.as_deref().is_some_and(busy) {
                continue;
            }
            // Read again under the lock: a request since the listing made
            // the narinfo or its NAR recent.
            let nar_recent = || {
                nar.as_deref()
                    .and_then(|file| store.nar_modified(file))
                    .is_some_and(recent)
            };
            match store.remove_narinfo_unless(&hash, |t| recent(t) || nar_recent()) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
            bytes = bytes.saturating_sub(size);
            paths -= 1;
            freed += size;
            report.evicted.push(format!("{hash}.narinfo"));
            let Some(file) = nar else { continue };
            let left = refs.get_mut(&file).expect("counted while listing");
            *left -= 1;
            if *left > 0 {
                continue;
            }
            match store.remove_nar_unless(&file, |t| recent(t) || busy(&file)) {
                Ok(true) => {
                    bytes = bytes.saturating_sub(nar_size(&file));
                    freed += nar_size(&file);
                    report.evicted.push(format!("nar/{file}"));
                }
                Ok(false) => {}
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            }
        }
    }
    // A push stores its NAR before the narinfo, so a NAR no narinfo names
    // goes only past the grace window, as in the sweep.
    let young = |t: SystemTime| now.duration_since(t).unwrap_or(Duration::ZERO) < GRACE;
    for (file, &(mtime, _)) in &nars {
        if failed.is_some() || refs.contains_key(file) || young(mtime) {
            continue;
        }
        match store.remove_nar_unless(file, |t| young(t) || busy(file)) {
            Ok(true) => report.orphans.push(format!("nar/{file}")),
            Ok(false) => {}
            Err(e) => failed = Some(e),
        }
    }

    let evicted = report
        .evicted
        .iter()
        .filter(|k| k.ends_with(".narinfo"))
        .count() as u64;
    lru.evicted.fetch_add(evicted, Ordering::Relaxed);
    lru.evicted_bytes.fetch_add(freed, Ordering::Relaxed);
    lru.bytes.store(bytes, Ordering::Relaxed);
    lru.paths.store(paths, Ordering::Relaxed);
    tracing::info!(
        evicted,
        freed,
        orphans = report.orphans.len(),
        bytes,
        paths,
        max_bytes = lru.max_bytes,
        "eviction pass done"
    );
    match failed {
        Some(e) => Err(e.context("eviction pass stopped")),
        None => Ok(report),
    }
}

/// How often `maintain` removes temp files a killed writer left behind.
pub const CLEAN_EVERY: Duration = Duration::from_secs(3600);

/// The box's housekeeping, on every box with or without a remote cache,
/// waking every `poll`. Never returns.
pub fn maintain(app: &App, poll: Duration) {
    let mut cleaned = Instant::now();
    // When the last eviction pass ended, the NAR bytes received by then, and
    // whether it left work undone: ended over the cap, or failed.
    let mut passed: Option<(Instant, u64, bool)> = None;
    let received = || {
        let pulled = app.pull.as_ref().map_or(0, |p| {
            p.stats.bytes_remote.load(Ordering::Relaxed)
                + p.stats.bytes_upstream.load(Ordering::Relaxed)
        });
        pulled + app.counters.bytes_ingested.load(Ordering::Relaxed)
    };
    let busy = |file: &str| app.pull.as_ref().is_some_and(|p| p.busy(file));
    let mut reencoded: Option<Instant> = None;
    loop {
        std::thread::sleep(poll);
        // What a crash shortly before the last start left behind was too
        // young to remove then.
        if cleaned.elapsed() >= CLEAN_EVERY {
            let stale = app.store.clean_temps();
            if stale > 0 {
                tracing::info!(stale, "removed abandoned temp files");
            }
            cleaned = Instant::now();
        }
        if let Some(r) = &app.reencode
            && reencoded.is_none_or(|t| t.elapsed() >= PASS_EVERY)
        {
            if let Err(e) = r.pass(&app.store, crate::reencode::BUDGET) {
                tracing::warn!(error = format!("{e:#}"), "re-encode pass failed");
            }
            reencoded = Some(Instant::now());
        }
        let Some(lru) = &app.lru else { continue };
        let now_received = received();
        let due = passed.is_none_or(|(at, seen, undone)| {
            let bytes = lru.bytes.load(Ordering::Relaxed);
            pass_due(
                at.elapsed(),
                now_received.saturating_sub(seen),
                undone,
                bytes,
                lru.max_bytes,
            )
        });
        if !due {
            continue;
        }
        let failed = match evict(&app.store, SystemTime::now(), lru, &busy) {
            Ok(_) => false,
            Err(e) => {
                tracing::warn!(error = format!("{e:#}"), "eviction pass failed");
                true
            }
        };
        let over = lru.bytes.load(Ordering::Relaxed) > lru.max_bytes;
        passed = Some((Instant::now(), now_received, failed || over));
    }
}

/// Whether `maintain` runs a pass, `since` the last one, which left
/// `bytes` of unlisted paths and work `undone` (over the cap, or failed),
/// with `grown` NAR bytes received since.
fn pass_due(since: Duration, grown: u64, undone: bool, bytes: u64, max_bytes: u64) -> bool {
    // Bytes received approximate what was stored: a pass is due early once
    // they could have taken the unlisted paths over the cap. At least a
    // tenth of the cap, though: a pass that ended over it, with only recent
    // paths left, would otherwise rerun every poll.
    let headroom = max_bytes.saturating_sub(bytes).max(max_bytes / 10);
    // A quiet box under the cap needs no pass, bar the hourly one for what
    // no byte count shows: a manifest mirror-down dropped, a narinfo pushed
    // for a NAR the box had.
    grown > headroom || (since >= PASS_EVERY && (grown > 0 || undone)) || since >= CLEAN_EVERY
}

/// Remote sweep: the only place manifests are deleted. Marks only from v3
/// manifests, so v2 manifests, orphaned `.drv` objects, and broken v2
/// generations are swept as ordinary garbage.
pub fn remote_sweep(
    remote: &dyn Remote,
    policy: &Policy,
    now: SystemTime,
    grace: Duration,
    dry_run: bool,
) -> Result<SweepReport> {
    if dry_run {
        return sweep_remote(remote, policy, now, grace, true);
    }
    // Before the listing, so a writer whose manifest the listing misses sees
    // the lease.
    let mut lease = crate::lease::begin(remote, now)?;
    let report = sweep_remote(remote, policy, now, grace, false);
    // Also after a failed sweep: a lease left running makes every writer
    // wait until it goes stale.
    if let Err(e) = crate::lease::finish(remote, &mut lease, SystemTime::now().max(now)) {
        tracing::warn!("{e:#}");
    }
    report
}

fn sweep_remote(
    remote: &dyn Remote,
    policy: &Policy,
    now: SystemTime,
    grace: Duration,
    dry_run: bool,
) -> Result<SweepReport> {
    // LIST the whole bucket first; roots/ decisions come after (race note in
    // module docs).
    let listing = remote.list("")?;
    let mut narinfos: Vec<(&str, SystemTime)> = Vec::new(); // (hash, t)
    let mut nars: Vec<(&str, SystemTime)> = Vec::new(); // (key, t)
    let mut roots: Vec<(&str, SystemTime)> = Vec::new();
    for (key, t) in &listing {
        if let Some(h) = key.strip_suffix(".narinfo") {
            if !key.contains('/') {
                narinfos.push((h, *t));
            }
        } else if key.starts_with("nar/") {
            nars.push((key, *t));
        } else if key.starts_with("roots/") {
            roots.push((key, *t));
        }
        // Anything else (nix-cache-info, logs) is not ours to delete.
    }
    tracing::info!(
        objects = listing.len(),
        narinfos = narinfos.len(),
        nars = nars.len(),
        roots = roots.len(),
        "remote sweep: bucket listed"
    );

    // Retention over parseable v3 manifests; the rest of roots/ is garbage.
    let read = fan_out(
        &roots,
        PROGRESS_EVERY,
        "remote sweep: reading manifests",
        |(key, t)| {
            let m = remote.get(key)?.as_deref().map(Manifest::parse);
            Ok((*key, *t, m))
        },
    )?;
    let mut gens = Vec::new();
    let mut manifests = Vec::new();
    let mut garbage_roots: Vec<(&str, SystemTime)> = Vec::new();
    for (key, t, m) in read {
        match m {
            Some(Ok(m)) => {
                gens.push(to_gen(key.to_string(), &m));
                manifests.push((key.to_string(), t, m));
            }
            _ => garbage_roots.push((key, t)),
        }
    }
    let keep = retain(&gens, policy, now);
    tracing::info!(
        manifests = manifests.len(),
        garbage_roots = garbage_roots.len(),
        retained = keep.len(),
        "remote sweep: manifests read"
    );

    let mut mark: HashSet<&str> = HashSet::new();
    for (key, _, m) in &manifests {
        if keep.contains(key) {
            mark.extend(m.closure.iter().map(|p| store_hash_of(p)));
        }
    }

    // Live nar keys: URL fields of retained narinfos (the only per-object
    // reads). Each is an independent round trip, so fan them out.
    let marked: Vec<&str> = narinfos
        .iter()
        .map(|(h, _)| *h)
        .filter(|h| mark.contains(h))
        .collect();
    let live_nars: HashSet<String> = fan_out(
        &marked,
        PROGRESS_EVERY,
        "remote sweep: reading narinfos",
        |h| {
            let Some(raw) = remote.get(&format!("{h}.narinfo"))? else {
                return Ok(None);
            };
            Ok(crate::narinfo::NarInfo::parse(std::str::from_utf8(&raw)?)
                .ok()
                .map(|info| info.url))
        },
    )?
    .into_iter()
    .flatten()
    .collect();
    tracing::info!(live_nars = live_nars.len(), "remote sweep: narinfos read");

    let mut report = SweepReport {
        retained_manifests: keep.len(),
        ..Default::default()
    };
    // Collect first, delete after: batched deletes need the whole set, and a
    // sweep that dies mid-delete is picked up by the next run either way.
    let kill = |key: String, t: SystemTime, report: &mut SweepReport| {
        if now.duration_since(t).unwrap_or(Duration::ZERO) < grace {
            report.skipped_young += 1;
            return;
        }
        report.deleted.push(key);
    };

    for (key, t, _) in &manifests {
        if !keep.contains(key) {
            kill(key.clone(), *t, &mut report);
        }
    }
    for (key, t) in garbage_roots {
        kill(key.to_string(), t, &mut report);
    }
    for (h, t) in &narinfos {
        if !mark.contains(h) {
            kill(format!("{h}.narinfo"), *t, &mut report);
        }
    }
    for (key, t) in &nars {
        if !live_nars.contains(*key) {
            kill(key.to_string(), *t, &mut report);
        }
    }
    rescue_late_roots(remote, &roots, &mark, &mut report)?;
    if !dry_run {
        tracing::info!(deleted = report.deleted.len(), "remote sweep: deleting");
        remote.delete_many(&report.deleted)?;
    }
    tracing::info!(
        retained = report.retained_manifests,
        deleted = report.deleted.len(),
        skipped_young = report.skipped_young,
        rescued = report.rescued,
        dry_run,
        "remote sweep done"
    );
    Ok(report)
}

/// Drops from `report.deleted` what manifests published or overwritten since
/// the listing root, with their NARs: a writer that found a path present roots
/// it without uploading it again, so the path is old and the grace window does
/// not cover it. Narrows the race to the deletes themselves; `kasha emit` and
/// box mirror-up close the rest through the sweep lease.
fn rescue_late_roots(
    remote: &dyn Remote,
    seen: &[(&str, SystemTime)],
    already_marked: &HashSet<&str>,
    report: &mut SweepReport,
) -> Result<()> {
    let seen: HashMap<&str, SystemTime> = seen.iter().copied().collect();
    let late: Vec<String> = remote
        .list("roots/")?
        .into_iter()
        .filter(|(k, t)| seen.get(k.as_str()) != Some(t))
        .map(|(k, _)| k)
        .collect();
    if late.is_empty() {
        return Ok(());
    }
    // An unparseable late manifest is young, so this sweep keeps it anyway.
    let marked: HashSet<String> = fan_out(
        &late,
        PROGRESS_EVERY,
        "remote sweep: reading late manifests",
        |key| Ok(remote.get(key)?.and_then(|b| Manifest::parse(&b).ok())),
    )?
    .into_iter()
    .flatten()
    .flat_map(|m| m.closure.into_iter().map(|p| store_hash_of(&p).to_string()))
    .filter(|h| !already_marked.contains(h.as_str()))
    .collect();
    let narinfos: HashSet<String> = report
        .deleted
        .iter()
        .filter_map(|k| k.strip_suffix(".narinfo"))
        .filter(|h| marked.contains(*h))
        .map(|h| format!("{h}.narinfo"))
        .collect();
    // Read every newly marked narinfo, not only those in `report.deleted`: a
    // young or newly uploaded narinfo can reuse an old shared NAR that is
    // scheduled for deletion.
    let nars: HashSet<String> = if report.deleted.iter().any(|k| k.starts_with("nar/")) {
        let to_read: Vec<&String> = marked.iter().collect();
        fan_out(
            &to_read,
            PROGRESS_EVERY,
            "remote sweep: reading rescued narinfos",
            |h| {
                let Some(raw) = remote.get(&format!("{h}.narinfo"))? else {
                    return Ok(None);
                };
                Ok(crate::narinfo::NarInfo::parse(std::str::from_utf8(&raw)?)
                    .ok()
                    .map(|info| info.url))
            },
        )?
        .into_iter()
        .flatten()
        .collect()
    } else {
        HashSet::new()
    };
    let late_roots: HashSet<&str> = late.iter().map(String::as_str).collect();
    report
        .deleted
        .retain(|k| !late_roots.contains(k.as_str()) && !narinfos.contains(k) && !nars.contains(k));
    report.rescued = narinfos.len();
    tracing::info!(
        late_manifests = late.len(),
        rescued = report.rescued,
        "remote sweep: late manifests read"
    );
    Ok(())
}

/// One manifest under `roots/`, with the verdict `remote_sweep` would apply
/// under the same policy; `None` for an object it would delete as garbage.
pub struct Listed {
    pub key: String,
    pub generation: Option<(Gen, Verdict)>,
}

/// Retention preview of the remote cache from manifest headers alone: one
/// ranged GET per manifest instead of a full read plus a narinfo read per
/// retained path. Trusts the header: a manifest whose closure fails
/// validation shows a verdict here but is garbage to the sweep.
pub fn remote_ls(remote: &dyn Remote, policy: &Policy, now: SystemTime) -> Result<Vec<Listed>> {
    let roots = remote.list("roots/")?;
    let heads = fan_out(
        &roots,
        PROGRESS_EVERY,
        "ls: reading manifest headers",
        |(key, _)| {
            let head = match remote.get_prefix(key, HEAD_BYTES)? {
                Some(b) if b.len() == HEAD_BYTES => match Head::from_prefix(&b) {
                    Some(h) => Some(h),
                    None => remote.get(key)?.as_deref().and_then(Head::from_prefix),
                },
                b => b.as_deref().and_then(Head::from_prefix),
            };
            Ok((key.clone(), head))
        },
    )?;
    let mut gens = Vec::new();
    let mut garbage = Vec::new();
    for (key, head) in heads {
        match head {
            Some(h) => gens.push(Gen {
                gen_id: h.gen_id.clone(),
                time: h.time().unwrap_or(SystemTime::UNIX_EPOCH),
                id: key,
                flake: h.flake,
                branch: h.branch,
                attr: h.attr,
            }),
            None => garbage.push(key),
        }
    }
    let v = verdicts(&gens, policy, now);
    Ok(gens
        .into_iter()
        .zip(v)
        .map(|(g, v)| Listed {
            key: g.id.clone(),
            generation: Some((g, v)),
        })
        .chain(garbage.into_iter().map(|key| Listed {
            key,
            generation: None,
        }))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::narinfo::{NarInfo, PubKey};
    use crate::remote::fake::FakeRemote;
    use data_encoding::BASE64;
    use ed25519_dalek::{Signer, SigningKey};

    fn object(c: char, name: &str) -> (String, String, Vec<u8>) {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        let hash: String = std::iter::repeat_n(c, 32).collect();
        let body = format!(
            "StorePath: /nix/store/{hash}-{name}\n\
URL: nar/{hash}.nar.xz\n\
NarHash: sha256:00g966jlz9h37xkb9pmr3rc700i4k19mkyqm3gmwvlaik16qam5x\n\
NarSize: 8\n\
References: \n"
        );
        let info = NarInfo::parse(&body).unwrap();
        let sig = sk.sign(info.fingerprint().as_bytes());
        (
            hash,
            format!("{body}Sig: test-1:{}\n", BASE64.encode(&sig.to_bytes())),
            b"NAR".to_vec(),
        )
    }

    #[allow(dead_code)]
    fn test_key() -> PubKey {
        let sk = SigningKey::from_bytes(&[5u8; 32]);
        PubKey::parse(&format!(
            "test-1:{}",
            BASE64.encode(sk.verifying_key().as_bytes())
        ))
        .unwrap()
    }

    fn manifest_at(gen_id: &str, branch: &str, paths: &[String], ts: &str) -> Vec<u8> {
        serde_json::json!({
            "version": 3, "flake": "znix", "gen": gen_id, "branch": branch,
            "attr": "x", "timestamp": ts, "closure": paths,
        })
        .to_string()
        .into_bytes()
    }

    /// An empty store root of its own.
    fn tmp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "kasha-gc-{name}-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn age(path: &std::path::Path, t: SystemTime) {
        std::fs::File::open(path).unwrap().set_modified(t).unwrap();
    }

    /// Store a path, NAR first, both files last modified at `t`.
    fn put_path(store: &Store, info: &str, nar: &[u8], t: SystemTime) {
        let parsed = NarInfo::parse(info).unwrap();
        let file = parsed.url.strip_prefix("nar/").unwrap();
        store.put_nar(file, nar).unwrap();
        store.put_narinfo(&parsed, info.as_bytes()).unwrap();
        age(&store.nar_path(file).unwrap(), t);
        age(&store.narinfo_path(parsed.store_hash()).unwrap(), t);
    }

    fn ts(now: SystemTime, days_ago: u64) -> String {
        crate::timestamp::format_rfc3339_seconds(now - Duration::from_secs(days_ago * 86400))
    }

    #[test]
    fn remote_sweep_full_scenario() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(100 * 86400);
        let remote = FakeRemote::default();

        // Gen A: newest of its group, old — retained by N=... it's the only main gen.
        let (ha, ia, na) = object('a', "pkg-a");
        remote.insert_at(&format!("{ha}.narinfo"), ia.as_bytes(), old);
        remote.insert_at(&format!("nar/{ha}.nar.xz"), &na, old);
        remote.insert_at(
            "roots/znix/main-1-x.json",
            &manifest_at(
                "main-1-x",
                "main",
                &[format!("/nix/store/{ha}-pkg-a")],
                &ts(now, 100),
            ),
            old,
        );
        // Gen B: old feature gen, second-newest in its group of two -> swept.
        let (hb, ib, nb) = object('b', "pkg-b");
        remote.insert_at(&format!("{hb}.narinfo"), ib.as_bytes(), old);
        remote.insert_at(&format!("nar/{hb}.nar.xz"), &nb, old);
        remote.insert_at(
            "roots/znix/feat-1-x.json",
            &manifest_at(
                "feat-1-x",
                "feature",
                &[format!("/nix/store/{hb}-pkg-b")],
                &ts(now, 100),
            ),
            old,
        );
        let (hc, ic, nc) = object('c', "pkg-c");
        remote.insert_at(&format!("{hc}.narinfo"), ic.as_bytes(), old);
        remote.insert_at(&format!("nar/{hc}.nar.xz"), &nc, old);
        remote.insert_at(
            "roots/znix/feat-2-x.json",
            &manifest_at(
                "feat-2-x",
                "feature",
                &[format!("/nix/store/{hc}-pkg-c")],
                &ts(now, 50),
            ),
            old,
        );
        // v2 manifest: ordinary garbage.
        remote.insert_at(
            "roots/znix/old-v2.json",
            br#"{"version":2,"flake":"znix","gen":"old-v2","timestamp":"2025-01-01T00:00:00Z","roots":[{"outPath":"/nix/store/x","drvPath":"/nix/store/y"}]}"#,
            old,
        );
        // Orphan nar (e.g. a .drv leftover) and a young orphan under grace.
        remote.insert_at("nar/orphan.nar.xz", b"X", old);
        remote.insert_at("nar/young.nar.xz", b"Y", now);
        // Foreign key: untouched.
        remote.insert_at("nix-cache-info", b"StoreDir: /nix/store\n", old);

        let report = remote_sweep(&remote, &Policy::remote(), now, GRACE, false).unwrap();
        assert_eq!(report.retained_manifests, 2); // main-1 + feat-2 (newest per group)
        let mut deleted = report.deleted.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            vec![
                format!("{hb}.narinfo"),
                "nar/".to_string() + &hb + ".nar.xz",
                "nar/orphan.nar.xz".to_string(),
                "roots/znix/feat-1-x.json".to_string(),
                "roots/znix/old-v2.json".to_string(),
            ]
        );
        assert_eq!(report.skipped_young, 1);
        let keys = remote.keys();
        assert!(keys.contains(&format!("{ha}.narinfo")));
        assert!(keys.contains(&format!("{hc}.narinfo")));
        assert!(keys.contains(&"nix-cache-info".to_string()));
        assert!(keys.contains(&"nar/young.nar.xz".to_string()));

        // Idempotent second run deletes nothing.
        let again = remote_sweep(&remote, &Policy::remote(), now, GRACE, false).unwrap();
        assert!(again.deleted.is_empty());
    }

    #[test]
    fn ls_agrees_with_the_sweep() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(100 * 86400);
        let remote = FakeRemote::default();
        let paths = [format!("/nix/store/{}-x", "a".repeat(32))];
        for (gen_id, branch, days) in [
            ("main-1", "main", 100),
            ("feat-1", "feature", 100),
            ("feat-2", "feature", 50),
        ] {
            remote.insert_at(
                &format!("roots/znix/{gen_id}.json"),
                &manifest_at(gen_id, branch, &paths, &ts(now, days)),
                old,
            );
        }
        remote.insert_at("roots/znix/bad.json", b"{}", old);

        let listed = remote_ls(&remote, &Policy::remote(), now).unwrap();
        let verdict = |key: &str| {
            let l = listed.iter().find(|l| l.key == key).unwrap();
            l.generation.as_ref().map(|(_, v)| *v)
        };
        assert_eq!(verdict("roots/znix/main-1.json"), Some(Verdict::KeepCount));
        assert_eq!(verdict("roots/znix/feat-2.json"), Some(Verdict::KeepCount));
        assert_eq!(verdict("roots/znix/feat-1.json"), Some(Verdict::Drop));
        assert_eq!(verdict("roots/znix/bad.json"), None);

        let report = remote_sweep(&remote, &Policy::remote(), now, GRACE, true).unwrap();
        let mut dropped: Vec<&str> = listed
            .iter()
            .filter(|l| !l.generation.as_ref().is_some_and(|(_, v)| v.keeps()))
            .map(|l| l.key.as_str())
            .collect();
        dropped.sort();
        let mut swept: Vec<&str> = report
            .deleted
            .iter()
            .map(String::as_str)
            .filter(|k| k.starts_with("roots/"))
            .collect();
        swept.sort();
        assert_eq!(dropped, swept);
    }

    /// A remote where a writer publishes `late` between the sweep's bucket
    /// listing and its re-read of `roots/`.
    struct LateRoots {
        inner: FakeRemote,
        late: std::sync::Mutex<Option<(String, Vec<u8>)>>,
    }

    impl Remote for LateRoots {
        fn list(&self, prefix: &str) -> Result<Vec<(String, SystemTime)>> {
            if prefix == "roots/"
                && let Some((key, body)) = self.late.lock().unwrap().take()
            {
                self.inner.insert(&key, &body);
            }
            self.inner.list(prefix)
        }
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(key)
        }
        fn get_stream(&self, key: &str) -> Result<Option<Box<dyn std::io::Read + '_>>> {
            self.inner.get_stream(key)
        }
        fn exists(&self, key: &str) -> Result<bool> {
            self.inner.exists(key)
        }
        fn put(&self, key: &str, body: &[u8]) -> Result<()> {
            self.inner.put(key, body)
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.inner.delete(key)
        }
    }

    #[test]
    fn remote_sweep_keeps_old_paths_a_manifest_published_mid_sweep_roots() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(100 * 86400);
        let (ha, ia, na) = object('a', "pkg-a");
        let (hb, ib, nb) = object('b', "pkg-b");
        let remote = LateRoots {
            inner: FakeRemote::default(),
            // Roots pkg-a, which the writer found present and did not upload.
            late: std::sync::Mutex::new(Some((
                "roots/znix/main-2-x.json".into(),
                manifest_at(
                    "main-2-x",
                    "main",
                    &[format!("/nix/store/{ha}-pkg-a")],
                    &ts(now, 0),
                ),
            ))),
        };
        for (h, i, n) in [(&ha, &ia, &na), (&hb, &ib, &nb)] {
            remote
                .inner
                .insert_at(&format!("{h}.narinfo"), i.as_bytes(), old);
            remote.inner.insert_at(&format!("nar/{h}.nar.xz"), n, old);
        }

        let report = remote_sweep(&remote, &Policy::remote(), now, GRACE, false).unwrap();
        assert_eq!(report.rescued, 1);
        let mut deleted = report.deleted.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            vec![format!("{hb}.narinfo"), format!("nar/{hb}.nar.xz")]
        );
        let keys = remote.inner.keys();
        assert!(keys.contains(&format!("{ha}.narinfo")));
        assert!(keys.contains(&format!("nar/{ha}.nar.xz")));
    }

    #[test]
    fn remote_sweep_keeps_an_old_shared_nar_of_a_young_narinfo_rooted_mid_sweep() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(100 * 86400);
        let (ha, ia, na) = object('a', "pkg-a");
        let shared = "nar/shared.nar.xz";
        let ia = ia.replace(&format!("nar/{ha}.nar.xz"), shared);
        let remote = LateRoots {
            inner: FakeRemote::default(),
            late: std::sync::Mutex::new(Some((
                "roots/znix/main-2-x.json".into(),
                manifest_at(
                    "main-2-x",
                    "main",
                    &[format!("/nix/store/{ha}-pkg-a")],
                    &ts(now, 0),
                ),
            ))),
        };
        // Young narinfo (skipped by grace, so not in `report.deleted`) naming
        // an old shared NAR (past grace, scheduled for deletion).
        remote
            .inner
            .insert_at(&format!("{ha}.narinfo"), ia.as_bytes(), now);
        remote.inner.insert_at(shared, &na, old);

        let report = remote_sweep(&remote, &Policy::remote(), now, GRACE, false).unwrap();
        assert!(report.deleted.is_empty(), "deleted {:?}", report.deleted);
        assert!(remote.inner.keys().contains(&shared.to_string()));
    }

    #[test]
    fn remote_sweep_keeps_an_overwritten_manifest_and_its_closure() {
        let now = SystemTime::now();
        let old = now - Duration::from_secs(100 * 86400);
        let (ha, ia, na) = object('a', "pkg-a");
        let (hb, ib, nb) = object('b', "pkg-b");
        let remote = LateRoots {
            inner: FakeRemote::default(),
            // Overwrites the dropped manifest with a newer timestamp rooting pkg-a.
            late: std::sync::Mutex::new(Some((
                "roots/znix/feat-1-x.json".into(),
                manifest_at(
                    "feat-1-x",
                    "feature",
                    &[format!("/nix/store/{ha}-pkg-a")],
                    &ts(now, 0),
                ),
            ))),
        };
        for (h, i, n) in [(&ha, &ia, &na), (&hb, &ib, &nb)] {
            remote
                .inner
                .insert_at(&format!("{h}.narinfo"), i.as_bytes(), old);
            remote.inner.insert_at(&format!("nar/{h}.nar.xz"), n, old);
        }
        // feat-1-x is dropped at the first listing (second-newest in feature);
        // feat-2-x is retained.
        remote.inner.insert_at(
            "roots/znix/feat-1-x.json",
            &manifest_at(
                "feat-1-x",
                "feature",
                &[format!("/nix/store/{ha}-pkg-a")],
                &ts(now, 100),
            ),
            old,
        );
        remote.inner.insert_at(
            "roots/znix/feat-2-x.json",
            &manifest_at(
                "feat-2-x",
                "feature",
                &[format!("/nix/store/{hb}-pkg-b")],
                &ts(now, 50),
            ),
            old,
        );

        let report = remote_sweep(&remote, &Policy::remote(), now, GRACE, false).unwrap();
        assert!(report.deleted.is_empty(), "deleted {:?}", report.deleted);
        let keys = remote.inner.keys();
        assert!(keys.contains(&"roots/znix/feat-1-x.json".to_string()));
        assert!(keys.contains(&format!("{ha}.narinfo")));
        assert!(keys.contains(&format!("nar/{ha}.nar.xz")));
    }

    #[test]
    fn remote_sweep_finishes_the_lease_even_when_the_sweep_fails() {
        struct FailingList(FakeRemote);
        impl Remote for FailingList {
            fn list(&self, _: &str) -> Result<Vec<(String, SystemTime)>> {
                anyhow::bail!("list failed")
            }
            fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
                self.0.get(key)
            }
            fn get_stream(&self, key: &str) -> Result<Option<Box<dyn std::io::Read + '_>>> {
                self.0.get_stream(key)
            }
            fn exists(&self, key: &str) -> Result<bool> {
                self.0.exists(key)
            }
            fn put(&self, key: &str, body: &[u8]) -> Result<()> {
                self.0.put(key, body)
            }
            fn delete(&self, key: &str) -> Result<()> {
                self.0.delete(key)
            }
        }
        let now = SystemTime::now();
        let remote = FailingList(FakeRemote::default());
        assert!(remote_sweep(&remote, &Policy::remote(), now, GRACE, false).is_err());
        let lease: crate::lease::Lease =
            serde_json::from_slice(&remote.0.get(crate::lease::KEY).unwrap().unwrap()).unwrap();
        assert!(lease.finished.is_some());
    }

    #[test]
    fn remote_sweep_holds_the_lease_and_a_dry_run_does_not() {
        let now = SystemTime::now();
        let remote = FakeRemote::default();
        remote.insert_at("nar/orphan.nar.xz", b"X", now - Duration::from_secs(90000));
        remote_sweep(&remote, &Policy::remote(), now, GRACE, true).unwrap();
        assert!(!remote.keys().contains(&crate::lease::KEY.to_string()));

        remote_sweep(&remote, &Policy::remote(), now, GRACE, false).unwrap();
        let lease: crate::lease::Lease =
            serde_json::from_slice(&remote.get(crate::lease::KEY).unwrap().unwrap()).unwrap();
        assert_eq!(lease.started, crate::timestamp::format_rfc3339_seconds(now));
        assert!(lease.finished.is_some());
    }

    #[test]
    fn remote_sweep_dry_run_deletes_nothing() {
        let now = SystemTime::now();
        let remote = FakeRemote::default();
        remote.insert_at("nar/orphan.nar.xz", b"X", now - Duration::from_secs(90000));
        let report = remote_sweep(&remote, &Policy::remote(), now, GRACE, true).unwrap();
        assert_eq!(report.deleted, vec!["nar/orphan.nar.xz".to_string()]);
        assert_eq!(remote.keys(), vec!["nar/orphan.nar.xz".to_string()]);
    }

    #[test]
    fn box_sweep_marks_newest_and_guards_local_origin() {
        let now = SystemTime::now();
        let dir = std::env::temp_dir().join(format!(
            "kasha-gc-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir).unwrap();

        // 4 main gens (a..d, newest first a) -> box keeps 3 newest.
        let mut hashes = Vec::new();
        for (i, c) in ['a', 'b', 'c', 'd'].iter().enumerate() {
            let (h, info, nar) = object(*c, &format!("pkg-{c}"));
            store.put_nar(&format!("{h}.nar.xz"), &nar[..]).unwrap();
            store
                .put_narinfo(&NarInfo::parse(&info).unwrap(), info.as_bytes())
                .unwrap();
            let mb = manifest_at(
                &format!("main-{i}-x"),
                "main",
                &[format!("/nix/store/{h}-pkg-{c}")],
                &ts(now, (i as u64) * 10),
            );
            store
                .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
                .unwrap();
            hashes.push(h);
        }
        // Unmirrored local-origin feature gen, older than everything: guarded.
        let (he, ie, ne) = object('e', "pkg-e");
        store.put_nar(&format!("{he}.nar.xz"), &ne[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&ie).unwrap(), ie.as_bytes())
            .unwrap();
        let mb = manifest_at(
            "local-1-x",
            "feature",
            &[format!("/nix/store/{he}-pkg-e")],
            &ts(now, 300),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();
        store.mark_local_origin("znix", "local-1-x").unwrap();

        // Grace covers everything -> nothing deleted yet.
        let r = box_sweep(&store, now, GRACE, false).unwrap();
        assert!(r.deleted.is_empty());
        assert!(r.skipped_young > 0);

        // Zero grace: gen 'd' (4th newest main) swept; local-origin 'e' kept.
        let r = box_sweep(&store, now, Duration::ZERO, false).unwrap();
        let mut deleted = r.deleted.clone();
        deleted.sort();
        let hd = &hashes[3];
        assert_eq!(
            deleted,
            vec![format!("{hd}.narinfo"), format!("nar/{hd}.nar.xz")]
        );
        assert!(store.has(&hashes[0]));
        assert!(store.has(he.as_str()));
        // Manifests are never deleted by the box.
        assert_eq!(store.manifest_files().unwrap().len(), 5);

        // Once mirrored, the guard lifts; 'e' is still newest in its group
        // so it stays retained by count.
        store.mark_mirrored("znix", "local-1-x", &mb).unwrap();
        let r = box_sweep(&store, now, Duration::ZERO, false).unwrap();
        assert!(r.deleted.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn box_sweep_keeps_the_nar_of_a_narinfo_it_keeps() {
        let now = SystemTime::now();
        let dir = std::env::temp_dir().join(format!(
            "kasha-gc-young-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        // A retained generation, so the sweep has a mark set.
        let (ha, ia, na) = object('a', "pkg-a");
        store.put_nar(&format!("{ha}.nar.xz"), &na[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&ia).unwrap(), ia.as_bytes())
            .unwrap();
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{ha}-pkg-a")],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();

        // In no manifest: a NAR past grace under a narinfo still within it.
        let (hb, ib, nb) = object('b', "pkg-b");
        let nar = format!("{hb}.nar.xz");
        store.put_nar(&nar, &nb[..]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(store.nar_path(&nar).unwrap())
            .unwrap()
            .set_modified(now - 2 * GRACE)
            .unwrap();
        store
            .put_narinfo(&NarInfo::parse(&ib).unwrap(), ib.as_bytes())
            .unwrap();

        let r = box_sweep(&store, now, GRACE, false).unwrap();
        assert!(r.deleted.is_empty(), "deleted {:?}", r.deleted);
        assert!(store.nar_path(&nar).unwrap().exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn box_sweep_spares_a_nar_reused_while_it_runs() {
        let now = SystemTime::now();
        let dir = std::env::temp_dir().join(format!(
            "kasha-gc-reuse-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        // A retained generation, so the sweep has a mark set.
        let (ha, ia, na) = object('a', "pkg-a");
        store.put_nar(&format!("{ha}.nar.xz"), &na[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&ia).unwrap(), ia.as_bytes())
            .unwrap();
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{ha}-pkg-a")],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();

        // A NAR no narinfo names, past grace: the sweep is about to take it.
        let (_, ib, nb) = object('b', "pkg-b");
        let info = NarInfo::parse(&ib).unwrap();
        let nar = info.url.strip_prefix("nar/").unwrap();
        store.put_nar(nar, &nb[..]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(store.nar_path(nar).unwrap())
            .unwrap()
            .set_modified(now - 2 * GRACE)
            .unwrap();

        // Pull-through publishes a path that reuses it after the sweep has
        // listed narinfos and NARs.
        let r = sweep(&store, now, GRACE, false, || {
            let published = store.publish_pulled(&info, ib.as_bytes(), None).unwrap();
            assert_eq!(published, crate::store::Published::Stored);
        })
        .unwrap();
        assert!(r.deleted.is_empty(), "deleted {:?}", r.deleted);
        assert!(store.nar_path(nar).unwrap().exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Narinfos on disk whose NAR is not.
    fn dangling(store: &Store) -> Vec<String> {
        store
            .narinfo_files()
            .unwrap()
            .into_iter()
            .map(|(hash, _, _)| hash)
            .filter(|hash| {
                let text = store.read_narinfo(hash).unwrap().unwrap();
                let url = NarInfo::parse(&text).unwrap().url;
                !store
                    .nar_path(url.strip_prefix("nar/").unwrap())
                    .unwrap()
                    .exists()
            })
            .collect()
    }

    #[test]
    fn box_sweep_spares_a_nar_a_push_names_while_it_runs() {
        let now = SystemTime::now();
        let store = Store::open(tmp("push")).unwrap();
        let (ha, ia, na) = object('a', "pkg-a");
        put_path(&store, &ia, &na, now);
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{ha}-pkg-a")],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();

        // A NAR no narinfo names, past grace. A push whose NAR the box has
        // already skips the upload and sends only the narinfo.
        let (_, ib, nb) = object('b', "pkg-b");
        let info = NarInfo::parse(&ib).unwrap();
        let nar = info.url.strip_prefix("nar/").unwrap();
        store.put_nar(nar, &nb[..]).unwrap();
        age(&store.nar_path(nar).unwrap(), now - 2 * GRACE);

        let r = sweep(&store, now, GRACE, false, || {
            store.put_narinfo(&info, ib.as_bytes()).unwrap();
        })
        .unwrap();
        assert!(r.deleted.is_empty(), "deleted {:?}", r.deleted);
        assert!(dangling(&store).is_empty());
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn box_sweep_spares_a_store_with_no_manifests() {
        let now = SystemTime::now();
        let dir = std::env::temp_dir().join(format!(
            "kasha-gc-empty-{}",
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir).unwrap();
        let (h, info, nar) = object('a', "pkg-a");
        store.put_nar(&format!("{h}.nar.xz"), &nar[..]).unwrap();
        store
            .put_narinfo(&NarInfo::parse(&info).unwrap(), info.as_bytes())
            .unwrap();

        // Unreachable from any manifest and past every grace: still spared,
        // because an empty mark set means "not synced", not "retain nothing".
        let r = box_sweep(&store, now, Duration::ZERO, false).unwrap();
        assert!(r.deleted.is_empty());
        assert!(store.has(h.as_str()));
        let _ = std::fs::remove_dir_all(dir);
    }

    const DAY: Duration = Duration::from_secs(86400);

    fn app(store: Store, lru: Option<Lru>) -> std::sync::Arc<App> {
        std::sync::Arc::new(App {
            store: store.into(),
            keys: vec![],
            token: None,
            status: Default::default(),
            counters: Default::default(),
            ages: Default::default(),
            priority: 10,
            pull: None,
            lru,
            reencode: None,
        })
    }

    /// Serve `app` on localhost; returns the base URL.
    fn serve(app: std::sync::Arc<App>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.server_addr().to_ip().unwrap());
        std::thread::spawn(move || {
            while let Ok(req) = server.recv() {
                crate::server::handle(&app, req);
            }
        });
        base
    }

    fn get(url: &str) -> u16 {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let mut resp = agent.get(url).call().unwrap();
        let _ = resp.body_mut().read_to_vec().unwrap();
        resp.status().as_u16()
    }

    /// Unlisted paths `a`, `b`, … with NARs of `nar` bytes, `a` used
    /// longest ago; returns their store hashes.
    fn unlisted(store: &Store, now: SystemTime, names: &[char], nar: usize) -> Vec<String> {
        names
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                let (h, info, _) = object(c, &format!("pkg-{c}"));
                let days = (names.len() - i) as u32;
                put_path(store, &info, &vec![b'x'; nar], now - DAY * days);
                h
            })
            .collect()
    }

    fn has_all(store: &Store, hashes: &[String]) -> Vec<bool> {
        hashes
            .iter()
            .map(|h| store.narinfo_path(h).unwrap().exists())
            .collect()
    }

    #[test]
    fn eviction_goes_least_recently_used_first_down_to_ninety_percent() {
        let now = SystemTime::now();
        let store = Store::open(tmp("lru")).unwrap();
        let h = unlisted(&store, now, &['a', 'b', 'c', 'd'], 10_000);
        let narinfo = store.narinfo_files().unwrap()[0].2;
        let total = 4 * (narinfo + 10_000);

        // Under the cap: nothing goes, and the pass reports the class.
        let lru = Lru::new(total);
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert!(r.evicted.is_empty() && r.orphans.is_empty());
        assert_eq!(lru.bytes.load(Ordering::Relaxed), total);
        assert_eq!(lru.paths.load(Ordering::Relaxed), 4);

        // Over it: two paths take 90% of 30000 down from four.
        let lru = Lru::new(30_000);
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert_eq!(
            r.evicted,
            [
                format!("{}.narinfo", h[0]),
                format!("nar/{}.nar.xz", h[0]),
                format!("{}.narinfo", h[1]),
                format!("nar/{}.nar.xz", h[1]),
            ]
        );
        assert_eq!(has_all(&store, &h), [false, false, true, true]);
        assert!(!store.has(&h[0]) && store.has(&h[2]));
        assert!(dangling(&store).is_empty());
        assert_eq!(lru.bytes.load(Ordering::Relaxed), 2 * (narinfo + 10_000));
        assert_eq!(lru.paths.load(Ordering::Relaxed), 2);
        assert_eq!(lru.evicted.load(Ordering::Relaxed), 2);
        assert_eq!(
            lru.evicted_bytes.load(Ordering::Relaxed),
            2 * (narinfo + 10_000)
        );
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn a_path_used_recently_is_not_evicted_and_that_survives_a_restart() {
        let now = SystemTime::now();
        let root = tmp("used");
        let h = unlisted(&Store::open(&root).unwrap(), now, &['a', 'b', 'c'], 3);

        // `a` is the least recently used, until a client reads it.
        let base = serve(app(Store::open(&root).unwrap(), Some(Lru::new(1))));
        assert_eq!(get(&format!("{base}/{}.narinfo", h[0])), 200);

        // A new process, as after a restart, sees the use on disk.
        let store = Store::open(&root).unwrap();
        let r = evict(&store, SystemTime::now(), &Lru::new(1), &|_| false).unwrap();
        assert_eq!(r.evicted.len(), 4, "evicted {:?}", r.evicted);
        assert_eq!(has_all(&store, &h), [true, false, false]);

        // Used longer ago than the recent window, it goes like the rest.
        let r = evict(&store, now + RECENT + DAY, &Lru::new(1), &|_| false).unwrap();
        assert_eq!(r.evicted.len(), 2);
        assert_eq!(has_all(&store, &h), [false, false, false]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reads_record_use_only_under_a_cap_and_at_most_once_a_minute() {
        let now = SystemTime::now();
        let root = tmp("touch");
        let h = unlisted(&Store::open(&root).unwrap(), now, &['a'], 3);
        let narinfo = Store::open(&root).unwrap().narinfo_path(&h[0]).unwrap();
        let mtime = || std::fs::metadata(&narinfo).unwrap().modified().unwrap();
        let old = mtime();

        // Without a cap a read changes nothing on disk.
        let off = serve(app(Store::open(&root).unwrap(), None));
        assert_eq!(get(&format!("{off}/{}.narinfo", h[0])), 200);
        assert_eq!(mtime(), old);

        // With one, a read of a file used a minute ago or more is recorded,
        // a read of one used since is not.
        let on = serve(app(Store::open(&root).unwrap(), Some(Lru::new(1))));
        assert_eq!(get(&format!("{on}/{}.narinfo", h[0])), 200);
        assert!(mtime() > now - crate::store::USE_RESOLUTION);
        let within = SystemTime::now() - crate::store::USE_RESOLUTION / 2;
        age(&narinfo, within);
        assert_eq!(get(&format!("{on}/{}.narinfo", h[0])), 200);
        assert!(mtime() < SystemTime::now() - crate::store::USE_RESOLUTION / 4);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn listed_paths_are_neither_evicted_nor_counted_until_they_leave() {
        let now = SystemTime::now();
        let store = Store::open(tmp("listed")).unwrap();
        // Listed, and used longer ago than anything else.
        let (hl, il, _) = object('l', "pkg-l");
        put_path(&store, &il, b"NAR", now - DAY * 100);
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{hl}-pkg-l")],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();
        let h = unlisted(&store, now, &['a', 'b'], 3);
        let unlisted_bytes: u64 = store
            .narinfo_files()
            .unwrap()
            .iter()
            .filter(|(hash, _, _)| *hash != hl)
            .map(|(_, _, size)| size + 3)
            .sum();

        let lru = Lru::new(1);
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert_eq!(r.evicted.len(), 4);
        assert_eq!(has_all(&store, &h), [false, false]);
        assert!(store.has(&hl));
        assert_eq!(lru.evicted_bytes.load(Ordering::Relaxed), unlisted_bytes);
        assert_eq!(lru.paths.load(Ordering::Relaxed), 0);

        // Its manifest dropped, the path is unlisted, with its old use.
        store.remove_manifest("znix", "main-1-x").unwrap();
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert_eq!(
            r.evicted,
            [format!("{hl}.narinfo"), format!("nar/{hl}.nar.xz")]
        );
        assert!(dangling(&store).is_empty());
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn a_shared_nar_goes_with_the_last_narinfo_naming_it() {
        let now = SystemTime::now();
        let store = Store::open(tmp("shared")).unwrap();
        let (ha, ia, na) = object('a', "pkg-a");
        let (hb, ib, _) = object('b', "pkg-b");
        let nar = format!("{ha}.nar.xz");
        // `URL` is outside the signature, so the two still verify.
        let ib = ib.replace(&format!("nar/{hb}.nar.xz"), &format!("nar/{nar}"));
        put_path(&store, &ia, &na, now - DAY * 2);
        put_path(&store, &ib, &na, now - DAY * 2);
        // `b` read just now, through its narinfo.
        age(&store.narinfo_path(&hb).unwrap(), now);

        let lru = Lru::new(1);
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert_eq!(r.evicted, [format!("{ha}.narinfo")]);
        assert!(store.nar_path(&nar).unwrap().exists());
        assert!(dangling(&store).is_empty());

        let r = evict(&store, now + RECENT, &lru, &|_| false).unwrap();
        assert_eq!(r.evicted, [format!("{hb}.narinfo"), format!("nar/{nar}")]);
        assert!(store.narinfo_files().unwrap().is_empty());
        assert!(store.nar_files().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn a_path_whose_nar_a_fetch_needs_stays_whole() {
        let now = SystemTime::now();
        let store = Store::open(tmp("busy")).unwrap();
        let h = unlisted(&store, now, &['a', 'b'], 3);
        let nar = format!("{}.nar.xz", h[0]);

        // `a` is older, but a fetch produces or reuses its NAR: neither its
        // narinfo nor its NAR goes, and `b` does instead.
        let lru = Lru::new(1);
        let r = evict(&store, now, &lru, &|file| file == nar).unwrap();
        assert_eq!(
            r.evicted,
            [format!("{}.narinfo", h[1]), format!("nar/{}.nar.xz", h[1])]
        );
        assert_eq!(has_all(&store, &h), [true, false]);
        assert!(store.nar_path(&nar).unwrap().exists());

        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert_eq!(
            r.evicted,
            [format!("{}.narinfo", h[0]), format!("nar/{nar}")]
        );
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn a_nar_no_narinfo_names_goes_past_grace_unless_a_fetch_needs_it() {
        let now = SystemTime::now();
        let store = Store::open(tmp("orphan")).unwrap();
        for (file, t) in [("old.nar.xz", now - DAY * 2), ("young.nar.xz", now)] {
            store.put_nar(file, &b"X"[..]).unwrap();
            age(&store.nar_path(file).unwrap(), t);
        }
        let lru = Lru::new(1);
        let r = evict(&store, now, &lru, &|file| file == "old.nar.xz").unwrap();
        assert!(r.orphans.is_empty());
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert_eq!(r.orphans, ["nar/old.nar.xz"]);
        assert!(store.nar_path("young.nar.xz").unwrap().exists());
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn no_narinfo_is_left_without_its_nar_when_a_writer_cuts_in() {
        let now = SystemTime::now();
        for writer in ["publish", "push", "read"] {
            let store = Store::open(tmp("cut-in")).unwrap();
            let (ha, ia, na) = object('a', "pkg-a");
            put_path(&store, &ia, &na, now - DAY * 2);
            let nar = format!("{ha}.nar.xz");
            // Another path with the same NAR, written after the pass listed
            // the store: by pull-through reusing the NAR, or by a push
            // that skipped its upload. Or a client reads `a` meanwhile.
            let (hb, ib, _) = object('b', "pkg-b");
            let ib = ib.replace(&format!("nar/{hb}.nar.xz"), &format!("nar/{nar}"));
            let info = NarInfo::parse(&ib).unwrap();
            let r = evict_with(&store, now, &Lru::new(1), &|_| false, || match writer {
                "publish" => {
                    let published = store.publish_pulled(&info, ib.as_bytes(), None).unwrap();
                    assert_eq!(published, crate::store::Published::Stored);
                }
                "push" => store.put_narinfo(&info, ib.as_bytes()).unwrap(),
                _ => {
                    let f = std::fs::File::open(store.narinfo_path(&ha).unwrap()).unwrap();
                    crate::store::mark_used(&f);
                }
            })
            .unwrap();
            assert!(r.evicted.is_empty(), "{writer}: evicted {:?}", r.evicted);
            assert!(store.nar_path(&nar).unwrap().exists(), "{writer}");
            assert!(dangling(&store).is_empty(), "{writer}");
            let _ = std::fs::remove_dir_all(&store.root);
        }
    }

    #[test]
    fn a_re_encoded_narinfo_keeps_its_nar_when_the_swap_cuts_into_a_pass() {
        use crate::reencode::{Reencoder, tests as re};
        let now = SystemTime::now();
        let zstd_of = |p: &re::Stored| zstd::encode_all(&p.nar[..], 19).unwrap();

        // `a` used five minutes ago, re-encoded after the pass listed the
        // store, to a zstd file the older `b` names. Evicting `b` would take
        // that file unless the re-encoder made it recent, which keeps `b` too.
        let store = Store::open(re::tmp()).unwrap();
        let a = re::put(&store, 'a', "xz", now - RECENT / 2);
        let (hb, ib, _) = object('b', "pkg-b");
        let ib = ib.replace(&format!("nar/{hb}.nar.xz"), &format!("nar/{}", a.zst));
        put_path(&store, &ib, &zstd_of(&a), now - DAY * 2);
        let r = Reencoder::default();
        let report = evict_with(&store, now, &Lru::new(1), &|_| false, || {
            r.path(&store, &a.hash, false);
        })
        .unwrap();
        assert!(report.evicted.is_empty(), "evicted {:?}", report.evicted);
        assert!(store.has(&hb));
        assert_eq!(store.url_of(&a.hash), Some(format!("nar/{}", a.zst)));
        assert!(dangling(&store).is_empty());
        let _ = std::fs::remove_dir_all(&store.root);

        // A listed path re-encoded after a sweep listed the store, to a zstd
        // file no narinfo named, past grace, which the sweep would remove.
        let store = Store::open(re::tmp()).unwrap();
        let a = re::put(&store, 'a', "xz", now - DAY * 30);
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{}-pkg-a", a.hash)],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();
        store.put_nar(&a.zst, &zstd_of(&a)[..]).unwrap();
        age(&store.nar_path(&a.zst).unwrap(), now - 2 * GRACE);
        let r = Reencoder::default();
        let report = sweep(&store, now, GRACE, false, || {
            r.path(&store, &a.hash, true);
        })
        .unwrap();
        assert!(report.deleted.is_empty(), "deleted {:?}", report.deleted);
        assert_eq!(store.url_of(&a.hash), Some(format!("nar/{}", a.zst)));
        assert!(dangling(&store).is_empty());
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn under_a_cap_the_sweep_leaves_unlisted_paths_to_eviction() {
        let now = SystemTime::now();
        let store = Store::open(tmp("sweep-lru")).unwrap();
        let (hl, il, nl) = object('l', "pkg-l");
        put_path(&store, &il, &nl, now - DAY * 2);
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{hl}-pkg-l")],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();
        let h = unlisted(&store, now, &['a'], 3);
        // A NAR no narinfo names, past grace, still goes.
        store.put_nar("orphan.nar.xz", &b"X"[..]).unwrap();
        age(&store.nar_path("orphan.nar.xz").unwrap(), now - DAY * 2);

        let r = box_sweep(&store, now, GRACE, true).unwrap();
        assert_eq!(r.deleted, ["nar/orphan.nar.xz"]);
        assert!(store.has(&h[0]) && store.has(&hl));
        // Without the cap the same store loses the unlisted path.
        let r = box_sweep(&store, now, GRACE, false).unwrap();
        let mut deleted = r.deleted.clone();
        deleted.sort();
        assert_eq!(
            deleted,
            [format!("{}.narinfo", h[0]), format!("nar/{}.nar.xz", h[0])]
        );
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn a_box_without_remote_or_manifests_evicts_in_process() {
        let now = SystemTime::now();
        let store = Store::open(tmp("in-process")).unwrap();
        let h = unlisted(&store, now, &['a', 'b', 'c'], 10_000);
        let box_ = app(store, Some(Lru::new(15_000)));
        let maintained = box_.clone();
        std::thread::spawn(move || maintain(&maintained, Duration::from_millis(10)));
        for _ in 0..500 {
            if box_.lru.as_ref().unwrap().evicted.load(Ordering::Relaxed) == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(has_all(&box_.store, &h), [false, false, true]);
        assert!(box_.lru.as_ref().unwrap().bytes.load(Ordering::Relaxed) <= 15_000);
        let _ = std::fs::remove_dir_all(&box_.store.root);
    }

    #[test]
    fn a_failing_pass_fails_no_request_and_metrics_report_the_class() {
        let now = SystemTime::now();
        let store = Store::open(tmp("failing")).unwrap();
        let h = unlisted(&store, now, &['a'], 3);
        // A manifest that cannot be read fails every pass.
        std::fs::create_dir_all(store.root.join("roots/znix/broken.json")).unwrap();
        assert!(evict(&store, now, &Lru::new(1), &|_| false).is_err());

        let box_ = app(store, Some(Lru::new(1)));
        let maintained = box_.clone();
        std::thread::spawn(move || maintain(&maintained, Duration::from_millis(10)));
        let base = serve(box_.clone());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(get(&format!("{base}/{}.narinfo", h[0])), 200);
        assert_eq!(get(&format!("{base}/nar/{}.nar.xz", h[0])), 200);

        // Readable again: a pass evicts nothing used just now, and the
        // metrics say what is left.
        std::fs::remove_dir(box_.store.root.join("roots/znix/broken.json")).unwrap();
        let lru = box_.lru.as_ref().unwrap();
        let r = evict(&box_.store, SystemTime::now(), lru, &|_| false).unwrap();
        assert!(r.evicted.is_empty());
        let size: u64 = box_.store.narinfo_files().unwrap()[0].2 + 3;
        let agent = ureq::Agent::new_with_defaults();
        let metrics = agent
            .get(format!("{base}/metrics"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap();
        for line in [
            "kasha_unlisted_max_bytes 1".to_string(),
            "# TYPE kasha_unlisted_bytes gauge".to_string(),
            format!("kasha_unlisted_bytes {size}"),
            "kasha_unlisted_paths 1".to_string(),
            "# TYPE kasha_unlisted_evictions_total counter".to_string(),
            "kasha_unlisted_evictions_total 0".to_string(),
            "kasha_unlisted_evicted_bytes_total 0".to_string(),
        ] {
            assert!(
                metrics.lines().any(|l| l == line),
                "missing {line:?} in:\n{metrics}"
            );
        }
        let _ = std::fs::remove_dir_all(&box_.store.root);
    }

    /// Make `dir` refuse new and removed entries; false when it does not,
    /// as for root, and the test has nothing to show.
    fn lock_dir(dir: &std::path::Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(probe);
            unlock_dir(dir);
            return false;
        }
        true
    }

    fn unlock_dir(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_nar_that_cannot_be_removed_stops_the_pass_and_fails_no_request() {
        let now = SystemTime::now();
        let store = Store::open(tmp("stuck")).unwrap();
        let h = unlisted(&store, now, &['a', 'b', 'c'], 3);
        let root = store.root.clone();
        let base = serve(app(Store::open(&root).unwrap(), Some(Lru::new(1))));
        if !lock_dir(&root.join("nar")) {
            return;
        }
        let lru = Lru::new(1);
        assert!(evict(&store, now, &lru, &|_| false).is_err());
        unlock_dir(&root.join("nar"));
        // One narinfo went before its NAR failed; the pass stopped there.
        assert_eq!(has_all(&store, &h), [false, true, true]);
        assert!(
            store
                .nar_path(&format!("{}.nar.xz", h[0]))
                .unwrap()
                .exists()
        );
        assert!(dangling(&store).is_empty());
        assert_eq!(lru.evicted.load(Ordering::Relaxed), 1);
        for key in [format!("{}.narinfo", h[1]), format!("nar/{}.nar.xz", h[1])] {
            assert_eq!(get(&format!("{base}/{key}")), 200);
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_sweep_that_cannot_remove_a_nar_leaves_no_narinfo_without_one() {
        let now = SystemTime::now();
        let store = Store::open(tmp("sweep-stuck")).unwrap();
        let (hl, il, nl) = object('l', "pkg-l");
        put_path(&store, &il, &nl, now);
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{hl}-pkg-l")],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();
        let h = unlisted(&store, now, &['a', 'b'], 3);
        if !lock_dir(&store.root.join("nar")) {
            return;
        }
        let r = box_sweep(&store, now, GRACE, false);
        unlock_dir(&store.root.join("nar"));
        assert!(r.is_err());
        assert_eq!(has_all(&store, &h), [false, false]);
        assert!(dangling(&store).is_empty());
        // Once it can, the next sweep takes the NARs left behind.
        let r = box_sweep(&store, now, GRACE, false).unwrap();
        assert_eq!(r.deleted.len(), 2, "deleted {:?}", r.deleted);
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn mirror_down_leaves_a_gap_when_eviction_takes_the_nar_it_saw() {
        let now = SystemTime::now();
        let store = Store::open(tmp("mirror-cut")).unwrap();
        let h = unlisted(&store, now, &['a'], 3);
        let nar = format!("{}.nar.xz", h[0]);
        // Mirror-down sees the NAR stored and skips its download ...
        assert!(store.nar_path(&nar).unwrap().is_file());
        // ... an eviction pass removes the path ...
        evict(&store, now, &Lru::new(1), &|_| false).unwrap();
        // ... and the narinfo of another path naming that NAR is refused.
        let (hb, ib, _) = object('b', "pkg-b");
        let ib = ib.replace(&format!("nar/{hb}.nar.xz"), &format!("nar/{nar}"));
        let info = NarInfo::parse(&ib).unwrap();
        assert!(
            store
                .put_narinfo_of_stored_nar(&info, ib.as_bytes())
                .is_err()
        );
        assert!(!store.has(&hb));
        assert!(store.narinfo_files().unwrap().is_empty());
        // A push may send its narinfo before the NAR, so it is taken.
        store.put_narinfo(&info, ib.as_bytes()).unwrap();
        assert!(store.has(&hb));
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn a_use_far_in_the_future_counts_as_old() {
        let now = SystemTime::now();
        let store = Store::open(tmp("future")).unwrap();
        let h = unlisted(&store, now, &['a', 'b'], 3);
        // `b` was used yesterday; `a` claims next week.
        let (_, ia, na) = object('a', "pkg-a");
        put_path(&store, &ia, &na, now + DAY * 7);
        let lru = Lru::new(1);
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert_eq!(r.evicted.len(), 4, "evicted {:?}", r.evicted);
        assert_eq!(has_all(&store, &h), [false, false]);

        // A read rewrites a time in the future as now.
        let (hc, ic, nc) = object('c', "pkg-c");
        put_path(&store, &ic, &nc, now + DAY * 7);
        let narinfo = store.narinfo_path(&hc).unwrap();
        crate::store::mark_used(&std::fs::File::open(&narinfo).unwrap());
        let mtime = std::fs::metadata(&narinfo).unwrap().modified().unwrap();
        assert!(mtime < now + DAY);
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn head_and_nar_reads_count_as_use() {
        let now = SystemTime::now();
        let root = tmp("head");
        let h = unlisted(&Store::open(&root).unwrap(), now, &['a', 'b', 'c'], 3);
        let base = serve(app(Store::open(&root).unwrap(), Some(Lru::new(1))));
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let head = agent
            .head(format!("{base}/{}.narinfo", h[0]))
            .call()
            .unwrap();
        assert_eq!(head.status().as_u16(), 200);
        assert_eq!(get(&format!("{base}/nar/{}.nar.xz", h[1])), 200);

        let store = Store::open(&root).unwrap();
        evict(&store, SystemTime::now(), &Lru::new(1), &|_| false).unwrap();
        assert_eq!(has_all(&store, &h), [true, true, false]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_nar_a_listed_narinfo_also_names_is_neither_counted_nor_evicted() {
        let now = SystemTime::now();
        let store = Store::open(tmp("half-listed")).unwrap();
        let (hl, il, nl) = object('l', "pkg-l");
        let (hu, iu, _) = object('u', "pkg-u");
        let nar = format!("{hl}.nar.xz");
        let iu = iu.replace(&format!("nar/{hu}.nar.xz"), &format!("nar/{nar}"));
        put_path(&store, &il, &vec![b'x'; 10_000], now - DAY * 2);
        put_path(&store, &iu, &nl, now - DAY * 2);
        let mb = manifest_at(
            "main-1-x",
            "main",
            &[format!("/nix/store/{hl}-pkg-l")],
            &ts(now, 0),
        );
        store
            .put_manifest(&Manifest::parse(&mb).unwrap(), &mb)
            .unwrap();
        let unlisted_narinfo = std::fs::metadata(store.narinfo_path(&hu).unwrap())
            .unwrap()
            .len();

        // Under a cap the unlisted narinfo alone fits, nothing goes.
        let lru = Lru::new(unlisted_narinfo);
        let r = evict(&store, now, &lru, &|_| false).unwrap();
        assert!(r.evicted.is_empty());
        assert_eq!(lru.bytes.load(Ordering::Relaxed), unlisted_narinfo);

        // Over any cap, the narinfo goes and the NAR stays for `l`.
        let r = evict(&store, now, &Lru::new(1), &|_| false).unwrap();
        assert_eq!(r.evicted, [format!("{hu}.narinfo")]);
        assert!(store.has(&hl) && store.nar_path(&nar).unwrap().exists());
        assert!(dangling(&store).is_empty());
        let _ = std::fs::remove_dir_all(&store.root);
    }

    #[test]
    fn passes_wait_for_bytes_or_undone_work() {
        let max = 1000;
        let min = Duration::from_secs(60);
        // Early: received bytes could take the class over the cap.
        assert!(pass_due(min, 101, false, 900, max));
        assert!(!pass_due(min, 100, false, 900, max));
        // Ended over the cap: early only after a tenth of it more.
        assert!(!pass_due(min, 50, true, 1200, max));
        assert!(pass_due(min, 101, true, 1200, max));
        // Timed: only with something received or left undone.
        assert!(!pass_due(PASS_EVERY, 0, false, 900, max));
        assert!(pass_due(PASS_EVERY, 1, false, 900, max));
        assert!(pass_due(PASS_EVERY, 0, true, 900, max));
        // And hourly whatever happened.
        assert!(pass_due(CLEAN_EVERY, 0, false, 0, max));
    }
}
