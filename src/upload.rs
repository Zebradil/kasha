//! `kasha upload`: copy a local `file://` binary cache, as `nix copy` writes
//! it, to the remote cache. Nix's own S3 store signs with SigV4 only, so this
//! is the push path for remotes that need `auth=gcp`.

use anyhow::{Context, Result};
use std::path::Path;

use crate::narinfo::NarInfo;
use crate::remote::{Remote, fan_out};

/// Uploads every narinfo the remote lacks, its NAR first so a reader never
/// sees a narinfo without one, and `nix-cache-info` when the remote has none.
/// Returns the number of paths uploaded.
pub fn upload(dir: &Path, remote: &dyn Remote) -> Result<usize> {
    let mut keys = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let name = entry?.file_name().into_string().ok();
        if let Some(name) = name.filter(|n| n.ends_with(".narinfo")) {
            keys.push(name);
        }
    }
    let uploaded = fan_out(&keys, 100, "uploading paths", |key| {
        if remote.exists(key)? {
            return Ok(false);
        }
        let raw = std::fs::read_to_string(dir.join(key)).with_context(|| format!("read {key}"))?;
        let info = NarInfo::parse(&raw).with_context(|| format!("parse {key}"))?;
        // The URL names both the local file and the remote key.
        anyhow::ensure!(
            info.url.starts_with("nar/") && !info.url.contains(".."),
            "{key}: URL {} is not under nar/",
            info.url
        );
        // shortcut: each NAR is buffered whole, as in mirror-up; stream it if
        // pushes carry NARs too large for FANOUT of them to fit in memory.
        // Two missing paths with byte-identical NARs share `info.url` and may
        // both PUT it; the result is the same object, at one extra upload.
        let nar =
            std::fs::read(dir.join(&info.url)).with_context(|| format!("read {}", info.url))?;
        remote.put(&info.url, &nar)?;
        remote.put(key, raw.as_bytes())?;
        Ok(true)
    })?;
    let info = dir.join("nix-cache-info");
    if info.exists() && !remote.exists("nix-cache-info")? {
        remote.put("nix-cache-info", &std::fs::read(info)?)?;
    }
    let n = uploaded.iter().filter(|u| **u).count();
    tracing::info!(uploaded = n, present = keys.len() - n, "upload finished");
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::fake::FakeRemote;

    fn narinfo(hash: &str, file: &str) -> String {
        format!(
            "StorePath: /nix/store/{hash}-x\nURL: {file}\nCompression: zstd\nFileHash: sha256:00\nFileSize: 1\nNarHash: sha256:00\nNarSize: 1\nReferences: \n"
        )
    }

    #[test]
    fn uploads_missing_paths_nar_and_narinfo_and_skips_present_ones() {
        let dir = tempfile_dir();
        std::fs::create_dir(dir.join("nar")).unwrap();
        for (hash, file) in [("a", "nar/a.nar.zst"), ("b", "nar/b.nar.zst")] {
            std::fs::write(dir.join(format!("{hash}.narinfo")), narinfo(hash, file)).unwrap();
            std::fs::write(dir.join(file), hash).unwrap();
        }
        std::fs::write(dir.join("nix-cache-info"), "StoreDir: /nix/store\n").unwrap();
        let remote = FakeRemote::default();
        remote.insert("b.narinfo", b"already there");

        assert_eq!(upload(&dir, &remote).unwrap(), 1);
        assert_eq!(
            remote.keys(),
            ["a.narinfo", "b.narinfo", "nar/a.nar.zst", "nix-cache-info"]
        );
        assert_eq!(remote.get("b.narinfo").unwrap().unwrap(), b"already there");
        assert_eq!(remote.get("nar/a.nar.zst").unwrap().unwrap(), b"a");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_nar_fails_without_uploading_its_narinfo() {
        let dir = tempfile_dir();
        std::fs::write(dir.join("a.narinfo"), narinfo("a", "nar/a.nar.zst")).unwrap();
        let remote = FakeRemote::default();
        assert!(upload(&dir, &remote).is_err());
        assert!(remote.keys().is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!(
            "kasha-upload-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
}
