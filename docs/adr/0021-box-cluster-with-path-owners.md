---
status: proposed
---

# Boxes on one network form a cluster that routes each path through its owners

Partly supersedes, for boxes in a cluster only: ADR-0001 (every box mirrors every generation
down), ADR-0011 (its **Sources**: the remote cache first, then the upstream caches) and
ADR-0013 (an unlisted path is one no retained manifest lists). A box outside a cluster
behaves exactly as before. ADR-0016 still holds: sources are asked one after another, never
all at once.

ADR-0011 took one box per build host, serving ephemeral VMs. Several such hosts on one network
then run several boxes, and each one is a separate replica of the same remote cache:

- **Mirror-down repeats per box.** Every box downloads the closure of every retained
  generation, so the remote cache serves each path once per box. Remote egress, which object
  stores bill per byte, and the bandwidth to the remote cache grow with the number of boxes,
  not with the volume of builds. The boxes also start their sync passes in the same window, so
  they download the same paths at the same time.
- **Every box stores every generation**, although each serves only the part its own consumers
  ask for. Storage per box grows with the generations, not with what its consumers use.
- **Pull-through repeats per box.** A path one box pulled through from the remote or an
  upstream cache is fetched again by the next box whose consumer asks for it, although the
  first box sits on the same network.

The LAN between the boxes is much faster than the link to the remote cache, so a box should
take a path from a box on the network before the remote cache serves it again. This decision
is the foundation for many boxes and much more volume: growth should need tuning of the
numbers below, not a new design.

**Decision.** Boxes on one network can form a cluster. Each path has owners among the
members, which every member computes the same way, and a box fetches a path it lacks through
the path's owners. Clustering is off by default and needs pull-through on (ADR-0011).

## Membership and owners

- **Membership is configuration.** Every member gets the same list of member URLs and its own
  entry in it. There is no membership protocol: the members are fixed hosts that the
  deployment already lists. Liveness is the down-marking of ADR-0016, applied to peers like
  any other source.
- **The list is checked at startup.** URLs are canonicalized (scheme and host lowercased,
  default port and trailing slash dropped) before they are compared or hashed. A box refuses
  to start when its own entry is missing from the list, since it would then ask itself as a
  peer, or when an entry repeats.
- **Owners by rendezvous hashing.** For a store path hash, every member ranks the members by
  SHA-256 of the canonical member URL and the store path hash, and the first R in that order
  are the path's owners, ranked: owner 1, owner 2 and so on. R is a setting, 2 by default, at
  most the number of members. The hash is fixed by this decision, not left to a library whose
  output may change between releases: a different hash would reassign every path on upgrade.
- **A membership change moves about R/N of the paths.** Adding a member makes it an owner of
  about R/N of the paths, each of which drops one previous owner; in stored copies that is
  about 1/N of the cluster's copies. Removing a member is the reverse.

## Pull-through

- **Peer request.** A member asks a peer with the request a client would send, `GET
  <hash>.narinfo` or ADR-0018's `HEAD <hash>.narinfo?lookup=1`, plus the query parameter
  `peer=1`, so `GET <hash>.narinfo?peer=1` or `HEAD <hash>.narinfo?lookup=1&peer=1`. A query
  parameter, as in ADR-0018: it shows in access logs, a caching proxy keys on it, and Nix
  never sends a query on narinfo URLs. A peer `HEAD ?lookup=1` stays a lookup without a
  fetch on the peer too. `GET nar/<file>` needs no marker, since it never starts a fetch.
- **A peer request never reaches another peer.** The peer answers from its store, from a
  pending narinfo, or from the remote and upstream caches, and never asks its own peers. A
  request therefore crosses at most one box before it leaves the network.
- **A peer request never waits on a lookup that asks a peer.** It may share a pending
  narinfo, or a lookup in flight that asks only the remote and upstream caches; when the
  lookup in flight for that path is asking a peer, the peer request runs its own lookup of
  the remote and upstream caches instead. Without this rule two boxes that each ask the
  other for the same path, because their member lists differ, would each wait on their own
  lookup until it timed out and then mark the other down.
- **Lookup order.** A member asks only the owners ranked ahead of itself. For a request
  without the marker, a member that lacks the path asks, in order:
  1. its own store and the fetches it has in flight, as before;
  2. the owners ranked ahead of itself, one at a time, in rank order, skipping those marked
     down; a member that owns no rank asks all R owners;
  3. the remote cache, then the upstream caches.

  Owner 1 thus goes to the remote and upstream caches directly, owner 2 asks owner 1 first,
  and every other member asks owner 1, then owner 2. The order of asking is a chain, so no
  two boxes ask each other, and concurrent requests for one path anywhere in the cluster
  meet at owner 1, which merges them into one lookup and one download as it already does.
- **Three peer outcomes.** Peer requests come from boxes, not from Nix, so a peer can say
  more than ADR-0011's "`404`, never `5xx`" allows towards Nix:
  - *Miss* (`404`): the peer lacks the path and every source it asked answered a miss. The
    member stops, answers `404` and remembers the miss for the negative TTL; it does not ask
    the remaining owners or the remote and upstream caches.
  - *Inconclusive*: the peer answered but could not decide, because a source it would ask
    failed or is skipped for a cooldown (ADR-0016), or its lookup was turned away as `busy`
    or `capped`. It answers peer requests only with a status other than `404` and a kasha
    response header that names the outcome (status code and header name are left to the
    implementation). The header is what makes the answer inconclusive: a proxy or ingress in
    front of a dead or restarting peer answers `502`, `503` or `504` by itself, and that must
    read as failed, not inconclusive. The member does not mark the peer down and does not
    remember a miss; it goes on to the next owner, then to the remote and upstream caches.
  - *Failed*: a transport error, a timeout or any other answer, a `5xx` without the header
    included. The member marks the peer down for ADR-0016's cooldown and goes on as for an
    inconclusive answer.
- **NAR from the peer that answered.** As in ADR-0011, the narinfo is answered first and the
  NAR is downloaded in the background from the source that answered, here the peer. The peer
  serves it from its store or joins its own fetch in flight.
- **Peer timeouts are their own.** A peer that joins its own fetch sends no bytes until it
  holds the whole NAR, and a peer that asks the remote and upstream caches in turn takes up to
  one lookup timeout per source. With the bounds kasha uses for a remote or upstream cache, a
  member would drop a large NAR the owner is still downloading and mark a healthy owner down
  whenever the owner's remote cache is slow. So towards peers:
  - the narinfo lookup may take as long as the peer's whole source chain, one lookup timeout
    per remote and upstream cache, plus a margin; connecting stays bounded by the ordinary
    lookup timeout, since a peer is on the LAN;
  - a NAR download may receive nothing for longer than the stall timeout, but stays under
    Nix's `stalled-download-timeout` (300 s), which the member's own client spends waiting
    meanwhile.

  The numbers are left to the implementation. Streaming to waiters, left open in ADR-0011,
  would remove the wait for the first byte and is worth more in a cluster, but is not needed
  for this decision.

## Mirror-down and retention

- **Mirror-down by owners.** Every member still lists and keeps the generation manifests,
  since retention depends on them, but it downloads eagerly only the listed paths it owns, at
  any rank. The remote cache serves each path R times, not once per box.
- **An unlisted path in a cluster** is one no retained manifest lists, as in ADR-0013, or one
  a retained manifest lists that this member does not own. A non-owner keeps such a path,
  fetched from an owner when a consumer asked for it, within the size cap of ADR-0013 and
  evicts it least recently used first. Only the owners keep the generations.
- **Unmirrored local-origin generations are exempt.** A box that received a push holds the
  only copy of the generation until mirror-up has put it in the remote cache, and mirror-up
  refuses a generation with a missing path. Until a local-origin generation is mirrored, its
  box treats every path it lists as owned: retention keeps them, eviction skips them, and
  mirror-down fills their gaps, which also heals a pushed path whose background fetch failed
  (ADR-0011). Once it is mirrored, the paths it lists fall under ownership like any other.
- **Mirror-up and pushes are otherwise unchanged.** A box that receives a push mirrors it up
  as before. The owners of a pushed path take it from the remote cache once a manifest lists
  it.
- **`kasha sweep` takes the same cluster settings as `kasha serve`.** Without them it treats
  every listed path as listed, which keeps more than the cluster needs but never deletes
  what an owner should keep.
- **Gaps count owned paths only.** A gap is a listed path the member owns, or lists in an
  unmirrored local-origin generation, and does not hold.

## Consumers, trust and agreement

**Consumers keep one substituter: their own box.** Peer requests are between members only. No
consumer needs to know the other members.

**Trust.** Nothing changes. A member checks a peer's narinfo with its own trusted keys and
the peer's NAR against `NarHash` and `NarSize`, as for any source (ADR-0011), so a peer can
serve only paths the member would accept from the remote or an upstream cache. Reads stay
unauthenticated: anyone who can reach a member can send a peer request, but the marker only
removes the peers from the lookup and adds the inconclusive answer, so it grants nothing an
ordinary request does not.

**Agreement is never needed for correctness.** Paths are named by content and checked on
arrival, so two members that disagree on a path's owners, because their member lists differ
or one marked an owner down and the other did not, waste a download or a lookup and serve
nothing wrong. The rule that a peer request never waits on a lookup asking a peer keeps
disagreement from turning into waits. This is why the cluster needs no election, lease or
consensus, and why a wrong member list degrades to the behaviour of separate boxes instead
of failing.

## Metrics

- `kasha_nar_bytes_total{direction="pull"}` and `kasha_pull_through_lookup_duration_seconds`
  get the source value `peer` beside the existing ones, one value for all peers.
- `kasha_pull_through_lookups_total` keeps its labels. A new counter
  `kasha_pull_through_peer_lookups_total{result}` counts this box's requests to peers by
  outcome: `found`, `miss`, `inconclusive`, `failed`, `skipped` (marked down).
- Bytes pulled from peers count as received for the size-cap pass of ADR-0013, which wakes
  on received bytes.
- `kasha_flake_gaps` counts gaps as defined above.

## Consequences

- *One more hop for a path no member holds.* A non-owner's request crosses the LAN to owner 1
  before owner 1 asks the remote cache. A LAN round trip is small next to a remote lookup.
- *Waiting compounds.* A member waiting on an owner's fetch in flight receives no bytes until
  the owner holds the whole NAR, and its own client receives none until the member holds it
  (ADR-0011's accepted cost, now twice). The peer timeouts above keep this a delay, not a
  failure, while the owner's download stays under Nix's budget.
- *An owner down means the next owner.* With owner 1 down, members ask owner 2. Owner 2
  holds the mirrored-down paths it owns, but rarely the pulled-through ones, since requests
  reach it only when owner 1 failed; it fetches such a path once from the remote or an
  upstream cache and serves every member from then on. With every owner down, members fetch
  directly, as separate boxes do. So R = 2 keeps mirrored paths on the network while one
  member at a time is down, as in a rolling deploy, and costs one remote fetch per
  pulled-through path where R = 1 costs one per member.
- *No takeover in mirror-down.* An owner that is down mirrors nothing, and no other member
  mirrors its share in its place; pull-through covers those paths until it is back.
- *New owners mirror from the remote cache.* After a membership change, the paths a member
  newly owns are downloaded from the remote cache on its next sync pass. Taking them from
  the previous owners over the LAN is a possible later change, not decided here.
- *Popular paths stay spread.* A member keeps what it fetched from an owner as an unlisted
  path, so paths every consumer needs end up on every member, and the owner does not serve
  them on every request.

The two halves can ship separately: routing pull-through through the owners first, then
mirror-down by owners, which is where remote egress drops from once per box to R times.

Considered:

- *Ask every peer at once, answering from their stores only, before the remote cache*
  (rejected: most lookups are misses, and each would reach every member, N requests per miss;
  and boxes that miss together would still all fetch the path from the remote cache, since
  nothing says which one should).
- *Peers as upstream caches in the existing list* (rejected: sources are asked one after
  another, so a miss walks every peer; and a peer with pull-through on asks its own peers,
  which loops).
- *Every owner goes to the remote cache directly* (rejected: concurrent requests reaching
  different owners download a path once per owner, R times instead of once).
- *Every owner asks the other owners first* (rejected: two owners asking each other wait on
  each other's lookup).
- *One elected box mirrors down; the others mirror through it, or pull from it on demand*
  (rejected: needs an election or a lease and its failover; the elected box holds every
  generation and serves every cold path, so it limits the cluster as volume grows; and
  mirroring through it still stores every generation on every box).
- *Dynamic membership by gossip* (deferred: members are fixed hosts the deployment lists; a
  member list behind one interface lets DNS or gossip replace it if they stop being fixed).
- *A consistent-hashing ring* (rejected: rendezvous hashing moves the same share of paths on
  a membership change, needs no virtual nodes to spread them, and gives each path its owners
  in rank order).
- *A request header as the peer marker* (rejected for ADR-0018's reasons: invisible in access
  logs, and a caching proxy would need `Vary`).
- *Plain `5xx` for an inconclusive peer lookup* (rejected: the member would mark a healthy
  owner down, and with it every path the owner holds, because the owner's remote cache
  blipped or its lookup slots were full); a status alone, of any code, for the same answer
  (rejected: a proxy in front of a peer may send the same code for a dead peer, which would
  then never be marked down).
