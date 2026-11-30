# A library resolves cloud credentials; the transport stays hand-written

kasha talks to its remote cache through `rusty-s3` presigning and ureq, with no cloud SDK. Remotes on Google Cloud
Storage should not need HMAC keys: workload identity federation (GitHub OIDC), the GCE metadata server and
identity-metadata-server hand out OAuth access tokens, and GCS's XML API accepts them as `Authorization: Bearer`.

**Decision.** A remote URL with `auth=gcp` sends plain, unsigned URLs with a bearer token instead of SigV4 presigned
URLs. The token comes from `google-cloud-auth`, Google's Rust crate, which implements Application Default Credentials:
`GOOGLE_APPLICATION_CREDENTIALS`, the gcloud well-known file and the metadata server; service account keys,
`authorized_user`, `external_account` (file, URL and executable sources, service account impersonation). It caches the
token and refreshes it ahead of expiry.

- **Transport unchanged.** Requests, retries and timeouts stay kasha's own; the crate only mints tokens. Without
  `auth=gcp` nothing changes.
- **Async behind a sync seam.** The crate runs on tokio. kasha keeps one runtime with a single worker thread for it
  (`src/gcp.rs`) and calls it through the sync `TokenSource` trait, which tests replace with a fake.
- **No aws-lc.** The crate is built without default features and kasha installs the `ring` rustls provider it already
  ships through ureq, so the static musl build needs no new C toolchain.
- **Explicit mode.** The mode is named in the URL, next to `endpoint` and `region`, rather than inferred from missing
  `AWS_*` variables, so a missing secret fails loudly instead of switching modes.

**Consequence.** About 120 more crates in `Cargo.lock` (many are other platforms' and never build on Linux), and the
darwin binary grows from 7.3 MiB to 10.9 MiB. Google tracks the credential formats; kasha does not.

Considered: writing the token flows in kasha (rejected: metadata server plus a static token covers hosts but leaves CI
tokens unrefreshed, and full ADC is a few hundred lines of security-sensitive code to maintain); `gcp_auth` (rejected:
no `external_account`, so no GitHub workload identity federation); a token command such as
`gcloud auth print-access-token` (rejected: needs gcloud next to the binary); a GCS or AWS SDK for the transport
(rejected: the transport works, and an SDK would replace it for no gain).
