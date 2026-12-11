//! The sweep lease (ADR-0019): how a writer learns that a remote sweep may
//! have deleted paths its new manifest roots.
//!
//! The grace window protects objects a writer has just uploaded, but `kasha
//! upload` skips paths the bucket already holds. Such a path is old, so a
//! sweep that listed the bucket and read the manifests before the writer's
//! manifest landed deletes it, and the manifest roots a path that is gone. A
//! real sweep writes the lease before it lists and marks it finished after
//! its deletes; `kasha emit` and box mirror-up read it after publishing, wait
//! out a running sweep, and check their closure when a sweep overlapped.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, SystemTime};

use crate::narinfo::store_hash_of;
use crate::remote::{Remote, fan_out};
use crate::timestamp::{format_rfc3339_seconds, parse_rfc3339};

/// Outside `roots/`, `nar/` and the narinfos, so no sweep deletes it.
pub const KEY: &str = "gc/sweep.json";
/// A lease never marked finished (its sweep was killed) stops counting as a
/// running sweep after this; sweeps take minutes.
pub const STALE: Duration = Duration::from_secs(30 * 60);
/// How long before publishing its manifest a writer may have found a path
/// present and skipped it: `kasha upload` and then `kasha emit`.
pub const WINDOW: Duration = Duration::from_secs(60 * 60);
/// Clock difference tolerated between the sweep's host and the writer's.
const SKEW: Duration = Duration::from_secs(5 * 60);
const POLL: Duration = Duration::from_secs(10);

#[derive(Debug, Serialize, Deserialize)]
pub struct Lease {
    pub started: String,
    pub finished: Option<String>,
}

pub fn begin(remote: &dyn Remote, now: SystemTime) -> Result<Lease> {
    let lease = Lease {
        started: format_rfc3339_seconds(now),
        finished: None,
    };
    remote
        .put_no_store(KEY, &serde_json::to_vec(&lease)?)
        .context("writing the sweep lease")?;
    Ok(lease)
}

pub fn finish(remote: &dyn Remote, lease: &mut Lease, now: SystemTime) -> Result<()> {
    lease.finished = Some(format_rfc3339_seconds(now));
    remote
        .put_no_store(KEY, &serde_json::to_vec(&lease)?)
        .context("marking the sweep lease finished")
}

/// After a manifest was published at `published`: waits while a sweep runs,
/// then returns the closure paths whose narinfo the remote lacks, or `None`
/// when no sweep can have deleted any of them (nothing checked).
pub fn settle(
    remote: &dyn Remote,
    closure: &[String],
    published: SystemTime,
    now: &dyn Fn() -> SystemTime,
    sleep: &dyn Fn(Duration),
) -> Result<Option<Vec<String>>> {
    let mut waited = false;
    let (started, finished) = loop {
        let Some(raw) = remote.get(KEY).context("reading the sweep lease")? else {
            return Ok(None);
        };
        let lease: Lease = serde_json::from_slice(&raw).context("parsing the sweep lease")?;
        let started = parse_rfc3339(&lease.started)?;
        match lease.finished.as_deref().map(parse_rfc3339).transpose()? {
            Some(finished) => break (started, finished),
            None if now().duration_since(started).unwrap_or_default() < STALE => {
                if !waited {
                    tracing::info!(
                        started = lease.started,
                        "a sweep is running; waiting for it"
                    );
                    waited = true;
                }
                sleep(POLL);
            }
            // Killed mid-sweep: its deletes, if any, were done by `started + STALE`.
            None => break (started, started + STALE),
        }
    };
    // A sweep that listed after the manifest landed marked its closure; one
    // that finished before any upload of this writer could have skipped a
    // path deleted nothing the manifest roots.
    if started > published + SKEW || finished + WINDOW + SKEW < published {
        return Ok(None);
    }
    let missing = fan_out(
        closure,
        1000,
        "checking the closure after a sweep",
        |path| {
            let key = format!("{}.narinfo", store_hash_of(path));
            Ok((!remote.exists(&key)?).then(|| path.clone()))
        },
    )?;
    let mut missing: Vec<String> = missing.into_iter().flatten().collect();
    missing.sort();
    Ok(Some(missing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::fake::FakeRemote;
    use std::cell::Cell;

    const P: &str = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-p";
    const Q: &str = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-q";

    fn lease(started: SystemTime, finished: Option<SystemTime>) -> Vec<u8> {
        serde_json::to_vec(&Lease {
            started: format_rfc3339_seconds(started),
            finished: finished.map(format_rfc3339_seconds),
        })
        .unwrap()
    }

    fn remote_with_q() -> FakeRemote {
        let remote = FakeRemote::default();
        remote.insert("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.narinfo", b"q");
        remote
    }

    fn closure() -> Vec<String> {
        vec![P.into(), Q.into()]
    }

    fn never_sleeps(_: Duration) {
        panic!("slept without a running sweep");
    }

    #[test]
    fn without_a_lease_nothing_is_checked() {
        let remote = remote_with_q();
        let now = SystemTime::now();
        let got = settle(&remote, &closure(), now, &|| now, &never_sleeps).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn a_sweep_finished_long_before_the_manifest_is_ignored() {
        let remote = remote_with_q();
        let now = SystemTime::now();
        let t = now - Duration::from_secs(3 * 3600);
        remote.insert(KEY, &lease(t, Some(t + Duration::from_secs(60))));
        let got = settle(&remote, &closure(), now, &|| now, &never_sleeps).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn a_sweep_started_after_the_manifest_saw_it() {
        let remote = remote_with_q();
        let now = SystemTime::now();
        let published = now - Duration::from_secs(3600);
        remote.insert(KEY, &lease(now - Duration::from_secs(60), Some(now)));
        let got = settle(&remote, &closure(), published, &|| now, &never_sleeps).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn a_recent_sweep_reports_the_paths_it_deleted() {
        let remote = remote_with_q();
        let now = SystemTime::now();
        let t = now - Duration::from_secs(120);
        remote.insert(KEY, &lease(t, Some(t + Duration::from_secs(60))));
        let got = settle(&remote, &closure(), now, &|| now, &never_sleeps).unwrap();
        assert_eq!(got, Some(vec![P.to_string()]));
    }

    #[test]
    fn a_running_sweep_is_waited_out_before_the_check() {
        let remote = remote_with_q();
        let now = SystemTime::now();
        remote.insert(KEY, &lease(now - Duration::from_secs(30), None));
        let slept = Cell::new(0);
        let sleep = |_: Duration| {
            slept.set(slept.get() + 1);
            // The sweep finishes, having deleted Q, while the writer waits.
            remote
                .objects
                .lock()
                .unwrap()
                .remove("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.narinfo");
            remote.insert(KEY, &lease(now - Duration::from_secs(30), Some(now)));
        };
        let got = settle(&remote, &closure(), now, &|| now, &sleep).unwrap();
        assert_eq!(slept.get(), 1);
        assert_eq!(got, Some(vec![P.to_string(), Q.to_string()]));
    }

    #[test]
    fn a_lease_never_finished_goes_stale() {
        let remote = remote_with_q();
        let now = SystemTime::now();
        remote.insert(KEY, &lease(now - STALE - Duration::from_secs(60), None));
        let got = settle(&remote, &closure(), now, &|| now, &never_sleeps).unwrap();
        assert_eq!(got, Some(vec![P.to_string()]));
    }

    #[test]
    fn a_stale_lease_older_than_the_window_is_ignored() {
        let remote = remote_with_q();
        let now = SystemTime::now();
        remote.insert(
            KEY,
            &lease(now - STALE - WINDOW - SKEW - Duration::from_secs(60), None),
        );
        let got = settle(&remote, &closure(), now, &|| now, &never_sleeps).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn begin_and_finish_write_the_lease() {
        let remote = FakeRemote::default();
        let now = SystemTime::now();
        let mut l = begin(&remote, now).unwrap();
        let read: Lease = serde_json::from_slice(&remote.get(KEY).unwrap().unwrap()).unwrap();
        assert_eq!(read.finished, None);
        finish(&remote, &mut l, now).unwrap();
        let read: Lease = serde_json::from_slice(&remote.get(KEY).unwrap().unwrap()).unwrap();
        assert_eq!(read.finished, Some(format_rfc3339_seconds(now)));
    }
}
