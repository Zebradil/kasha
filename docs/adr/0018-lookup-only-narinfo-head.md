# A narinfo HEAD with `?lookup=1` asks the sources and fetches nothing

Extends ADR-0011 (its **Trigger**: "`HEAD` is answered from the store alone").

A client that only wants to know whether a path is available has two requests today, and
neither fits. A plain `HEAD <hash>.narinfo` reports what the store holds, so a path only the
remote cache has looks missing. A `GET` answers from the sources, but on a hit it also
queues the NAR download. A CI job that checks which build targets are already cached, to
skip building them, then makes the box download every cached target's NAR, often hundreds
of MiB each, for builds that never run.

**Decision.** `HEAD <hash>.narinfo?lookup=1` on a pull-through box asks the sources the way a
narinfo `GET` does and answers `200` when one holds a trusted narinfo, `404` otherwise. It
queues no download and adds no pending narinfo.

- **Opt-in, by query parameter.** A plain `HEAD` keeps ADR-0011's meaning, which writers rely
  on: `nix copy --to` uploads by it, and `nix copy --from` asks validity with it. The
  parameter is visible in logs and part of the URL any cache in front of the box keys on;
  Nix never sends a query on narinfo URLs. A box without this change, or without
  pull-through, ignores the parameter and answers from the store, so a caller sees `404`
  and does the work itself.
- **Same lookup, separate from `GET`'s.** The lookup uses the sources in order, the trust
  check, the source cooldown (ADR-0016), the waiter cap and the remembered misses. It does
  not join or publish a shared lookup: a `GET` waiting on it would find no pending narinfo
  afterwards and answer `404` as if a source had failed. Concurrent requests for one path
  may therefore each ask the sources.
- **Nothing positive is kept.** A hit is not remembered, so a later `GET` for the path asks
  the sources again: one more narinfo request per probed path that is then substituted.
- **Narinfo only.** The parameter has no effect on `nar/` paths or other methods.

**Consequence.** A probe costs narinfo requests only. Lookups count in
`kasha_pull_through_lookups_total` like any other.

Considered: a plain `HEAD` that looks up when the box takes no writes (rejected: the same
request would mean different things by configuration, and a box gaining a token would
silently change it for its writers); a `GET` with a parameter that skips the download
(rejected: a box without the change ignores the parameter and downloads, the cost the
caller wanted to avoid, and the probe has no use for the body); a request header instead of
a query parameter (rejected: invisible in access logs, and a caching proxy in front would
need `Vary`).
