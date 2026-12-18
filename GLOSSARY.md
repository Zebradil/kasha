# kasha

A net-local Nix binary cache: a "box" that eagerly mirrors generations between the
LAN and a durable remote cache, so on-network builds get LAN-speed substitution
without paying the remote hop on every request. Extracted for reuse from
[`znix`](https://github.com/Zebradil/znix), a personal unified Nix configuration that
remains the reference consumer/deployment (its remote cache is
`znix.zebradil.dev`, backed by Cloudflare R2).

## Language

**Remote cache**:
The durable, always-reachable binary cache (`znix.zebradil.dev`, backed by Cloudflare
R2) that every environment can reach from anywhere. The cross-environment hub of last
resort — every generation eventually lands here.
_Avoid_: R2, the bucket, origin

**Upstream cache**:
A binary cache the box only reads from (e.g. `cache.nixos.org`). Unlike the remote cache it
carries no generation manifests and the box never writes to it.
_Avoid_: origin, mirror

**Box**:
A net-local binary cache instance reachable only from one physical network (e.g. home
LAN). Holds a flat binary-cache store (same layout as the remote bucket, no nix
installed), serves reads, and accepts authenticated HTTP pushes at LAN speed.
_Avoid_: local cache, edge cache, proxy

**Box image**:
The generic OCI packaging of a box, published for container runtimes but still backed
by a persistent box data root. It is configured by environment variables and is not a
replacement for deployment-specific manifests.
_Avoid_: Docker image, container (without box/image context)

**Eager bidirectional replica**:
The box's sync model: it continuously pulls new generations *down* from the remote
cache in the background (before anything asks for them) and mirrors locally-pushed
generations *up* to the remote cache. Neither direction waits on a client request.
_Avoid_: pull-through cache (that is the separate **Pull-through** mode), mirror (ambiguous
about direction)

**Pull-through**:
An optional box mode: a read for a path the box lacks is answered from the remote cache or
an upstream cache instead of as a miss, and the box keeps the verified path for later reads.
It works beside the eager bidirectional replica and never replaces it.
_Avoid_: proxy, lazy mirror, on-demand mirroring

**Cluster**:
Boxes on one network that share their stores: a box takes a path it lacks from another box of
the cluster before the remote cache serves it again (ADR-0021). Its members are a fixed list.
_Avoid_: fleet, mesh, pool

**Peer**:
Another box of the same cluster, as seen by one box. A request from a peer is answered without
asking further peers.
_Avoid_: neighbour, node, upstream (an upstream cache is outside the cluster)

**Owner**:
A box of the cluster that a path belongs to, computed the same way by every member from the
path and the member list. The owners are the boxes that fetch the path from the remote or an
upstream cache and keep it; other members take it from them.
_Avoid_: leader, primary, home box

**Re-encoding**:
The box storing again as zstd a NAR it holds in another encoding, and replacing the narinfo that names it, once that
narinfo is verified (`KASHA_REENCODE`, ADR-0015). Pull-through stores zstd from the start; re-encoding covers pushed,
mirrored-down and older objects. The file it replaces stays until orphan removal.
_Avoid_: recompression, transcoding

**Unlisted path**:
A path on the box that no retained generation manifest lists: pulled through, pushed without a
manifest, or dropped by generation retention. In a cluster, also a listed path the box does not
own. With a size cap set, the box keeps unlisted paths within it and evicts the least recently
used first.
_Avoid_: orphan (a NAR no narinfo names), cached path

**Generation manifest (v3)**:
An object (`roots/<flake>/<gen>.json`) published by a writer (CI or a local push)
alongside a generation's NARs. Lists the generation's full build-closure store
paths plus explicit `branch` and `attr` fields. Readers discover new generations
by listing the `roots/` prefix; mirroring is a dumb fetch of the listed paths —
no closure expansion on the box.
_Avoid_: root manifest (v2, roots-only — dead), index

**Latest alias**:
A copy of a group's newest generation manifest at `latest/<flake>/-/<branch>/<attr>.json`, so a
reader that can only GET, such as a host pulling its own toplevel, finds the newest generation
without listing the bucket. In the remote cache it is an object written by whichever writer puts
the manifest there (`kasha emit` to S3, or the box's mirror-up), with `Cache-Control: no-store`;
a writer skips it when the alias already holds a newer generation, ordered by timestamp then gen
id, as retention orders them. Concurrent writers can still leave an older generation in it, until
a generation newer than every one of them is published. The box answers the same path from its
own manifests, uncached. The lone `-` segment ends the flake id, whose own dash-only segments
carry one dash more, so a key splits back into one group although flake and branch may both hold
slashes (ADR-0020). Groups whose attr holds a slash, or with an empty, `.` or `..` segment, get no
alias, so a key names one group only, even after URL normalization. It sits outside `roots/`, so retention and the remote sweep ignore it; if the group is
dropped, the alias stays and names paths the cache may no longer hold.
_Avoid_: pointer, latest manifest

**kasha-cache-push**:
The producer-side script kasha ships (`packages.kasha-cache-push`,
`scripts/cache-push.sh`):
resolve a flake attr's build closure, `nix store sign` it, `nix copy` it to the remote
cache (or to a box, which mirrors it up), then `kasha emit` the manifest. Lives here rather than in each producer repo so
the push and the manifest format it writes are pinned by one flake input.
_Avoid_: populate-nix-cache (the pre-move name in znix)

**Generation**:
One published set of build outputs for one flake, identified by a gen-id and
timestamp, described by exactly one root manifest.

**Release-tag generation**:
A generation whose branch is a release tag (`v1.2.3`, optionally `-suffix`). Remote
retention never treats its group as stale, so the newest one of every release stays
(ADR-0014).

**Selection**:
The client-side decision of which substituter to read from — box when reachable,
remote cache otherwise. MVP selection is a static substituter list plus a low
`connect-timeout`; a future **selection shim** replaces this with a local proxy that
probes reachability and eliminates the off-network timeout tax.
_Avoid_: routing (reserved for the future, richer client-side rule engine)

**Discovery backend**:
The pluggable mechanism a selection shim uses to locate the box's address: a
static-endpoint backend (works anywhere, including inside a k8s overlay network) or an
mDNS backend (zero-config, but only works when the shim shares a LAN segment with the
box — it cannot cross a Kubernetes CNI overlay).

**Image channel**:
A published tag stream for the box image. `edge` follows `main`; `sha-*` and `v*` tags
are immutable references for reproducible deployments.
_Avoid_: latest

**Reverse flow**:
A local build pushed up (box or remote cache) instead of the usual CI-builds /
user-pulls direction. Optional; exists to let CI skip work others already built.
Push is plain `nix copy --to http://box` with netrc/bearer auth; the matching
manifest goes through the same authed PUT API.

**Local-origin generation**:
A generation whose manifest arrived via the authenticated push API, tracked in
state files beside the store. Mirror-up copies everything the remote lacks from
local-origin generations; a local-origin generation is never GC-eligible until
its manifest is confirmed present in the remote cache.
