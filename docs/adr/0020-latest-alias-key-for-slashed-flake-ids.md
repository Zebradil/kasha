# Latest alias keys end the flake id with a lone `-` segment

A flake id names where a flake lives, such as `github.com/zebradil/znix`, rather than a bare
repository name that two owners can share. The `emit-manifest` action defaults to that form,
lowercased. Manifests already accept slashes in the flake id (`roots/<flake>/<gen>.json` splits at
the last slash, since a gen id holds none); the latest alias did not, because its key also holds
the branch, which may have slashes too.

The alias key is `latest/<flake>/-/<branch>/<attr>.json`. The first segment that is a lone `-`
ends the flake id, the last segment is the attr, and the branch is everything between. A flake
segment made only of dashes is written with one dash more (`-` as `--`, `--` as `---`), so no flake
segment reads as the end; the branch needs no escaping, since only the first lone `-` counts. The
box decodes the whole request path once before splitting it, as a bucket turns a URL into an object
key, so one URL names the same group on the box and in the remote cache.

The old `latest/<flake>/<branch>/<attr>.json` form is dropped without a transition: its only
reader moves to the new URL, and its objects are deleted by hand.

Rejected: escaping the slash as `%2F` inside the key. An object key holding `%2F` is fetched as
`%252F`, since a client escapes the `%`, while a reader of the box would send `%2F`, so the two
sources would need different URLs. Also rejected: refusing flake ids with slashes, which keeps
bare repository names that collide across owners.
