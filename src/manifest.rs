//! Manifest v3: one generation = full build-closure store-path list plus
//! explicit grouping fields. Replaces roots-only v2 (`{outPath, drvPath}`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::time::SystemTime;

use crate::narinfo::STORE_DIR;
use crate::remote::Remote;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub flake: String,
    #[serde(rename = "gen")]
    pub gen_id: String,
    pub branch: String,
    pub attr: String,
    /// ISO-8601 UTC.
    pub timestamp: String,
    /// Full build closure, absolute store paths.
    pub closure: Vec<String>,
}

impl Manifest {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let m: Manifest = serde_json::from_slice(bytes).context("manifest JSON")?;
        m.validate()?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 3 {
            bail!("manifest version {} (want 3)", self.version);
        }
        for f in [
            ("flake", &self.flake),
            ("gen", &self.gen_id),
            ("branch", &self.branch),
            ("attr", &self.attr),
        ] {
            if f.1.is_empty() {
                bail!("manifest missing {}", f.0);
            }
        }
        if self.closure.is_empty() {
            bail!("manifest has empty closure");
        }
        for p in &self.closure {
            if !p.starts_with(STORE_DIR) {
                bail!("closure path outside {STORE_DIR}: {p}");
            }
        }
        self.time()?;
        Ok(())
    }

    pub fn time(&self) -> Result<SystemTime> {
        crate::timestamp::parse_rfc3339(&self.timestamp)
            .with_context(|| format!("manifest timestamp {:?}", self.timestamp))
    }
}

/// Key of the latest alias of a (flake, branch, attr) group: a copy of its
/// newest manifest at a name readers can know in advance, since an HTTP
/// cache cannot be listed. It lives outside `roots/` so retention and the
/// remote sweep never read it as a generation.
///
/// The key is `latest/<flake>/-/<branch>/<attr>.json`. Flake and branch may
/// both hold slashes, so the first segment that is a lone `-` ends the flake;
/// a flake segment of dashes only is written with one dash more, so none
/// reads as that end. `latest_group` reverses it.
///
/// `None` for a group that gets no alias: see `alias_group_ok`.
pub fn latest_key(flake: &str, branch: &str, attr: &str) -> Option<String> {
    if !alias_group_ok(flake, branch, attr) {
        return None;
    }
    let flake: Vec<String> = flake
        .split('/')
        .map(|s| {
            if all_dashes(s) {
                format!("{s}-")
            } else {
                s.into()
            }
        })
        .collect();
    Some(format!("latest/{}/-/{branch}/{attr}.json", flake.join("/")))
}

/// The (flake, branch, attr) group of a `latest_key`, given without its
/// `latest/` prefix; `None` for a key `latest_key` gives no group.
pub fn latest_group(rest: &str) -> Option<(String, String, String)> {
    let segments: Vec<&str> = rest.split('/').collect();
    let end = segments.iter().position(|s| *s == "-")?;
    let (attr, branch) = segments[end + 1..].split_last()?;
    let flake: Vec<&str> = segments[..end]
        .iter()
        .map(|s| if all_dashes(s) { &s[1..] } else { s })
        .collect();
    let (flake, branch) = (flake.join("/"), branch.join("/"));
    let attr = attr.strip_suffix(".json")?.to_string();
    alias_group_ok(&flake, &branch, &attr).then_some((flake, branch, attr))
}

fn all_dashes(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b'-')
}

/// Whether a group's alias key names that group alone. The attr may hold no
/// slash, so it is the key's last segment. No segment may be empty, `.` or
/// `..`, which URL and object-key normalization (rusty-s3 included) would
/// fold into another key.
pub fn alias_group_ok(flake: &str, branch: &str, attr: &str) -> bool {
    let plain = |s: &str| !s.is_empty() && s != "." && s != "..";
    plain(attr)
        && !attr.contains('/')
        && flake.split('/').all(plain)
        && branch.split('/').all(plain)
}

/// Where a generation stands within its group, newest greatest: timestamp,
/// then gen id, since `kasha emit` stamps whole seconds. Retention breaks
/// ties the same way, so it never drops the generation an alias names.
pub fn rank(time: SystemTime, gen_id: &str) -> (SystemTime, &str) {
    (time, gen_id)
}

/// Point the group's latest alias at `m` (its bytes `raw`), unless the alias
/// already holds a newer generation: CI runs can finish out of order.
///
/// A writer needs list permission on the bucket (`s3:ListBucket`,
/// `storage.objects.list`): without it, S3 and GCS answer 403 instead of 404
/// for an alias that does not exist yet, and the publish fails.
// shortcut: read-then-write, so concurrent writers can leave an older
// generation in the alias until a generation newer than every racer is
// published. Upgrade to a conditional PUT (If-Match) if that ever matters.
pub fn publish_latest(remote: &dyn Remote, m: &Manifest, raw: &[u8]) -> Result<()> {
    let Some(key) = latest_key(&m.flake, &m.branch, &m.attr) else {
        // Debug, not warn: such a group never gets an alias, so a warning
        // would repeat on every emit while nothing is wrong with the emit.
        tracing::debug!(
            flake = m.flake,
            attr = m.attr,
            branch = m.branch,
            "no latest alias: group has a slash in attr, or an empty or dot segment"
        );
        return Ok(());
    };
    let current = remote
        .get(&key)
        .with_context(|| format!("reading {key} (a 403 here usually means no list permission)"))?
        .and_then(|b| Manifest::parse(&b).ok());
    // A key the old `latest/<flake>/<branch>/<attr>.json` form wrote can
    // name another group in this one, so only the same group's generation
    // counts as newer.
    if let Some(cur) = current
        && (&cur.flake, &cur.branch, &cur.attr) == (&m.flake, &m.branch, &m.attr)
        && rank(cur.time()?, &cur.gen_id) > rank(m.time()?, &m.gen_id)
    {
        return Ok(());
    }
    remote.put_no_store(&key, raw)
}

/// Bytes read to get a manifest's `Head`: enough for every field but
/// `closure` with room to spare.
pub const HEAD_BYTES: usize = 1024;

/// A manifest's fields minus `closure`, which is nearly all of its bytes.
#[derive(Debug, Deserialize)]
pub struct Head {
    pub version: u32,
    pub flake: String,
    #[serde(rename = "gen")]
    pub gen_id: String,
    pub branch: String,
    pub attr: String,
    pub timestamp: String,
}

impl Head {
    /// Parse from the first bytes of a manifest. `kasha emit` serializes
    /// `closure` last, so a prefix reaching it holds every other field; a
    /// whole object parses in any field order. None when the prefix is not
    /// enough or the fields fail validation; the caller can then retry with
    /// the whole object.
    pub fn from_prefix(bytes: &[u8]) -> Option<Self> {
        const CUT: &[u8] = b",\"closure\"";
        let cut = bytes
            .windows(CUT.len())
            .position(|w| w == CUT)
            .and_then(|i| serde_json::from_slice(&[&bytes[..i], b"}"].concat()).ok());
        cut.or_else(|| serde_json::from_slice::<Head>(bytes).ok())?
            .valid()
    }

    fn valid(self) -> Option<Self> {
        let filled = [&self.flake, &self.gen_id, &self.branch, &self.attr]
            .iter()
            .all(|f| !f.is_empty());
        (self.version == 3 && filled && self.time().is_ok()).then_some(self)
    }

    pub fn time(&self) -> Result<SystemTime> {
        crate::timestamp::parse_rfc3339(&self.timestamp)
            .with_context(|| format!("manifest timestamp {:?}", self.timestamp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Manifest {
        Manifest {
            version: 3,
            flake: "znix".into(),
            gen_id: "main-8a741bd-checks.x86_64-linux.foo".into(),
            branch: "main".into(),
            attr: "checks.x86_64-linux.foo".into(),
            timestamp: "2026-08-20T10:00:00Z".into(),
            closure: vec!["/nix/store/v4f0jj9sz97ckskvacf40llz4nfr19jf-hello-2.12.3".into()],
        }
    }

    #[test]
    fn valid_roundtrip() {
        let m = base();
        let bytes = serde_json::to_vec(&m).unwrap();
        let back = Manifest::parse(&bytes).unwrap();
        assert_eq!(back.gen_id, m.gen_id);
        assert_eq!(back.time().unwrap(), m.time().unwrap());
    }

    #[test]
    fn head_from_prefix() {
        let bytes = serde_json::to_vec(&base()).unwrap();
        let cut = bytes.windows(9).position(|w| w == b"\"closure\"").unwrap() + 15;
        let head = Head::from_prefix(&bytes[..cut]).unwrap();
        assert_eq!(
            (head.branch.as_str(), head.attr.as_str()),
            ("main", base().attr.as_str())
        );
        // Prefix ends before `closure`: not enough to tell, caller retries whole.
        assert!(Head::from_prefix(&bytes[..40]).is_none());
        assert!(Head::from_prefix(&bytes).is_some());
        let mut v2 = base();
        v2.version = 2;
        assert!(Head::from_prefix(&serde_json::to_vec(&v2).unwrap()).is_none());
    }

    #[test]
    fn latest_alias_only_moves_forward() {
        let remote = crate::remote::fake::FakeRemote::default();
        let at = |ts: &str, gen_id: &str| {
            let mut m = base();
            m.gen_id = gen_id.into();
            m.timestamp = ts.into();
            (serde_json::to_vec(&m).unwrap(), m)
        };
        let key = "latest/znix/-/main/checks.x86_64-linux.foo.json";
        let (new, m_new) = at("2026-08-21T10:00:00Z", "main-2");
        publish_latest(&remote, &m_new, &new).unwrap();
        assert_eq!(remote.get(key).unwrap().unwrap(), new);

        // Same second: the greater gen id wins, as in retention.
        let (tie, m_tie) = at("2026-08-21T10:00:00Z", "main-1");
        publish_latest(&remote, &m_tie, &tie).unwrap();
        assert_eq!(remote.get(key).unwrap().unwrap(), new);

        let (old, m_old) = at("2026-08-20T10:00:00Z", "main-0");
        publish_latest(&remote, &m_old, &old).unwrap();
        assert_eq!(remote.get(key).unwrap().unwrap(), new);

        // A garbled alias is replaced, not trusted.
        remote.insert(key, b"{}");
        publish_latest(&remote, &m_old, &old).unwrap();
        assert_eq!(remote.get(key).unwrap().unwrap(), old);

        // So is a newer one of another group, as an old-form key can hold.
        let mut other = m_new.clone();
        other.flake = "znix/x".into();
        remote.insert(key, &serde_json::to_vec(&other).unwrap());
        publish_latest(&remote, &m_old, &old).unwrap();
        assert_eq!(remote.get(key).unwrap().unwrap(), old);

        // (feature/foo, host) and (feature, foo/host) would share a key.
        let mut slashed = base();
        slashed.branch = "feature".into();
        slashed.attr = "foo/host".into();
        publish_latest(&remote, &slashed, &serde_json::to_vec(&slashed).unwrap()).unwrap();
        assert!(
            !remote
                .keys()
                .iter()
                .any(|k| k.starts_with("latest/znix/-/feature"))
        );
        // Normalization would fold these into other groups' keys.
        for branch in ["a/./b", "a/../b", "a//b", "..", "a/"] {
            assert_eq!(latest_key("znix", branch, "host"), None, "{branch}");
        }
        assert_eq!(latest_key("a/../b", "main", "host"), None);
        assert_eq!(latest_key("znix", "main", "."), None);
    }

    #[test]
    fn latest_key_round_trips_slashes_and_dashes() {
        for (flake, branch, attr, key) in [
            (
                "znix",
                "feature/foo",
                "host",
                "latest/znix/-/feature/foo/host.json",
            ),
            (
                "github.com/zebradil/znix",
                "main",
                "checks.x86_64-linux.lenovo-build",
                "latest/github.com/zebradil/znix/-/main/checks.x86_64-linux.lenovo-build.json",
            ),
            (
                "example.com/-/a",
                "-/b",
                "c",
                "latest/example.com/--/a/-/-/b/c.json",
            ),
            ("--/a", "main", "c", "latest/---/a/-/main/c.json"),
        ] {
            assert_eq!(latest_key(flake, branch, attr).as_deref(), Some(key));
            let rest = key.strip_prefix("latest/").unwrap();
            assert_eq!(
                latest_group(rest),
                Some((flake.into(), branch.into(), attr.into())),
                "{key}"
            );
        }
        for rest in [
            "znix/main/host.json",
            "znix/-/host.json",
            "-/main/host.json",
            "znix/-/main/host",
        ] {
            assert_eq!(latest_group(rest), None, "{rest}");
        }
    }

    #[test]
    fn rejects_v2_and_bad_fields() {
        let mut v2 = base();
        v2.version = 2;
        assert!(v2.validate().is_err());

        let mut empty = base();
        empty.closure.clear();
        assert!(empty.validate().is_err());

        let mut escape = base();
        escape.closure = vec!["/etc/passwd".into()];
        assert!(escape.validate().is_err());

        let mut nobranch = base();
        nobranch.branch = String::new();
        assert!(nobranch.validate().is_err());

        // v2 wire shape (roots, no closure/branch/attr) must not parse.
        assert!(Manifest::parse(
            br#"{"version":2,"flake":"znix","gen":"g","timestamp":"2026-01-01T00:00:00Z","roots":[{"outPath":"/nix/store/x","drvPath":"/nix/store/y.drv"}]}"#
        )
        .is_err());
    }
}
