---
status: proposed
---

# Boxes on one network form a cluster that routes each path through its owners

Partly supersedes ADR-0001 (every box mirrors every generation down) and ADR-0011 (its
**Sources**: the remote cache first, then the upstream caches), for boxes in a cluster only.
A box outside a cluster behaves exactly as before. ADR-0016 still holds: sources are asked one
after another, never all at once.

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

- **Membership is configuration.** Every member gets the same list of member URLs and its own
  entry in it. There is no membership protocol: the members are fixed hosts that the
  deployment already lists. Liveness is the down-marking of ADR-0016, applied to peers like
  any other source.
- **Owners by rendezvous hashing.** For a store path hash, every member ranks the members by
  a hash of the member URL and the store path hash, and the first R in that order are the
  path's owners. R is a setting, 2 by default, at most the number of members. Rendezvous
  hashing gives every path an ordered list of owners without a ring or virtual nodes, and
  adding or removing a member moves about 1/N of the paths.
- **Peer request.** A member asks a peer for a narinfo with an ordinary `GET
  <hash>.narinfo` that carries a marker header (the name is left to the implementation). The
  peer looks the path up as for any client, except that it never asks its own peers: it
  answers from its store, from a fetch in flight, or from the remote and upstream caches.
  That one rule is what makes routing loop-free: a request crosses at most one box before it
  leaves the network.
- **Lookup order.** For a narinfo request without the marker, a member that lacks the path
  asks, in order:
  1. its own store and the fetches it has in flight, as before;
  2. the path's owners other than itself, in rendezvous order, one at a time, skipping those
     marked down;
  3. the remote cache, then the upstream caches, only if it is an owner itself or every other
     owner is down or failed.

  An owner that answers `404` has already asked the remote and upstream caches, so the member
  takes it as a miss and remembers it for the negative TTL; it does not ask them again. A
  member that owns the path asks the remote and upstream caches directly, as a box outside a
  cluster does.
- **NAR from the peer that answered.** As in ADR-0011, the narinfo is answered first and the
  NAR is downloaded in the background from the source that answered, here the peer. The peer
  serves it from its store or joins its own fetch in flight. Concurrent requests for one path
  across the cluster then end in one download from the remote or upstream cache, at the
  owner, which already merges concurrent lookups and downloads of one path.
- **Mirror-down by owners.** Every member still lists and keeps the generation manifests,
  since retention depends on them, but it downloads eagerly only the listed paths it owns.
  The remote cache serves each path R times, not once per box. A listed path a member does not
  own arrives through pull-through when a consumer asks for it, and counts as an unlisted path
  on that member (ADR-0013): only the owners keep the generations.
- **Mirror-up and pushes are unchanged.** A box that receives a push mirrors it up as before.
  A pushed path does not become the owners'; they take it from the remote cache once a manifest
  lists it.
- **Consumers keep one substituter: their own box.** Peer requests are between members only.
  No consumer needs to know the other members.

**Trust.** Nothing changes. A member checks a peer's narinfo with its own trusted keys and
the peer's NAR against `NarHash` and `NarSize`, as for any source (ADR-0011), so a peer can
serve only paths the member would accept from the remote or an upstream cache. Reads stay
unauthenticated: anyone who can reach a member can send a peer request, but the marker only
removes the peers from the lookup, so it grants nothing an ordinary request does not.

**Agreement is never needed for correctness.** Paths are named by content and checked on
arrival, so two members that disagree on a path's owners, because their member lists differ
or one marked an owner down and the other did not, waste a download or a lookup and serve
nothing wrong. This is why the cluster needs no election, lease or consensus, and why a wrong
member list degrades to the behaviour of separate boxes instead of failing.

**Consequences.**

- *One more hop for a path no member holds.* The request crosses the LAN to an owner before
  the owner asks the remote cache. A LAN round trip is small next to a remote lookup.
- *Waiting compounds.* A member waiting on an owner's fetch in flight receives no bytes until
  the owner holds the whole NAR, and then it downloads the NAR itself before its own client
  gets any (ADR-0011's accepted cost, now twice). Streaming to waiters, left open in ADR-0011,
  is worth more in a cluster.
- *An owner down means the remote cache.* With every owner of a path down, members fetch it
  directly, as separate boxes do. With R = 1, restarting one member sends about 1/N of the
  lookups to the remote cache; R = 2 keeps them on the network while one member at a time is
  down, as in a rolling deploy.
- *No takeover in mirror-down.* An owner that is down mirrors nothing, and no other member
  mirrors its share in its place; pull-through covers those paths until it is back.
- *A membership change moves about R/N of the paths.* Their new owners download them from the
  remote cache on the next sync pass. Taking them from the old owners over the LAN is a
  possible later change, not decided here.
- *Popular paths stay spread.* A member keeps what it fetched from an owner as an unlisted
  path, so paths every consumer needs end up on every member, and the owner does not serve
  them on every request.
- *Metrics name the tier.* Lookups and bytes carry the source `peer` beside `remote` and the
  upstream caches, so R, the size caps and the sync interval can be tuned from them.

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
- *One elected box mirrors down; the others mirror through it, or pull from it on demand*
  (rejected: needs an election or a lease and its failover; the elected box holds every
  generation and serves every cold path, so it limits the cluster as volume grows; and
  mirroring through it still stores every generation on every box).
- *Dynamic membership by gossip* (deferred: members are fixed hosts the deployment lists; a
  member list behind one interface lets DNS or gossip replace it if they stop being fixed).
- *A consistent-hashing ring* (rejected: rendezvous hashing moves the same share of paths on
  a membership change and needs no virtual nodes to spread them).
