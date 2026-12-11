# The remote sweep re-reads manifests and holds a lease that `kasha emit` checks

Amends ADR-0008 ("no lock, no tombstone, just a 24h grace window on top of
manifest-published-last ordering").

The grace window protects what a writer uploads: a new object is younger than 24 hours,
so no sweep deletes it before its manifest lands. It does not protect what a writer skips.
`kasha upload` skips a path whose narinfo the remote already holds, and a writer that only
roots paths (a CI job that finds its targets cached) uploads nothing at all. Such a path can
be old and unrooted. A sweep lists the bucket, reads the manifests, then deletes; a manifest
published after its manifest read does not mark the path, and the sweep deletes it. The new
manifest then lists a path the remote no longer holds. Readers miss it until a writer finds it
missing and builds it again. Nothing ever serves a wrong path, but the window is real: in one
bucket, every manifest that roots cache hits takes this route.

**Decision.** Two parts.

- **The sweep re-reads `roots/` just before deleting.** Manifests that the first listing did
  not show — or whose timestamp changed since the listing — mark their closures, and the sweep
  keeps those manifests, their narinfos, and their NARs (including old shared NARs named by a
  young or newly uploaded narinfo), with rescued narinfos counted in `rescued`. This narrows
  the window to the deletes themselves.
- **A real sweep holds the sweep lease, and writers check it.** Before listing, the
  sweep writes `gc/sweep.json` with its start time, and after deleting, even after a failure,
  it adds its finish time. A dry run writes nothing. After `kasha emit --to s3://…` or box
  mirror-up publishes its manifest, it reads the lease. While a sweep runs, it waits. A lease
  never marked finished counts as running for 30 minutes at most (and as finished at
  `started + 30m` once stale), since a sweep takes minutes. When a sweep overlapped, the writer
  checks that every closure path's narinfo is present and uploads the missing ones it holds
  (from the local Nix store for `kasha emit`, or the box's store for mirror-up). A sweep
  overlapped when it started before the manifest was published and finished less than an hour
  before it, the time a writer may take from upload to emit, with 5 minutes of clock skew
  allowed on both sides. Otherwise the writer checks nothing, so it pays one GET per emit
  outside the hour after a sweep.

The check never fails the emit (or mirror-up). If reading the lease fails — for example,
credentials scoped away from `gc/sweep.json`, or a transient error — the writer logs a warning
and keeps today's behaviour (note that `kasha emit` already requires read access for the latest
alias). So does a writer whose missing paths are not in its local store: the next writer that
finds them missing builds them.

**Consequence.** A sweep costs two more writes and one more `roots/` listing. A writer
publishing during a sweep waits for it, which takes a minute or two on a bucket of tens of
thousands of objects. The window that remains is a writer that cannot read the lease, or
does not hold the paths it roots.

Considered: a lock that writers take before uploading and the sweep honours (rejected:
writers would block each other, and a writer killed while holding it stops every sweep until
someone intervenes); refreshing a skipped path's timestamp so the grace window covers it
(rejected: the sweep decides from its listing, which predates the refresh, so every delete
would need a precondition on the object's version, and rewriting a NAR costs as much as
uploading it); deleting only what two consecutive sweeps found unrooted (rejected:
the second sweep has the same window between its manifest read and its deletes).
