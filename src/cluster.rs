//! Boxes on one network as a cluster: each store path has owners among the
//! members, computed the same way by every member (ADR-0021).

use anyhow::{Result, bail, ensure};
use sha2::{Digest, Sha256};

pub struct Cluster {
    /// Canonical member URLs, as configured.
    members: Vec<String>,
    /// This box's index in `members`.
    me: usize,
    /// R: owners per path.
    owners: usize,
}

/// A member URL with scheme and host lowercased and default port and
/// trailing slash dropped, so every member hashes the same string for it.
pub fn canonical(url: &str) -> Result<String> {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        bail!("member URL {url} has no scheme");
    };
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => ":80",
        "https" => ":443",
        _ => bail!("member URL {url} is not http or https"),
    };
    // Peer URLs are `<member>/<key>`: a query or fragment would swallow the key.
    ensure!(
        !rest.contains(['?', '#']),
        "member URL {url} has a query or fragment"
    );
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let mut host = authority.to_ascii_lowercase();
    if host.ends_with(default_port) {
        host.truncate(host.len() - default_port.len());
    }
    ensure!(
        !host.is_empty() && !host.starts_with(':'),
        "member URL {url} has no host"
    );
    Ok(format!("{scheme}://{host}{}", path.trim_end_matches('/')))
}

impl Cluster {
    /// `members` as configured on every member, `me` this box's own entry.
    pub fn new(members: &[String], me: &str, owners: usize) -> Result<Self> {
        let members: Vec<String> = members
            .iter()
            .map(|m| canonical(m))
            .collect::<Result<_>>()?;
        for (i, m) in members.iter().enumerate() {
            ensure!(
                !members[..i].contains(m),
                "cluster member {m} is listed twice"
            );
        }
        let me_canonical = canonical(me)?;
        let Some(me) = members.iter().position(|m| *m == me_canonical) else {
            bail!("this box ({me_canonical}) is not in the cluster's member list");
        };
        ensure!(
            (1..=members.len()).contains(&owners),
            "cluster owners per path must be between 1 and the {} members, not {owners}",
            members.len()
        );
        Ok(Cluster {
            members,
            me,
            owners,
        })
    }

    pub fn members(&self) -> &[String] {
        &self.members
    }

    pub fn me(&self) -> usize {
        self.me
    }

    /// Every member ranked for the store path hash, by SHA-256 of
    /// `<member URL>/<hash>`, highest first. Fixed by ADR-0021: another
    /// hash would reassign every path on upgrade.
    fn ranked(&self, hash: &str) -> Vec<usize> {
        let mut scored: Vec<([u8; 32], usize)> = self
            .members
            .iter()
            .enumerate()
            .map(|(i, m)| {
                let score = Sha256::new()
                    .chain_update(m)
                    .chain_update(b"/")
                    .chain_update(hash)
                    .finalize();
                (score.into(), i)
            })
            .collect();
        scored.sort_by(|a, b| b.cmp(a));
        scored.into_iter().map(|(_, i)| i).collect()
    }

    /// The path's owners, owner 1 first.
    pub fn owners(&self, hash: &str) -> Vec<usize> {
        let mut ranked = self.ranked(hash);
        ranked.truncate(self.owners);
        ranked
    }

    /// Whether this box owns the path, at any rank.
    pub fn owns(&self, hash: &str) -> bool {
        self.owners(hash).contains(&self.me)
    }

    /// The owners this box asks for the path before the remote and upstream
    /// caches, in order: those ranked ahead of it, or all of them when it
    /// owns no rank.
    pub fn ahead(&self, hash: &str) -> Vec<usize> {
        let mut owners = self.owners(hash);
        if let Some(rank) = owners.iter().position(|&i| i == self.me) {
            owners.truncate(rank);
        }
        owners
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("http://box-{i}:5000")).collect()
    }

    fn hash(i: usize) -> String {
        format!("{i:0>32}")
    }

    #[test]
    fn urls_are_canonicalized() {
        for (given, want) in [
            ("HTTP://Box-1:80/", "http://box-1"),
            ("https://box-1:443", "https://box-1"),
            ("http://box-1:443/", "http://box-1:443"),
            ("http://box-1:5000/kasha/", "http://box-1:5000/kasha"),
            ("http://[::1]:80", "http://[::1]"),
        ] {
            assert_eq!(canonical(given).unwrap(), want, "{given}");
        }
        assert!(canonical("box-1:5000").is_err());
        assert!(canonical("ftp://box-1").is_err());
        assert!(canonical("http:///x").is_err());
        assert!(canonical("http://:80").is_err());
        assert!(canonical("https://:443/").is_err());
        assert!(canonical("http://:5000").is_err());
        assert!(canonical("http://box-1?x=1").is_err());
        assert!(canonical("http://box-1/kasha#top").is_err());
    }

    #[test]
    fn the_list_is_checked() {
        let m = urls(3);
        assert!(
            Cluster::new(&m, "http://box-3:5000", 2).is_err(),
            "self missing"
        );
        let mut twice = m.clone();
        twice.push("HTTP://box-0:5000/".into());
        assert!(
            Cluster::new(&twice, "http://box-1:5000", 2).is_err(),
            "repeat"
        );
        assert!(Cluster::new(&m, "http://box-1:5000", 4).is_err());
        assert!(Cluster::new(&m, "http://box-1:5000", 0).is_err());
        let c = Cluster::new(&m, "http://BOX-1:5000/", 3).unwrap();
        assert_eq!(c.me(), 1);
    }

    /// Pins the hash: a change here reassigns every path of a running
    /// cluster on upgrade.
    #[test]
    fn owners_are_fixed_by_the_hash() {
        let c = Cluster::new(&urls(4), "http://box-0:5000", 2).unwrap();
        let got: Vec<Vec<usize>> = (0..6).map(|i| c.owners(&hash(i))).collect();
        assert_eq!(got, PINNED);
    }

    // Checked against `shasum -a 256` of `http://box-<i>:5000/<hash>`.
    const PINNED: [[usize; 2]; 6] = [[1, 3], [2, 3], [2, 3], [2, 3], [2, 1], [2, 3]];

    #[test]
    fn every_member_computes_the_same_owners_and_asks_a_chain() {
        let m = urls(5);
        let boxes: Vec<Cluster> = m
            .iter()
            .map(|me| Cluster::new(&m, me, 2).unwrap())
            .collect();
        for i in 0..200 {
            let h = hash(i);
            let owners = boxes[0].owners(&h);
            assert_eq!(owners.len(), 2);
            assert_ne!(owners[0], owners[1]);
            for (b, c) in boxes.iter().enumerate() {
                assert_eq!(c.owners(&h), owners);
                assert_eq!(c.owns(&h), owners.contains(&b));
                let want = match owners.iter().position(|&o| o == b) {
                    Some(rank) => owners[..rank].to_vec(),
                    None => owners.clone(),
                };
                assert_eq!(c.ahead(&h), want);
            }
        }
    }

    #[test]
    fn adding_a_member_moves_about_r_over_n_of_the_paths() {
        let (r, paths) = (2, 2000);
        let before = Cluster::new(&urls(4), "http://box-0:5000", r).unwrap();
        let after = Cluster::new(&urls(5), "http://box-0:5000", r).unwrap();
        let mut moved = 0;
        for i in 0..paths {
            let (old, new) = (before.owners(&hash(i)), after.owners(&hash(i)));
            // Owners present before keep their relative order.
            let kept: Vec<usize> = new.iter().copied().filter(|o| *o != 4).collect();
            assert!(old.starts_with(&kept));
            if new.contains(&4) {
                moved += 1;
                assert_eq!(old.iter().filter(|o| new.contains(o)).count(), r - 1);
            } else {
                assert_eq!(old, new);
            }
        }
        let share = moved as f64 / paths as f64;
        assert!((share - r as f64 / 5.0).abs() < 0.05, "{share}");
    }
}
