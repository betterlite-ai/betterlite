use crate::OracleError;
use crate::runner::config::database_document;
use crate::websocket_driver::{
    TokioClock,
    provider::{ProviderHandle, start},
};
use crate::websocket_oracle::{WebSocketBounds, WebSocketCase};
use betterlite_postgres_fixture::connection::PostgresFixture;
use secrecy::ExposeSecret as _;
use std::fs;
use std::mem;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[path = "providers/tests.rs"]
mod tests;

pub(super) struct Providers {
    pub(super) first: ProviderHandle,
    pub(super) next: Option<ProviderHandle>,
    pub(super) script: WebSocketCase,
}

impl Providers {
    pub(super) async fn prepare(
        case: &WebSocketCase,
        bounds: &WebSocketBounds,
    ) -> Result<Self, OracleError> {
        let mut script = case.clone();
        // Both frame lists have gone through B901's byte and count checks.
        if !script.input.frames.is_empty() {
            script.frames = mem::take(&mut script.input.frames);
        }
        let open = || start(script.clone(), bounds.limits, bounds.settings, &TokioClock);
        let first = open().await?;
        let next = if case.followup_path.is_some() {
            Some(open().await?)
        } else {
            None
        };
        Ok(Self {
            first,
            next,
            script,
        })
    }

    pub(super) fn config_path(
        &self,
        root: &Path,
        secure: SocketAddr,
        upstream: &str,
        db: Option<&PostgresFixture>,
    ) -> Result<PathBuf, OracleError> {
        let template = if self.script.config.is_empty() {
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/fixtures/websocket-oracle/default.yaml"
            ))
        } else {
            &self.script.config
        };
        // Deployments accept HTTP bases and derive the WebSocket scheme during provider setup.
        let plain = format!("http://{}", self.first.address);
        let mut config = template
            .replace("__WEBSOCKET_PROVIDER__", &plain)
            .replace("__HTTP_PROVIDER__", &plain)
            .replace("__HTTPS_PROVIDER__", &format!("https://{secure}"))
            .replace("{{upstream}}", upstream);
        if let Some(next) = &self.next {
            config = config.replace("__NEXT_PROVIDER__", &format!("http://{}", next.address));
        }
        if let Some(database) = db {
            config = database_document(&config, database.options.url.expose_secret())?;
        }
        let path = root.join("config.yaml");
        fs::write(&path, config).map_err(|source| OracleError::Filesystem {
            path: path.clone(),
            source,
        })?;
        Ok(path)
    }
}
