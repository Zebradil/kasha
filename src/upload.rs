//! `kasha upload`: copy a local `file://` binary cache, as `nix copy` writes
//! it, to the remote cache, or paths straight from the local Nix store. Nix's
//! own S3 store signs with SigV4 only, so this is the push path for remotes
//! that need `auth=gcp`.

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Command;

use crate::narinfo::{NarInfo, nix32_encode, sha256_of, store_hash_of};
use crate::pull::{STORED, ZSTD_LEVEL};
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

/// One store path as `nix path-info --json --sigs` describes it.
struct PathInfo {
    path: String,
    nar_sha256: [u8; 32],
    nar_size: u64,
    /// Basenames, as a narinfo lists them.
    references: Vec<String>,
    deriver: Option<String>,
    sigs: Vec<String>,
    ca: Option<String>,
}

/// Uploads each of `paths` the remote lacks, read from the local Nix store,
/// without its references. A `file://` cache, by contrast, refuses a path
/// whose references it does not hold, so `upload` cannot send a path alone.
/// Returns the number of paths uploaded.
pub fn upload_store(paths: &[String], remote: &dyn Remote) -> Result<usize> {
    let out = Command::new("nix")
        .args(["path-info", "--json", "--sigs"])
        .args(paths)
        .output()
        .context("run nix path-info")?;
    ensure!(
        out.status.success(),
        "nix path-info: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let infos = parse_path_info(&String::from_utf8(out.stdout)?)?;
    upload_infos(&infos, remote, nar_of)
}

fn nar_of(path: &str) -> Result<Vec<u8>> {
    let out = Command::new("nix-store")
        .args(["--dump", path])
        .output()
        .with_context(|| format!("run nix-store --dump {path}"))?;
    ensure!(
        out.status.success(),
        "nix-store --dump {path}: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

fn upload_infos(
    infos: &[PathInfo],
    remote: &dyn Remote,
    nar_of: impl Fn(&str) -> Result<Vec<u8>> + Sync,
) -> Result<usize> {
    let uploaded = fan_out(infos, 100, "uploading store paths", |info| {
        let key = format!("{}.narinfo", store_hash_of(&info.path));
        if remote.exists(&key)? {
            return Ok(false);
        }
        // shortcut: each NAR is held whole, twice (plain and zstd), on FANOUT
        // workers; stream it if paths of several GB come through here.
        let (url, body, narinfo) = encode(info, &nar_of(&info.path)?)?;
        remote.put(&url, &body)?;
        remote.put(&key, narinfo.as_bytes())?;
        Ok(true)
    })?;
    let n = uploaded.iter().filter(|u| **u).count();
    tracing::info!(uploaded = n, present = infos.len() - n, "upload finished");
    Ok(n)
}

/// The NAR's remote key, its zstd body and the narinfo naming it, under the
/// name pull-through gives it (`nar/<nix32 NarHash>.nar.zst`). Fails when
/// `nar` is not the NAR `info` describes.
fn encode(info: &PathInfo, nar: &[u8]) -> Result<(String, Vec<u8>, String)> {
    ensure!(
        nar.len() as u64 == info.nar_size && Sha256::digest(nar)[..] == info.nar_sha256,
        "{}: NAR does not match its NarHash and NarSize",
        info.path
    );
    let body = zstd::encode_all(nar, ZSTD_LEVEL)?;
    let nar_hash = nix32_encode(&info.nar_sha256);
    let url = format!("nar/{nar_hash}.nar.zst");
    let mut text = format!(
        "StorePath: {}\nURL: {url}\nCompression: {STORED}\nFileHash: sha256:{}\nFileSize: {}\n\
         NarHash: sha256:{nar_hash}\nNarSize: {}\nReferences: {}\n",
        info.path,
        nix32_encode(&Sha256::digest(&body)),
        body.len(),
        info.nar_size,
        info.references.join(" "),
    );
    if let Some(d) = &info.deriver {
        text += &format!("Deriver: {d}\n");
    }
    for s in &info.sigs {
        text += &format!("Sig: {s}\n");
    }
    if let Some(ca) = &info.ca {
        text += &format!("CA: {ca}\n");
    }
    Ok((url, body, text))
}

/// Parses `nix path-info --json --sigs` output: an object keyed by store path,
/// as Nix 2.19 and later print it.
fn parse_path_info(json: &str) -> Result<Vec<PathInfo>> {
    let base = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let serde_json::Value::Object(paths) = serde_json::from_str(json)? else {
        bail!("nix path-info: expected an object keyed by store path");
    };
    paths
        .into_iter()
        .map(|(path, v)| {
            // A path the store does not hold comes back as null.
            ensure!(v.is_object(), "{path}: not in the local store");
            let s = |k: &str| v[k].as_str().map(str::to_string);
            let strings = |k: &str| -> Vec<String> {
                v[k].as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            };
            let nar_hash = s("narHash").with_context(|| format!("{path}: no narHash"))?;
            let mut references: Vec<String> =
                strings("references").iter().map(|r| base(r)).collect();
            references.sort();
            Ok(PathInfo {
                nar_sha256: sha256_of(&nar_hash)
                    .with_context(|| format!("{path}: narHash {nar_hash} is not sha256"))?,
                nar_size: v["narSize"]
                    .as_u64()
                    .with_context(|| format!("{path}: no narSize"))?,
                references,
                deriver: s("deriver").map(|d| base(&d)),
                sigs: strings("signatures"),
                ca: s("ca"),
                path,
            })
        })
        .collect()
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

    const HASH: &str = "0123456789abcdfghijklmnpqrsvwxyz";

    /// The NAR of a single regular file holding `contents`.
    fn file_nar(contents: &[u8]) -> Vec<u8> {
        let mut nar = Vec::new();
        for s in [
            &b"nix-archive-1"[..],
            b"(",
            b"type",
            b"regular",
            b"contents",
            contents,
            b")",
        ] {
            nar.extend((s.len() as u64).to_le_bytes());
            nar.extend(s);
            nar.resize(nar.len().next_multiple_of(8), 0);
        }
        nar
    }

    /// `nix path-info --json --sigs` for one path whose NAR is `nar`, signed
    /// by a test key over the fingerprint Nix signs.
    fn path_info_json(nar: &[u8]) -> (String, crate::narinfo::PubKey) {
        use data_encoding::BASE64;
        use ed25519_dalek::{Signer, SigningKey};
        let sk = SigningKey::from_bytes(&[17u8; 32]);
        let path = format!("/nix/store/{HASH}-probe");
        let dep = "/nix/store/11111111111111111111111111111111-dep";
        let nar_hash = nix32_encode(&Sha256::digest(nar));
        let fingerprint = format!("1;{path};sha256:{nar_hash};{};{dep}", nar.len());
        let sig = BASE64.encode(&sk.sign(fingerprint.as_bytes()).to_bytes());
        let json = serde_json::json!({ path: {
            "ca": null,
            "deriver": "/nix/store/22222222222222222222222222222222-probe.drv",
            "narHash": format!("sha256-{}", BASE64.encode(&Sha256::digest(nar))),
            "narSize": nar.len(),
            "references": [dep],
            "registrationTime": 1796251504,
            "signatures": [format!("test-1:{sig}")],
            "storeDir": "/nix/store",
            "ultimate": true,
            "version": 1,
        }});
        let pk = BASE64.encode(sk.verifying_key().as_bytes());
        (
            json.to_string(),
            crate::narinfo::PubKey::parse(&format!("test-1:{pk}")).unwrap(),
        )
    }

    #[test]
    fn store_path_narinfo_keeps_the_signature_nix_made() {
        let nar = file_nar(b"built on localhost\n");
        let (json, key) = path_info_json(&nar);
        let infos = parse_path_info(&json).unwrap();
        let (url, body, text) = encode(&infos[0], &nar).unwrap();

        let info = NarInfo::parse(&text).unwrap();
        assert!(info.verify(&[key]), "signature no longer matches:\n{text}");
        assert_eq!(info.url, url);
        assert_eq!(
            url,
            format!("nar/{}.nar.zst", nix32_encode(&Sha256::digest(&nar)))
        );
        assert_eq!(info.references, ["11111111111111111111111111111111-dep"]);
        assert_eq!(zstd::decode_all(&body[..]).unwrap(), nar);
        assert!(text.contains("Deriver: 22222222222222222222222222222222-probe.drv\n"));
        assert!(text.contains(&format!(
            "FileHash: sha256:{}\nFileSize: {}\n",
            nix32_encode(&Sha256::digest(&body)),
            body.len()
        )));
    }

    #[test]
    fn store_upload_sends_missing_paths_without_their_references() {
        let nar = file_nar(b"x");
        let (json, _) = path_info_json(&nar);
        let infos = parse_path_info(&json).unwrap();
        let remote = FakeRemote::default();

        assert_eq!(
            upload_infos(&infos, &remote, |_| Ok(nar.clone())).unwrap(),
            1
        );
        let url = format!("nar/{}.nar.zst", nix32_encode(&Sha256::digest(&nar)));
        assert_eq!(remote.keys(), [format!("{HASH}.narinfo"), url]);
        // Present now: no NAR dump, no upload.
        assert_eq!(
            upload_infos(&infos, &remote, |_| bail!("dumped")).unwrap(),
            0
        );
    }

    #[test]
    fn store_upload_refuses_a_nar_that_is_not_the_path() {
        let (json, _) = path_info_json(&file_nar(b"x"));
        let infos = parse_path_info(&json).unwrap();
        let remote = FakeRemote::default();
        assert!(upload_infos(&infos, &remote, |_| Ok(file_nar(b"y"))).is_err());
        assert!(remote.keys().is_empty());
    }

    #[test]
    fn path_missing_from_the_store_is_an_error() {
        let json = format!(r#"{{"/nix/store/{HASH}-gone":null}}"#);
        assert!(parse_path_info(&json).is_err());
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
