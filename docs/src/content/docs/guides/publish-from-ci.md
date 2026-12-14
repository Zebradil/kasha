---
title: Publish generations from CI
description: Sign and push a build closure to the remote cache, then publish the manifest that makes boxes mirror it.
---

A box mirrors only what a generation manifest lists. Pushing NARs to the remote cache is not enough: until
`roots/<flake>/<gen>.json` exists, no box sees the push. This guide covers the three ways to publish, from most to least
automated:

- `kasha-cache-push` resolves, signs, pushes and emits in one command.
- The `emit-manifest` GitHub Action emits for a closure you already pushed.
- `kasha emit` by hand.

## Prerequisites

- A signing key file whose public half your boxes and hosts trust.
- An S3-compatible remote cache and credentials that can write to it.
- Nix with flakes enabled on the runner.

## Option A: kasha-cache-push

`packages.<system>.kasha-cache-push` wraps the whole sequence: resolve each flake attr's build closure, `nix store sign`
it, `nix copy` it to S3, then emit one manifest per attr. Pinning it through the same flake input as `kasha emit` keeps
the push and the manifest format in step.

```sh
CACHE_S3_URL='s3://znix-cache?endpoint=…&region=auto' \
CACHE_SIGNING_KEY_FILE=./secret-key \
KASHA_FLAKE=github.com/zebradil/znix KASHA_BIN="$(nix build --no-link --print-out-paths github:Zebradil/kasha#kasha-bin)/bin/kasha" \
  nix run 'github:Zebradil/kasha#kasha-cache-push' -- checks.x86_64-linux.host
```

`AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` must be in the environment too. Each step is skipped when its inputs
are empty, so a run without a key or credentials does nothing harmful:

| Variable | Used for | When empty |
| --- | --- | --- |
| `CACHE_S3_URL` | `nix copy --to` target and manifest target; must be `s3://`, an `http(s)://` URL is an error | push and emit skipped |
| `CACHE_STORE_PARAMS` | store settings appended to the push URL | defaults to `compression=zstd&compression-level=6` |
| `CACHE_SIGNING_KEY_FILE` | `nix store sign --recursive` | signing skipped |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` | S3 credentials; unused when `CACHE_S3_URL` has `auth=gcp` | push and emit skipped |
| `KASHA_FLAKE` | flake id the manifests are filed under | emit skipped |
| `KASHA_BIN` | path to the `kasha` binary | emit skipped |
| `KASHA_GEN`, `KASHA_BRANCH`, `KASHA_ATTR` | manifest fields in `--paths-file` mode | emit skipped in that mode |
| `KASHA_BOX_URL`, `KASHA_TOKEN` | push and emit to this box instead of S3; the box mirrors up to the remote cache later. Requires the emit variables below, or the script refuses | S3 push as above; one without the other is an error |

`CACHE_STORE_PARAMS` is not applied when `CACHE_S3_URL` already names a `compression`. Set it to an empty string to push
with Nix's own default.

### Google Cloud Storage without HMAC keys

With `CACHE_S3_URL='s3://bucket?endpoint=storage.googleapis.com&auth=gcp'` the script needs no AWS credentials, but
does need `KASHA_BIN`. Nix's own S3 store signs with SigV4 only, so the script runs `nix copy` into a temporary
`file://` cache and then [`kasha upload`](../../reference/cli/kasha-upload/), which sends each missing NAR and then
its narinfo with an OAuth token from Google Application Default Credentials. In GitHub Actions, authenticate first
through workload identity federation:

```yaml
permissions: { id-token: write, contents: read }
steps:
  - uses: google-github-actions/auth@v3
    with:
      workload_identity_provider: projects/123/locations/global/workloadIdentityPools/github/providers/github
      service_account: nix-cache-writer@my-project.iam.gserviceaccount.com
  - run: nix run 'github:Zebradil/kasha#kasha-cache-push' -- --paths-file paths.txt
    env:
      CACHE_S3_URL: s3://my-cache?endpoint=storage.googleapis.com&auth=gcp
      KASHA_BIN: ...
```

Unlike the AWS credentials, which the script checks and skips the push without, nothing tells it that the job has no
Google credentials: `kasha upload` then fails the step. Gate the step the same way as the auth step, for example
skipping both on pull requests from forks, which get no OIDC token for your pool.

The closure is written to disk twice, once in the Nix store and once in the temporary cache. Compression comes from
`CACHE_STORE_PARAMS` alone, since the `s3://` URL is never passed to Nix.

:::caution[Unverified]
The workflow above was not run from GitHub Actions while writing this page. The same push against a local endpoint,
with a token from `gcloud auth application-default login`, uploaded every path and the manifest.
:::

The script takes its store paths from one of three sources:

| Arguments | Paths | Manifests |
| --- | --- | --- |
| `ATTR...` | each attr's build closure (outputs and `.drv` recipes) | one per attr, gen id `<branch>-<short sha>[-dirty]-<attr>` |
| none | every output of `.#checks.<current system>` | one per check |
| `--paths-file FILE` | the pre-resolved paths in `FILE` | one, from `KASHA_GEN`/`KASHA_BRANCH`/`KASHA_ATTR` |

In attr mode the branch comes from git. A dirty worktree gets `-dirty` appended to both the gen id and the branch, so a
local push never lands in the `main` retention tier.

:::caution[Unverified]
The command above needs S3 credentials and a signing key and was not run while writing this page. The script is
shellchecked at build time (`checks.kasha-cache-push`).
:::

### Upload store paths directly

If the remote is missing specific paths you already have locally, pass those
paths to `kasha upload --from-store` instead of staging a temporary cache with
`--from`. Choose one input mode. The direct upload skips paths already present
and sends only the paths you name. It does not recursively upload references
or publish a generation manifest.

For a new generation, make sure the complete closure is available remotely
before publishing its manifest. See the [upload reference](../../reference/cli/kasha-upload/).

## Option B: the emit-manifest action

When your workflow already signs and pushes (for example with `nix-fast-build --copy-to`), use the action to publish
the manifest only. It builds `kasha` from the ref you pin, substituting it from kasha's own cache when that ref has a
published build:

```yaml
- uses: zebradil/kasha/.github/actions/emit-manifest@<ref>
  with:
    paths-file: paths.txt
    attr: checks.x86_64-linux.host
    s3-url: ${{ secrets.CACHE_S3_URL }}
    aws-access-key-id: ${{ secrets.AWS_ACCESS_KEY_ID }}
    aws-secret-access-key: ${{ secrets.AWS_SECRET_ACCESS_KEY }}
```

For a closure pushed to a box rather than to S3, pass the box URL as `s3-url` and its write token as `kasha-token`
instead of the AWS credentials. The box mirrors the generation up to its remote cache.

`flake` defaults to the calling repository as `<host>/<owner>/<repo>`, lowercased (`github.com/zebradil/znix`).
`branch` defaults to `pr` on pull request events and to `GITHUB_REF_NAME` otherwise, and `gen` to
`<branch>-<7-char sha>-<attr>`, both sanitized to `A-Za-z0-9_.-`. All pull requests share the `pr` branch because
retention keeps a group's newest generation until the group goes stale: one group per pull request would pin a closure
per pull request for weeks after it closed. The action outputs the `flake`, `gen`, `branch` and `manifest-key` it used.

## Option C: kasha emit

`kasha emit` reads closure paths on stdin, one per line, and prints the manifest. With `--to` it also publishes it:

```sh
nix-store --query --requisites ./result \
  | kasha emit --flake github.com/zebradil/znix --gen "main-$(date -u +%Y%m%d%H%M%S)-host" \
      --branch main --attr host \
      --to 's3://znix-cache?endpoint=example.r2.cloudflarestorage.com&region=auto'
```

Blank lines are dropped and the list is sorted and deduplicated:

```json
{"version":3,"flake":"demo","gen":"main-1-host","branch":"main","attr":"host","timestamp":"2026-09-28T00:00:00Z","closure":["/nix/store/0iavzb323r97k7sps762r5kj1f2bny0b-libiconv-115.100.1","/nix/store/85py0qgpd9llilbkgjpcwc4svrx056ld-hello-2.12.3"]}
```

- `--timestamp` takes an RFC 3339 UTC time and defaults to now. Retention ages generations by it.
- `--branch main` puts the generation in the long retention tier; any other branch gets the short one.
- `--to s3://…` uses the `AWS_*` credentials, or Google Application Default Credentials when the URL carries
  `&auth=gcp` (in GitHub Actions, run `google-github-actions/auth` first); `--to http(s)://box` pushes to a box with
  `KASHA_TOKEN` (see [Push from a client](../push-from-client/)).
- An empty closure, a path outside `/nix/store`, or an invalid timestamp is an error, and nothing is published.

Publish the manifest after the push has finished: mirror-down fetches exactly the listed paths, and any it cannot find
are counted as gaps until they appear. Full flag list: [kasha emit](../../reference/cli/kasha-emit/).
