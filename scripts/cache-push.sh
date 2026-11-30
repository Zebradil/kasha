#!/usr/bin/env bash
set -euo pipefail

# Resolve Nix store paths, sign them, and push them to an S3 binary cache.
#
# The single source of the resolve -> sign -> push logic for every kasha cache
# producer. Shipped as `packages.cache-push` so consumers pin it through the
# kasha flake input alongside the `kasha emit` binary it drives — the manifest
# format and the push that produces it cannot drift apart.
#
# Configuration is read from the environment (each step is skipped when its
# inputs are empty, so a key-less or credential-less run is a no-op for that
# step):
#   CACHE_S3_URL              s3:// URL for `nix copy --to`     (skip push when empty)
#   CACHE_STORE_PARAMS        store settings appended to that URL as query parameters, unless
#                             it names a `compression` itself. Defaults to
#                             compression=zstd&compression-level=6 — zstd restores several times
#                             faster than Nix's xz default on every machine that substitutes from
#                             the cache, and decompression speed is the same at every zstd level,
#                             so a higher one would only cost push time.
#   CACHE_SIGNING_KEY_FILE    key file for `nix store sign`     (skip signing when empty)
#   AWS_ACCESS_KEY_ID
#   AWS_SECRET_ACCESS_KEY     S3 credentials                    (skip push when empty)
#
# A CACHE_S3_URL with `auth=gcp` (Google Cloud Storage, no HMAC keys) needs no AWS
# credentials: Nix's S3 store signs with SigV4 only, so `nix copy` writes a local
# file:// cache and `$KASHA_BIN upload` sends it with a token from Google
# Application Default Credentials. Compression then comes from CACHE_STORE_PARAMS
# alone, since the s3:// URL is never handed to Nix.
#
# Push to a kasha box instead of S3 (both set, or neither): the box accepts the
# push at LAN speed and its mirror-up uploads the generation to the remote cache
# afterwards, so the caller does not wait for that upload. CACHE_S3_URL and the
# AWS credentials are then unused. Box mode also requires manifest emission
# (KASHA_FLAKE, KASHA_BIN, and KASHA_GEN/BRANCH/ATTR with --paths-file): the box
# mirrors up only paths a manifest lists.
#   KASHA_BOX_URL             box base URL, e.g. https://box.lan
#   KASHA_TOKEN               box write token (netrc password for `nix copy`,
#                             bearer token for `kasha emit`)
#
# kasha generation-manifest emission runs after a successful push, and only
# when both of the first two are set:
#   KASHA_FLAKE               flake id the manifest is filed under (roots/<flake>/)
#   KASHA_BIN                 path to the `kasha` binary that emits the manifest
#   KASHA_GEN                 generation id  ┐
#   KASHA_BRANCH              retention tier ├ --paths-file mode only; derived
#   KASHA_ATTR                retention group┘ from git + the attr otherwise
#
# Store paths come from exactly one source:
#   --paths-file FILE   newline-separated, pre-resolved store paths (the CI path)
#   ATTR...             flake attrs to resolve, e.g. checks.aarch64-darwin.foo-build
#   (no args)           every output of `.#checks.<current-system>`

paths_file=""
attrs=()
while [[ $# -gt 0 ]]; do
  case "$1" in
    --paths-file) paths_file="$2"; shift 2 ;;
    --paths-file=*) paths_file="${1#*=}"; shift ;;
    --) shift; attrs+=("$@"); break ;;
    *) attrs+=("$1"); shift ;;
  esac
done

workdir="$(mktemp -d)"
trap 'rm -rf "$workdir"' EXIT
paths="$workdir/paths.txt"

if [[ -n "$paths_file" ]]; then
  # CI already resolved the valid paths; just normalise.
  sed '/^[[:space:]]*$/d' "$paths_file" | sort -u > "$paths"
else
  if [[ ${#attrs[@]} -eq 0 ]]; then
    system="$(nix eval --raw --impure --expr builtins.currentSystem)"
    echo "No attrs given; resolving every checks.${system}.* output."
    # Plain read loop (not mapfile) so the script also runs under the bash 3.2
    # that ships with macOS, for callers that run the file directly instead of
    # the nixpkgs-bash `cache-push` wrapper.
    while IFS= read -r n; do
      [[ -n "$n" ]] && attrs+=("checks.${system}.${n}")
    done < <(
      nix eval --raw ".#checks.${system}" \
        --apply 'cs: builtins.concatStringsSep "\n" (builtins.attrNames cs)'
    )
  fi
  candidates="$workdir/candidates.txt"
  : > "$candidates"
  attr_index=0
  for attr in "${attrs[@]}"; do
    attr_index=$((attr_index + 1))
    # Per-attr closure kept in its own file: a v3 manifest lists exactly the
    # paths that attr contributed, so it cannot be recovered from the merged
    # candidate list later. Indexed by position — attr names are not filenames.
    attr_paths="$workdir/attr-${attr_index}.txt"
    : > "$attr_paths"
    echo "Resolving store paths for .#${attr}"
    # Instantiate the derivation without building, then take its build closure
    # (outputs included, .drv files excluded).
    drv="$(nix path-info --derivation ".#${attr}" 2>/dev/null || true)"
    if [[ -z "$drv" ]]; then
      echo "::warning::could not resolve a derivation for '${attr}'" >&2
      continue
    fi
    nix-store --query --requisites --include-outputs "$drv" \
      | { grep -v '\.drv$' || true; } >> "$attr_paths"
    # Also publish the .drv recipe closure (text, KB-scale). The box is a NAR
    # mirror and never realizes anything; the recipe is what lets the consuming
    # host realize the top-level output from the pushed inputs.
    nix-store --query --requisites "$drv" >> "$attr_paths"
    sort -u -o "$attr_paths" "$attr_paths"
    cat "$attr_paths" >> "$candidates"
  done
  sort -u -o "$candidates" "$candidates"
  # Keep only paths valid in the store, so a partial build still contributes its
  # finished outputs. --print-invalid lists the missing ones in a single call;
  # subtract them from the candidates.
  invalid="$workdir/invalid.txt"
  xargs -r nix-store --check-validity --print-invalid < "$candidates" 2>/dev/null \
    | sort -u > "$invalid"
  comm -23 "$candidates" "$invalid" > "$paths"
fi

if [[ ! -s "$paths" ]]; then
  echo "No valid store paths to publish."
  exit 0
fi

store_paths=()
while IFS= read -r p; do
  [[ -n "$p" ]] && store_paths+=("$p")
done < "$paths"
echo "Resolved ${#store_paths[@]} store path(s)."

if [[ -n "${CACHE_SIGNING_KEY_FILE:-}" ]]; then
  echo "Signing ${#store_paths[@]} path(s)…"
  nix store sign --key-file "$CACHE_SIGNING_KEY_FILE" --recursive "${store_paths[@]}"
else
  echo "CACHE_SIGNING_KEY_FILE not set — skipping signing."
fi

# Extra `nix copy` arguments; only box mode sets any.
copy_opts=()
target_url=""
file_cache=""
if [[ -n "${KASHA_BOX_URL:-}" || -n "${KASHA_TOKEN:-}" ]]; then
  if [[ -z "${KASHA_BOX_URL:-}" || -z "${KASHA_TOKEN:-}" ]]; then
    echo "::error::Box push needs both KASHA_BOX_URL and KASHA_TOKEN." >&2
    exit 1
  fi
  if [[ -z "${KASHA_FLAKE:-}" || -z "${KASHA_BIN:-}" ]] \
    || [[ -n "$paths_file" && ( -z "${KASHA_GEN:-}" || -z "${KASHA_BRANCH:-}" || -z "${KASHA_ATTR:-}" ) ]]; then
    echo "::error::Box push needs manifest emission (KASHA_FLAKE, KASHA_BIN; KASHA_GEN, KASHA_BRANCH, KASHA_ATTR with --paths-file): without a manifest the box never mirrors the paths up." >&2
    exit 1
  fi
  target_url="$KASHA_BOX_URL"
  # netrc matches the bare host name: drop the scheme, then path or query, then port.
  # shortcut: a bracketed IPv6 host is cut at its first colon; parse brackets if a box needs one.
  box_host="${KASHA_BOX_URL#*://}"
  box_host="${box_host%%[/?]*}"
  box_host="${box_host%%:*}"
  netrc="$workdir/netrc"
  (
    umask 077
    printf 'machine %s login nix password %s\n' "$box_host" "$KASHA_TOKEN" > "$netrc"
  )
  copy_opts=(--option netrc-file "$netrc")
elif [[ -z "${CACHE_S3_URL:-}" ]]; then
  echo "CACHE_S3_URL not set — skipping remote push."
elif [[ "$CACHE_S3_URL" == http://* || "$CACHE_S3_URL" == https://* ]]; then
  # An http(s):// binary cache is read-only; `nix copy --to` cannot upload to it
  # (Determinate Nix segfaults instead of erroring). The push target must be a
  # writable store such as s3://bucket?region=…&endpoint=… — this is usually the
  # value that lived in the old CI CACHE_URL secret, NOT the https pull URL.
  echo "::error::CACHE_S3_URL is '${CACHE_S3_URL}', which looks like a read-only pull URL." >&2
  echo "::error::Set cache-s3-url to the writable s3:// push target (e.g. s3://bucket?region=…&endpoint=…)." >&2
  exit 1
elif [[ "$CACHE_S3_URL" == *\?* && "&${CACHE_S3_URL#*\?}&" == *"&auth=gcp&"* ]]; then
  if [[ -z "${KASHA_BIN:-}" ]]; then
    echo "::error::CACHE_S3_URL has auth=gcp, which needs KASHA_BIN to upload: Nix's S3 store cannot send a bearer token." >&2
    exit 1
  fi
  target_url="$CACHE_S3_URL"
  file_cache="$workdir/cache"
elif [[ -z "${AWS_ACCESS_KEY_ID:-}" || -z "${AWS_SECRET_ACCESS_KEY:-}" ]]; then
  echo "::warning::Remote cache push skipped — AWS credentials are not set." >&2
else
  target_url="$CACHE_S3_URL"
fi

if [[ -n "$target_url" ]]; then
  # `compression` is a BinaryCacheStore setting, so it travels only as a URL query parameter —
  # `--option compression zstd` is silently ignored. Applied to the push URL alone: `kasha emit`
  # below takes the plain URL, since store settings mean nothing to a manifest PUT.
  push_url="${file_cache:+file://$file_cache}"
  push_url="${push_url:-$target_url}"
  store_params="${CACHE_STORE_PARAMS-compression=zstd&compression-level=6}"
  if [[ -n "$store_params" ]]; then
    case "$push_url" in
      *compression=*) ;;
      *\?*) push_url="$push_url&$store_params" ;;
      *) push_url="$push_url?$store_params" ;;
    esac
  fi
  echo "Pushing ${#store_paths[@]} path(s) to ${push_url}…"
  # The `+` guard: bash 3.2 (macOS) treats an empty array as unbound under `set -u`.
  nix copy ${copy_opts[@]+"${copy_opts[@]}"} --to "$push_url" "${store_paths[@]}"
  if [[ -n "$file_cache" ]]; then
    echo "Uploading ${file_cache} to ${target_url}…"
    "$KASHA_BIN" upload --from "$file_cache" --to "$target_url"
  fi
  pushed=1
fi

# ── Publish kasha generation manifests ─────────────────────────────────────
# Only after a successful push, and only when configured (KASHA_FLAKE +
# KASHA_BIN). A NAR in the remote cache without a roots/<flake>/<gen>.json is
# invisible to the box's mirror-down, and one on a box without it is never
# mirrored up, so the push would be wasted. A v3
# manifest lists the full closure that was pushed — the box mirrors exactly
# those paths, it never expands or realizes anything itself.
if [[ "${pushed:-}" == 1 && -n "${KASHA_FLAKE:-}" && -n "${KASHA_BIN:-}" ]]; then
  sanitize() { printf '%s' "$1" | tr -c 'A-Za-z0-9_.-' '-'; }
  # A box takes the manifest at <base>/roots/…, so its URL loses any query;
  # an s3:// URL keeps its query, which carries the endpoint and region.
  emit_url="$target_url"
  [[ -n "${KASHA_BOX_URL:-}" ]] && emit_url="${target_url%%\?*}"
  emit_manifest() { # $1=gen id, $2=branch, $3=attr; stdin=closure paths
    "$KASHA_BIN" emit --flake "$KASHA_FLAKE" --gen "$1" --branch "$2" --attr "$3" \
      --to "$emit_url" > /dev/null
  }

  if [[ -n "$paths_file" ]]; then
    # --paths-file mode (CI): the caller owns the provenance fields; the pushed
    # path list is the closure.
    if [[ -n "${KASHA_GEN:-}" && -n "${KASHA_BRANCH:-}" && -n "${KASHA_ATTR:-}" ]]; then
      echo "Emitting manifest ${KASHA_FLAKE}/${KASHA_GEN}…"
      emit_manifest "$KASHA_GEN" "$KASHA_BRANCH" "$KASHA_ATTR" < "$paths"
    else
      echo "::warning::kasha emit skipped — KASHA_GEN, KASHA_BRANCH and KASHA_ATTR are required in --paths-file mode." >&2
    fi
  else
    # attrs mode (local): one manifest per attr, keyed by commit provenance.
    # Idempotent on re-run; ref + the manifest's embedded timestamp are the GC
    # handles. A dirty worktree is non-reproducible, so it is marked as such.
    ref="$(sanitize "$(git rev-parse --abbrev-ref HEAD 2>/dev/null || echo HEAD)")"
    sha="$(git rev-parse --short HEAD 2>/dev/null || echo unknown)"
    dirty=""
    git diff --quiet 2>/dev/null && git diff --cached --quiet 2>/dev/null || dirty="-dirty"
    attr_index=0
    for attr in "${attrs[@]}"; do
      attr_index=$((attr_index + 1))
      # This attr's closure minus whatever failed the validity check above.
      closure="$workdir/closure-${attr_index}.txt"
      comm -12 "$workdir/attr-${attr_index}.txt" "$paths" > "$closure"
      if [[ ! -s "$closure" ]]; then
        echo "::warning::kasha emit skipped for '${attr}' — no valid store paths." >&2
        continue
      fi
      gen="${ref}-${sha}${dirty}-$(sanitize "$attr")"
      echo "Emitting manifest ${KASHA_FLAKE}/${gen}…"
      # `-dirty` rides along in the branch too: kasha's retention gives the
      # literal branch `main` the long tier (keep 5 / 4wk), so an unreproducible
      # local push would otherwise displace reviewed main history.
      emit_manifest "$gen" "${ref}${dirty}" "$attr" < "$closure"
    done
  fi
fi
