# Recheck roots before remote garbage collection deletes objects

A publisher can reuse an old narinfo or shared NAR that the remote cache already holds.
The grace window protects newly created objects. It does nothing for an old object whose
first retaining manifest arrives while the sweep is reading other manifests and narinfos.

Before submitting deletes, list `roots/` again. Keep keys that appeared or whose listed
modification time changed. Protect the store paths in those manifests and, when there are
NARs to delete, read their narinfos to identify the NARs to keep. A path already named by a
retained manifest can acquire its narinfo between the two listings.

This is best effort. A publication missed by the final listing can still race a queued
delete, including an overwrite of a manifest key due for deletion. Writers pay no extra
requests. Guaranteeing that a successful publication survives a concurrent sweep would
require coordination starting before a writer relies on a cache hit.
