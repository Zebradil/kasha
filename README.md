# kasha

Net-local Nix binary cache box.

kasha is a single static binary that runs an always-on LAN cache: it serves signed Nix store paths at LAN speed, accepts
authenticated `nix copy` pushes over HTTP, and mirrors manifest-listed generations to and from a durable S3-compatible
remote cache.

## Components

- `kasha serve`: the box — binary-cache HTTP server, mirror-down/up workers, GC timer.
- `kasha emit`: build and publish a v3 generation manifest (closure paths on stdin).
- `kasha gc`: sweep the remote cache; run from CI with delete-capable credentials.
- `kasha ls`: list the remote cache's generations with the verdict `kasha gc` would apply; read-only.
- `kasha upload`: upload a local `file://` binary cache, or store paths without their references, to the remote cache;
  the push for `auth=gcp` remotes.
- `kasha sweep`: run one box sweep now (e.g. `kubectl exec` into a running box) and exit.
- `nixosModules.consumer`: host-scoped static substituter selection — box first, remote cache second, low
  `connect-timeout`.
- `nixosModules.box`: the box as a native systemd service, configured through the same environment contract.
- `packages.<system>.kasha-cache-push`: the producer-side resolve → sign → push → emit script.
- `packages.<system>.oci-image`: box OCI image (static binary only), published as `ghcr.io/zebradil/kasha-box`.

The box holds a flat binary-cache layout on disk (same layout as the remote bucket): `<hash>.narinfo`, `nar/…`,
`roots/…`. No nix on the box, no database — the index is rebuilt by scanning narinfos at boot. Every ingested narinfo
(push or mirror) must be signed by a trusted key or be content-addressed with a `CA` field that reproduces its store
path — the rule nix itself applies, which covers the unsigned `.drv` recipes and sources CI pushes. The box itself
holds no signing key.

## Run the box

```sh
docker run -d -p 5000:5000 -v kasha-data:/kasha \
  -e KASHA_TRUSTED_KEYS='znix.zebradil.dev:AAAA...' \
  -e KASHA_TOKEN='...' \
  -e KASHA_REMOTE='s3://znix-cache?endpoint=example.r2.cloudflarestorage.com&region=auto' \
  -e AWS_ACCESS_KEY_ID=... -e AWS_SECRET_ACCESS_KEY=... \
  ghcr.io/zebradil/kasha-box:edge
```

Environment contract (all also available as flags, see `kasha serve --help`):

| Variable                                    | Meaning                                                                         | Default                   |
| ------------------------------------------- | ------------------------------------------------------------------------------- | ------------------------- |
| `KASHA_DATA`                                | store root (flat binary-cache layout)                                           | `/kasha`                  |
| `KASHA_LISTEN`                              | listen address                                                                  | `0.0.0.0:5000`            |
| `KASHA_PROBE_LISTEN`                        | listen address for `/livez` and `/readyz`, open during boot; off when unset     | —                         |
| `KASHA_TRUSTED_KEYS`                        | trusted narinfo signing keys (required)                                         | —                         |
| `KASHA_TOKEN`                               | write token; writes refused when unset                                          | —                         |
| `KASHA_REMOTE`                              | remote cache `s3://bucket?endpoint=…&region=…`; mirroring and GC off when unset | —                         |
| `KASHA_UPSTREAMS`                           | upstream caches tried after the remote, by mirror-down and pull-through         | `https://cache.nixos.org` |
| `KASHA_SYNC_INTERVAL` / `KASHA_GC_INTERVAL` | worker intervals, seconds                                                       | `300` / `86400`           |
| `KASHA_MAX_INFLIGHT`                        | cap on concurrent requests; each in-flight response holds a slot until it ends  | `256`                     |
| `KASHA_PRIORITY`                            | `Priority` advertised in `nix-cache-info`; Nix asks lower numbers first         | `10`                      |
| `KASHA_PULL_THROUGH`                        | fetch, verify and keep a path on a narinfo miss (see below)                     | off                       |
| `KASHA_UNLISTED_MAX_BYTES`                  | bytes kept of paths no retained manifest lists; least recently used go first    | —                         |
| `KASHA_REENCODE`                            | re-encode stored xz, bzip2 and uncompressed NARs as zstd (see below)            | off                       |

The box needs read/write (never delete) remote credentials via `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. For
Google Cloud Storage, append `&auth=gcp` to the remote URL instead
(`s3://bucket?endpoint=storage.googleapis.com&auth=gcp`): kasha then sends an OAuth bearer token from Google
Application Default Credentials (metadata server, workload identity federation, `gcloud auth application-default
login` or a service account key) and needs no HMAC keys.

### Pull-through

A box that serves many short-lived consumers, such as ephemeral build VMs that start every job with an empty store, can
fetch what it lacks instead of answering `404`. With `KASHA_PULL_THROUGH=true`, a `GET` for a narinfo the box does not
hold is looked up on the remote cache, then on each of `KASHA_UPSTREAMS`. The box answers the narinfo at once, downloads
the NAR in the background, checks it against `NarHash` and `NarSize`, and stores both, the NAR as zstd whatever the
source's encoding. Later consumers read the path from the box. It works without `KASHA_REMOTE`, and it needs each
upstream's public key in `KASHA_TRUSTED_KEYS`. `HEAD <hash>.narinfo?lookup=1` asks the same sources without downloading
anything, for clients that only check whether a path is available (ADR-0018).

| Variable                            | Meaning                                                                      | Default |
| ----------------------------------- | ---------------------------------------------------------------------------- | ------- |
| `KASHA_PULL_THROUGH_NEGATIVE_TTL`   | seconds a path no source has is answered `404` without asking again          | `60`    |
| `KASHA_PULL_THROUGH_WORKERS`        | concurrent NAR downloads                                                     | `8`     |
| `KASHA_PULL_THROUGH_MAX_PENDING`    | cap on paths answered but not stored yet; past it a miss is `404`            | `4096`  |
| `KASHA_PULL_THROUGH_LOOKUP_TIMEOUT` | seconds a source gets to connect and to answer a narinfo lookup              | `10`    |
| `KASHA_PULL_THROUGH_STALL_TIMEOUT`  | seconds (under 3600) a NAR download may receive nothing before it is dropped | `60`    |

Pulled-through paths are in no manifest. Set `KASHA_UNLISTED_MAX_BYTES` to keep them within a size, the least recently
used evicted first; unset, a box without manifests never deletes them. See
[Retention and GC](docs/src/content/docs/concepts/retention.md#unlisted-paths-and-the-size-cap). Design:
[ADR-0011](docs/adr/0011-optional-pull-through.md), [ADR-0013](docs/adr/0013-unlisted-paths-lru-size-cap.md).

### Cluster

Pull-through boxes on one network can form a cluster (ADR-0021). Each path then has `KASHA_CLUSTER_OWNERS` owners
among the members (2 by default), and a box asks a path's owners before the remote and upstream caches. Only the owners
mirror the path down and keep it, so the remote cache serves each path to them rather than to every box. Every member
gets the same `KASHA_CLUSTER_MEMBERS` (member URLs, comma separated) and its own entry as `KASHA_CLUSTER_SELF`; see
[Deploy a box](docs/src/content/docs/guides/deploy-box.md#7-run-several-boxes-on-one-network-as-a-cluster).

### Re-encoding

Pushed and mirrored-down NARs are stored in the encoding they arrived in. With `KASHA_REENCODE=true` the box re-encodes
each stored `xz`, `bzip2` or uncompressed NAR as zstd once it has a narinfo: in the background on every box, at most
1 GiB of NARs per 5-minute pass, and before mirror-up uploads a path, so the remote cache receives zstd. The narinfo is
replaced only if it did not change meanwhile, and keeps its signatures. Paths no manifest lists are re-encoded only when
used in the last 12 hours. The old file stays for 24 hours after the swap, then goes with orphan removal, which runs
with `KASHA_UNLISTED_MAX_BYTES` set or with a remote cache and manifests; a box with neither keeps old files. See
[How the box works](docs/src/content/docs/concepts/eager-replica.md#re-encoding-stored-nars) and
[ADR-0015](docs/adr/0015-reencode-stored-nars-as-zstd.md).

## Wire consumer selection into one host

Import `kasha.nixosModules.consumer` only in hosts that should use the LAN box.

```nix
{
  inputs.kasha.url = "github:Zebradil/kasha";
}
{
  imports = [ kasha.nixosModules.consumer ];

  services.kasha-consumer = {
    enable = true;
    boxEndpoint = "http://box.lan:5000";
    remoteCache = "https://znix.zebradil.dev";
    connectTimeout = 2;
    trustedPublicKeys = [ "znix.zebradil.dev:AAAA..." ];
  };
}
```

Reads fall back to the remote cache within `connectTimeout` when the box is unreachable. The box serves 404 on a miss
unless pull-through is on.

## Publish generations from CI

After CI builds, signs, and copies a generation to the remote cache, publish a v3 manifest listing the full build
closure (one store path per line on stdin):

```sh
nix-store --query --requisites ./result \
  | kasha emit --flake github.com/zebradil/znix --gen "main-$(date -u +%Y%m%d%H%M%S)-host" \
      --branch main --attr checks.x86_64-linux.host-build \
      --to 's3://znix-cache?endpoint=example.r2.cloudflarestorage.com&region=auto'
```

The box discovers new manifests under `roots/<flake>/`, fetches the paths its retained generations list from the
remote cache first and upstreams for the rest, and records misses as gaps (re-probed each cycle, reported in `/status` —
never a failing unit).

Whoever writes a manifest to the remote cache (`kasha emit --to s3://…`, or the box's mirror-up) also copies it to
`latest/<flake>/-/<branch>/<attr>.json` with `Cache-Control: no-store`, unless that alias already holds a newer
generation. A consumer that can only GET, such as a host pulling its own system, reads the alias to find the newest
generation of an attr. The box serves the same path, computed from the manifests it holds and sent with
`Cache-Control: no-store` (misses too), so LAN readers need not reach the remote. The lone `-` segment ends the flake
id, since flake and branch may both hold slashes; a flake segment made only of dashes is written with one dash more
(`example.com/-/x` becomes `example.com/--/x`). Percent-encode the path as for any URL; the box decodes it as a bucket
does, so the same URL works on both:

```sh
curl -fsS https://box.lan/latest/github.com/zebradil/znix/-/main/checks.x86_64-linux.host-build.json \
  || curl -fsS https://cache.example/latest/github.com/zebradil/znix/-/main/checks.x86_64-linux.host-build.json
```

The writer needs list permission on the bucket (`s3:ListBucket`, or `storage.objects.list` on GCS): without it a
missing alias reads as 403 rather than 404 and the publish fails. On GCS, replacing an existing alias also needs
`storage.objects.delete` (an overwrite is a delete there): with only create, the first alias publishes and every later
one fails. Concurrent writers can leave an older generation in the alias until a newer one is published. A group gets
no alias when its attr contains `/`, or when any segment of flake, branch or attr is empty, `.` or `..`: URL and
object-key normalization would fold such a key into another group's.

`packages.kasha-cache-push` wraps that whole sequence — resolve a flake attr's build closure, `nix store sign` it,
`nix copy` it to S3, then emit the manifest — so producers pin the push logic and the manifest format from the same
flake input instead of vendoring a copy that drifts:

```sh
CACHE_S3_URL='s3://znix-cache?endpoint=…&region=auto' \
CACHE_SIGNING_KEY_FILE=./secret-key \
KASHA_FLAKE=znix KASHA_BIN="$(nix build --no-link --print-out-paths github:Zebradil/kasha#kasha-bin)/bin/kasha" \
  nix run 'github:Zebradil/kasha#kasha-cache-push' -- checks.x86_64-linux.host
```

Every step is skipped when its inputs are empty, so a key-less or credential-less run is a dry no-op. See
`scripts/cache-push.sh` for the full environment contract.

The push URL picks up `compression=zstd&compression-level=6` unless it names a `compression` itself (override with
`CACHE_STORE_PARAMS`). Nix's xz default costs every substituting machine several times the decompression time, on one
core, and decompression speed is identical at every zstd level — so a higher level would only slow the push down. Old xz
NARs keep working alongside: each narinfo carries its own `Compression`.

## Push from a client

Sign locally, then plain `nix copy` with netrc auth (any login, password = `KASHA_TOKEN`):

```sh
echo 'machine box.lan login nix password <token>' > ~/.config/nix/netrc
nix store sign --key-file ./secret-key --recursive ./result
nix copy --to 'http://box.lan:5000?compression=zstd' ./result
```

Publish a manifest for it through the same authed API so mirror-up picks it up:

```sh
nix-store --query --requisites ./result \
  | KASHA_TOKEN=<token> kasha emit --flake znix --gen "$gen" \
      --branch main --attr host --to http://box.lan:5000
```

Generations pushed this way are tracked as local-origin: mirror-up copies everything the remote lacks, and the box never
GCs them until their manifest is confirmed present in the remote cache.

`kasha-cache-push` does the same when given `KASHA_BOX_URL` and `KASHA_TOKEN`: it pushes and emits to the box instead of
S3 and returns once the box has the paths, leaving the upload to the remote cache to mirror-up (within
`KASHA_SYNC_INTERVAL`). It passes the token to `nix copy` through a temporary `--option netrc-file`. Box mode refuses to
push without manifest emission set up, since the box mirrors up only paths a manifest lists.

## GC

- **Box sweep** runs in-process on a timer: retain the `N` newest generations in each `(flake, branch, attr)` group, by
  count only (main `N=3`, other `N=1`), so the box never keeps a generation the remote sweep drops; a 24h grace window
  skips young objects. `kasha sweep` runs the same sweep once, on demand, beside a running `serve`; it stamps the sweep
  time, so the timer counts its next interval from there.
- **Remote sweep** runs from CI (`.github/workflows/gc.yml`) with delete-capable credentials the box never holds: retain a
  generation if it is younger than `M` or among the `N` newest in its group (defaults: main `N=5, M=4wk`, other
  `N=1, M=1wk`; override with `--main-keep`, `--main-age-weeks`, `--other-keep`, `--other-age-weeks`). A group whose
  newest generation trails the newest of its flake's tier by `--stale-weeks` (default 4) loses the `N` rule, so
  renamed attrs and one-off branches expire (ADR-0010); release tags (`v1.2.3`) never do (ADR-0014). `kasha ls` prints each generation's verdict without sweeping. `--dry-run`
  reports only. The workflow runs `ghcr.io/zebradil/kasha-box:edge` rather than building from source, so a gc change
  reaches the schedule only once the oci workflow has published it. Manifest and narinfo reads are one request per
  object, deletes go out in batches of up to 1000; progress is logged every 1000. Before deleting, it lists `roots/`
  again and protects the closures of new or changed manifests it sees. A manifest published after that check can
  still lose objects to the sweep (ADR-0019).

## Observability

Structured logs on stderr (JSON when not a terminal), a `/status` JSON endpoint (object count, store size, per-flake
last sync and gap count, pending mirror-up) and a Prometheus `/metrics` endpoint with the same state (store size aside)
plus narinfo hit/miss, ingest and box-sweep counters, and NARs on disk by encoding. Both are unauthenticated; metric names and a scrape config are in
`docs/src/content/docs/guides/monitor-box.md`.

## Test

```sh
cargo test          # unit + HTTP round-trip tests
nix flake check     # + actionlint and the NixOS VM integration test (Linux)
nix build .#checks.x86_64-linux.integration
```

The integration test drives a real nix client: signed `nix copy` push with netrc auth, manifest emit, then a substitute
pull on another node gated by the trusted public key.

## Prebuilt kasha

CI signs check outputs, including the binary, with a CI-only key and publishes them to the remote cache.
Generation manifests live under `roots/kasha/`.
The GitHub-hosted `aarch64-linux` and `aarch64-darwin` jobs publish from `main` and same-repository pull requests.
The `x86_64-linux` job runs on a self-hosted runner and publishes through the box from `main` only.
Fork pull requests build without publishing and use GitHub-hosted `ubuntu-latest` for `x86_64-linux`.

```nix
nix.settings = {
  substituters = [ "https://znix.zebradil.dev" ];
  trusted-public-keys = [ "kasha-ci-1:KNW/sz+Zz800U/IFZ38vH5rvlHtM3Fb0Q/wmDJquG+U=" ];
};
```

The CI key is deliberately separate from the remote cache's own signing key: a compromised Actions run can then write
objects, but nothing outside CI trusts them until you add the key above. Add it to the box's `KASHA_TRUSTED_KEYS` if you
want the box to mirror kasha's build artifacts; leave it out and the box skips them.

Run `nix build .#kasha` to build the native package locally.

## Out of scope (deliberate, see docs/agents/handoff-rewrite.md)

- Re-compression of objects already on the remote cache: the box holds no delete credentials, so an xz object there
  stays xz ([ADR-0015](docs/adr/0015-reencode-stored-nars-as-zstd.md)).
- Mirror-up filtering (push everything the remote lacks).
- mDNS discovery and localhost selection shim.
