//! `kasha upload`: copy a local `file://` binary cache, as `nix copy` writes
//! it, to the remote cache, or paths straight from the local Nix store. Nix's
//! own S3 store signs with SigV4 only, so this is the push path for remotes
//! that need `auth=gcp`.

use anyhow::{Context, Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::narinfo::{NarInfo, nix32_encode, sha256_of, store_hash_of};
use crate::pull::{STORED, ZSTD_LEVEL};
use crate::remote::{Remote, fan_out, fan_out_n};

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
        put_nar(remote, &info.url, &nar)?;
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

/// Uploads a NAR the remote lacks. NAR keys name their content, so one already
/// there, from another path with the same bytes, is left as it is: create-only
/// credentials (GCS `objectCreator`) may not overwrite it.
fn put_nar(remote: &dyn Remote, url: &str, body: &[u8]) -> Result<()> {
    if remote.exists(url)? {
        return Ok(());
    }
    // Another worker uploading a path with the same bytes may create it
    // between the check and the PUT, which create-only credentials then refuse.
    remote
        .put(url, body)
        .or_else(|e| if remote.exists(url)? { Ok(()) } else { Err(e) })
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

/// Workers for `upload_store`: each holds one compressed NAR.
const STORE_WORKERS: usize = 4;

/// Uploads each of `paths` the remote lacks, read from the local Nix store,
/// without its references, and `nix-cache-info` when the remote has none. A
/// `file://` cache, by contrast, refuses a path whose references it does not
/// hold, so `upload` cannot send a path alone. Returns the number of paths
/// uploaded.
pub fn upload_store(paths: &[String], remote: &dyn Remote) -> Result<usize> {
    // No installables would make nix query the flake in the working directory.
    if paths.is_empty() {
        return Ok(0);
    }
    // `--` keeps a path starting with `-` (`--all`, `--recursive`) from
    // widening what is uploaded; `--offline` fails a missing path at once
    // instead of asking substituters first.
    let out = Command::new("nix")
        .args(["path-info", "--json", "--sigs", "--offline", "--"])
        .args(paths)
        .output()
        .context("run nix path-info")?;
    ensure!(
        out.status.success(),
        "nix path-info: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let infos = parse_path_info(&String::from_utf8(out.stdout)?)?;
    upload_infos(&infos, remote, |info| {
        let mut dump = Command::new("nix-store");
        dump.args(["--dump", &info.path]);
        encode_from(info, dump)
    })
}

/// Encodes the NAR `dump` prints; a dump that exits unsuccessfully fails even
/// when its output matched.
fn encode_from(info: &PathInfo, mut dump: Command) -> Result<Encoded> {
    let mut child = dump
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("run nix-store --dump {}", info.path))?;
    let encoded = encode(info, child.stdout.take().context("nix-store stdout")?);
    let status = child.wait()?;
    ensure!(status.success(), "nix-store --dump {}: {status}", info.path);
    encoded
}

fn upload_infos(
    infos: &[PathInfo],
    remote: &dyn Remote,
    encode: impl Fn(&PathInfo) -> Result<Encoded> + Sync,
) -> Result<usize> {
    let uploaded = fan_out_n(infos, STORE_WORKERS, 100, "uploading store paths", |info| {
        let key = format!("{}.narinfo", store_hash_of(&info.path));
        if remote.exists(&key)? {
            return Ok(false);
        }
        let e = encode(info)?;
        put_nar(remote, &e.url, &e.body)?;
        remote.put(&key, e.narinfo.as_bytes())?;
        Ok(true)
    })?;
    if !remote.exists("nix-cache-info")? {
        remote.put("nix-cache-info", b"StoreDir: /nix/store\n")?;
    }
    let n = uploaded.iter().filter(|u| **u).count();
    tracing::info!(uploaded = n, present = infos.len() - n, "upload finished");
    Ok(n)
}

/// A path ready to upload: the NAR's remote key, its zstd body and the
/// narinfo naming it.
struct Encoded {
    url: String,
    body: Vec<u8>,
    narinfo: String,
}

/// Compresses the NAR read from `nar` while checking it against `info`, and
/// names it by its FileHash, as `nix copy` does: pull-through and mirror-up
/// store other zstd bytes under `nar/<nix32 NarHash>.nar.zst`, which existing
/// narinfos describe, so this upload must never replace them. Fails when `nar`
/// is not the NAR `info` describes.
fn encode(info: &PathInfo, mut nar: impl Read) -> Result<Encoded> {
    // shortcut: the compressed NAR is held whole for the PUT, once per worker;
    // stream the PUT from a temp file if multi-GB paths come through here.
    let mut zstd = zstd::stream::write::Encoder::new(Vec::new(), ZSTD_LEVEL)?;
    let (mut hash, mut size, mut buf) = (Sha256::new(), 0u64, vec![0; 1 << 16]);
    loop {
        let n = match nar.read(&mut buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            n => n?,
        };
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        size += n as u64;
        zstd.write_all(&buf[..n])?;
    }
    ensure!(
        size == info.nar_size && hash.finalize()[..] == info.nar_sha256,
        "{}: NAR does not match its NarHash and NarSize",
        info.path
    );
    let body = zstd.finish()?;
    let file_hash = nix32_encode(&Sha256::digest(&body));
    let url = format!("nar/{file_hash}.nar.zst");
    let mut narinfo = format!(
        "StorePath: {}\nURL: {url}\nCompression: {STORED}\nFileHash: sha256:{file_hash}\nFileSize: {}\n\
         NarHash: sha256:{}\nNarSize: {}\nReferences: {}\n",
        info.path,
        body.len(),
        nix32_encode(&info.nar_sha256),
        info.nar_size,
        info.references.join(" "),
    );
    if let Some(d) = &info.deriver {
        narinfo += &format!("Deriver: {d}\n");
    }
    for s in &info.sigs {
        narinfo += &format!("Sig: {s}\n");
    }
    if let Some(ca) = &info.ca {
        narinfo += &format!("CA: {ca}\n");
    }
    Ok(Encoded { url, body, narinfo })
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
    fn present_nar_is_not_put_again() {
        let dir = tempfile_dir();
        std::fs::create_dir(dir.join("nar")).unwrap();
        std::fs::write(dir.join("a.narinfo"), narinfo("a", "nar/a.nar.zst")).unwrap();
        std::fs::write(dir.join("nar/a.nar.zst"), "a").unwrap();
        let remote = FakeRemote::default();
        remote.insert("nar/a.nar.zst", b"theirs");

        assert_eq!(upload(&dir, &remote).unwrap(), 1);
        assert_eq!(remote.get("nar/a.nar.zst").unwrap().unwrap(), b"theirs");
        assert!(remote.get("a.narinfo").unwrap().is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Create-only, as GCS `objectCreator`: a PUT over an existing key fails.
    /// `exists` misses each key once, as when another worker creates it
    /// between this worker's check and PUT. `down` fails every PUT.
    #[derive(Default)]
    struct RacingCreateOnly {
        inner: FakeRemote,
        checked: std::sync::Mutex<std::collections::HashSet<String>>,
        down: bool,
    }

    impl Remote for RacingCreateOnly {
        fn list(&self, prefix: &str) -> Result<Vec<(String, std::time::SystemTime)>> {
            self.inner.list(prefix)
        }
        fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(key)
        }
        fn get_stream(&self, key: &str) -> Result<Option<Box<dyn Read + '_>>> {
            self.inner.get_stream(key)
        }
        fn exists(&self, key: &str) -> Result<bool> {
            let first = self.checked.lock().unwrap().insert(key.into());
            Ok(!first && self.inner.exists(key)?)
        }
        fn put(&self, key: &str, body: &[u8]) -> Result<()> {
            ensure!(!self.down, "{key}: remote down");
            ensure!(!self.inner.exists(key)?, "{key}: overwrite refused");
            self.inner.put(key, body)
        }
        fn delete(&self, key: &str) -> Result<()> {
            self.inner.delete(key)
        }
    }

    #[test]
    fn nar_a_racing_worker_created_counts_as_uploaded() {
        let remote = RacingCreateOnly::default();
        remote.inner.insert("nar/a.nar.zst", b"theirs");
        put_nar(&remote, "nar/a.nar.zst", b"ours").unwrap();
        assert_eq!(
            remote.inner.get("nar/a.nar.zst").unwrap().unwrap(),
            b"theirs"
        );
    }

    #[test]
    fn failed_nar_put_with_the_nar_still_missing_fails() {
        let remote = RacingCreateOnly {
            down: true,
            ..Default::default()
        };
        assert!(put_nar(&remote, "nar/a.nar.zst", b"ours").is_err());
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
        let e = encode(&infos[0], &nar[..]).unwrap();

        let info = NarInfo::parse(&e.narinfo).unwrap();
        assert!(
            info.verify(&[key]),
            "signature no longer matches:\n{}",
            e.narinfo
        );
        let file_hash = nix32_encode(&Sha256::digest(&e.body));
        assert_eq!(info.url, e.url);
        assert_eq!(e.url, format!("nar/{file_hash}.nar.zst"));
        assert_eq!(info.references, ["11111111111111111111111111111111-dep"]);
        assert_eq!(zstd::decode_all(&e.body[..]).unwrap(), nar);
        assert!(
            e.narinfo
                .contains("Deriver: 22222222222222222222222222222222-probe.drv\n")
        );
        assert!(e.narinfo.contains(&format!(
            "FileHash: sha256:{file_hash}\nFileSize: {}\n",
            e.body.len()
        )));
    }

    #[test]
    fn store_upload_sends_missing_paths_without_their_references() {
        let nar = file_nar(b"x");
        let (json, _) = path_info_json(&nar);
        let infos = parse_path_info(&json).unwrap();
        let remote = FakeRemote::default();

        assert_eq!(
            upload_infos(&infos, &remote, |i| encode(i, &nar[..])).unwrap(),
            1
        );
        let url = encode(&infos[0], &nar[..]).unwrap().url;
        assert_eq!(
            remote.keys(),
            [format!("{HASH}.narinfo"), url, "nix-cache-info".into()]
        );
        // Present now: no NAR dump, no upload.
        assert_eq!(
            upload_infos(&infos, &remote, |_| bail!("dumped")).unwrap(),
            0
        );
    }

    #[test]
    fn store_upload_keeps_a_nar_stored_under_its_nar_hash_and_the_cache_info() {
        let nar = file_nar(b"x");
        let (json, _) = path_info_json(&nar);
        let infos = parse_path_info(&json).unwrap();
        let remote = FakeRemote::default();
        // What pull-through or mirror-up wrote for another path with this NAR.
        let theirs = format!("nar/{}.nar.zst", nix32_encode(&Sha256::digest(&nar)));
        remote.insert(&theirs, b"their zstd bytes");
        remote.insert("nix-cache-info", b"StoreDir: /nix/store\nPriority: 30\n");

        upload_infos(&infos, &remote, |i| encode(i, &nar[..])).unwrap();
        assert_eq!(remote.get(&theirs).unwrap().unwrap(), b"their zstd bytes");
        // Another path with these bytes already uploaded the same FileHash key.
        let url = encode(&infos[0], &nar[..]).unwrap().url;
        let infos =
            parse_path_info(&json.replace(HASH, "zyxwvsrqpnmlkjihgfdcba9876543210")).unwrap();
        remote.insert(&url, b"stored first");
        upload_infos(&infos, &remote, |i| encode(i, &nar[..])).unwrap();
        assert_eq!(remote.get(&url).unwrap().unwrap(), b"stored first");
        assert_eq!(
            remote.get("nix-cache-info").unwrap().unwrap(),
            b"StoreDir: /nix/store\nPriority: 30\n"
        );
    }

    #[test]
    fn store_upload_refuses_a_nar_that_is_not_the_path() {
        let (json, _) = path_info_json(&file_nar(b"x"));
        let infos = parse_path_info(&json).unwrap();
        let remote = FakeRemote::default();
        let other = file_nar(b"y");
        assert!(upload_infos(&infos, &remote, |i| encode(i, &other[..])).is_err());
        assert!(remote.keys().is_empty());
    }

    #[test]
    fn content_addressed_path_keeps_its_ca_and_lists_references_sorted() {
        let nar = file_nar(b"src");
        let nar_sha = Sha256::digest(&nar);
        let path = crate::narinfo::source_path(&nar_sha, "source");
        let ca = format!("fixed:r:sha256:{}", nix32_encode(&nar_sha));
        let json = serde_json::json!({ path.clone(): {
            "ca": ca,
            "narHash": format!("sha256:{}", nix32_encode(&nar_sha)),
            "narSize": nar.len(),
            "references": [],
            "signatures": [],
        }});
        let e = encode(&parse_path_info(&json.to_string()).unwrap()[0], &nar[..]).unwrap();
        let info = NarInfo::parse(&e.narinfo).unwrap();
        assert!(
            e.narinfo.contains(&format!("References: \nCA: {ca}\n")),
            "{}",
            e.narinfo
        );
        // No signature: the content address alone proves the path.
        assert!(info.verify(&[]));

        let refs = serde_json::json!({ path: {
            "narHash": format!("sha256:{}", nix32_encode(&nar_sha)),
            "narSize": nar.len(),
            "references": ["/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-z", "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-y"],
        }});
        assert_eq!(
            parse_path_info(&refs.to_string()).unwrap()[0].references,
            [
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-y",
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-z"
            ]
        );
    }

    #[test]
    fn failed_dump_publishes_nothing_even_with_the_right_bytes() {
        let nar = file_nar(b"x");
        let (json, _) = path_info_json(&nar);
        let infos = parse_path_info(&json).unwrap();
        let dir = tempfile_dir();
        let file = dir.join("nar");
        std::fs::write(&file, &nar).unwrap();
        let dump = |exit: u8| {
            let mut c = Command::new("sh");
            c.args(["-c", &format!("cat \"$0\"; exit {exit}")])
                .arg(&file);
            c
        };
        let remote = FakeRemote::default();

        assert!(upload_infos(&infos, &remote, |i| encode_from(i, dump(1))).is_err());
        assert!(remote.keys().is_empty());
        assert_eq!(
            upload_infos(&infos, &remote, |i| encode_from(i, dump(0))).unwrap(),
            1
        );
        std::fs::remove_dir_all(dir).unwrap();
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
