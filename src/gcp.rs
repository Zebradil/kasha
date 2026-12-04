//! OAuth access tokens from Google Application Default Credentials, for a
//! remote selected with `auth=gcp` (ADR-0017). `google-cloud-auth` resolves the
//! credential (metadata server, `external_account`, `authorized_user`, service
//! account key) and refreshes the token ahead of expiry.

use anyhow::{Context, Result};
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder};
use std::time::Duration;

use crate::remote::TokenSource;

/// Cap on one token fetch. A cached token returns at once; only a refresh
/// waits, and an unreachable metadata server must not hold a caller (a
/// pull-through lookup slot, say) for the OS connect timeout.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Adc {
    // Fields drop in declaration order: `creds` aborts its refresh task while
    // `rt`, which owns that task and runs it on its worker, still exists.
    creds: AccessTokenCredentials,
    rt: tokio::runtime::Runtime,
}

impl Adc {
    pub fn new() -> Result<Self> {
        // The crate is built without its aws-lc-rs default; ureq already ships
        // ring. Err means a provider is installed already, which is fine.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("gcp-auth")
            .enable_all()
            .build()
            .context("token runtime")?;
        // The token cache spawns its refresh task when built.
        let creds = {
            let _guard = rt.enter();
            Builder::default()
                .build_access_token_credentials()
                .context("Google Application Default Credentials")?
        };
        Ok(Self { creds, rt })
    }
}

impl TokenSource for Adc {
    fn token(&self) -> Result<String> {
        let t = self
            .rt
            // Built inside the runtime: a timeout registers its timer when created.
            .block_on(async {
                tokio::time::timeout(TOKEN_TIMEOUT, self.creds.access_token()).await
            })
            .context("Google access token: timed out")?
            .context("Google access token")?;
        Ok(t.token)
    }
}
