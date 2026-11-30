//! OAuth access tokens from Google Application Default Credentials, for a
//! remote selected with `auth=gcp` (ADR-0017). `google-cloud-auth` resolves the
//! credential (metadata server, `external_account`, `authorized_user`, service
//! account key) and refreshes the token ahead of expiry.

use anyhow::{Context, Result};
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder};

use crate::remote::TokenSource;

pub struct Adc {
    // Owns the background task that keeps the token cache fresh, so it must
    // outlive `creds`; a worker thread keeps that task running between calls.
    rt: tokio::runtime::Runtime,
    creds: AccessTokenCredentials,
}

impl Adc {
    pub fn new() -> Result<Self> {
        // The crate is built without its aws-lc-rs default; ureq already ships
        // ring. Err means a provider is installed already, which is fine.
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
        Ok(Self { rt, creds })
    }
}

impl TokenSource for Adc {
    fn token(&self) -> Result<String> {
        let t = self
            .rt
            .block_on(self.creds.access_token())
            .context("Google access token")?;
        Ok(t.token)
    }
}
