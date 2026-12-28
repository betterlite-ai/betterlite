#![cfg(test)]
use super::super::{
    decode::SearchKind,
    reload::{Reloads, SearchReload as _},
};
use crate::db_settings_reload::{
    SettingsReloader,
    ports::{
        ConfigReadError, OverrideReadError, SecretManagerSelection, SettingsRows,
        WebsearchInterception,
    },
};
use async_trait::async_trait;
use betterlite_config::sections::{settings::JsonValue, websearch_request_hooks::Settings};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::DEFAULT_QUERY_TIMEOUT;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, diagnostics::TracingDiagnostics,
};
use betterlite_server_management::{
    config_override_support::{
        environment::{EnvironmentSnapshot, RuntimeEnvironment},
        models::OverrideKind,
        state::{OverrideRuntimeState, SecretManagerInitError},
    },
    db_row_decrypt::warnings::Warnings,
};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Mutex;

#[derive(Default)]
struct Ports {
    reads: AtomicUsize,
    unexpected: Arc<AtomicUsize>,
}
#[async_trait]
impl SettingsRows for Ports {
    async fn litellm_settings(&self) -> Result<Option<JsonValue>, ConfigReadError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
    async fn config_override(
        &self,
        _kind: OverrideKind,
    ) -> Result<Option<JsonValue>, OverrideReadError> {
        panic!("search reloads do not load secret managers")
    }
}
impl WebsearchInterception for Ports {
    fn is_registered(&self) -> bool {
        false
    }
    fn apply(&self, _params: Option<&Settings>) {
        panic!("absent rows cannot alter callbacks")
    }
}
impl SecretManagerSelection for Ports {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        None
    }
    fn drop_active_manager(&mut self) {
        panic!("search reloads do not alter secret managers")
    }
    fn initialize(
        &mut self,
        _kind: KeyManagementSystem,
        _environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        self.unexpected.fetch_add(1, Ordering::SeqCst);
        Err(SecretManagerInitError {
            message: "search reloads do not initialize secret managers".to_owned(),
        })
    }
}
#[tokio::test]
async fn adapter_invokes_b8383() {
    let ports = Arc::new(Ports::default());
    let reload = Reloads::<()> {
        reloader: Mutex::new(SettingsReloader {
            cipher: Arc::new(DbCipher {
                settings: CipherSettings {
                    signing_key: None,
                    algorithm: Algorithm::XSalsa20Poly1305,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            }),
            environment: RuntimeEnvironment::default(),
            control: Box::new(Ports {
                reads: AtomicUsize::new(0),
                unexpected: Arc::clone(&ports.unexpected),
            }),
            warnings: Arc::new(Warnings::default()),
            state: OverrideRuntimeState::default(),
            reconnect: None,
            last_websearch: None,
            last_semantic_filter: None,
            semantic_readiness_timeout: DEFAULT_QUERY_TIMEOUT,
        }),
        rows: Arc::<Ports>::clone(&ports),
        filter: None,
        router: None,
        websearch: Arc::<Ports>::clone(&ports),
    };
    reload.reload(SearchKind::Semantic).await.unwrap();
    assert_eq!(ports.reads.load(Ordering::SeqCst), 1);
    reload.reload(SearchKind::WebSearch).await.unwrap();
    assert_eq!(ports.reads.load(Ordering::SeqCst), 2);
    reload.reload(SearchKind::ToolSearch).await.unwrap();
    assert_eq!(ports.reads.load(Ordering::SeqCst), 2);
    assert_eq!(ports.unexpected.load(Ordering::SeqCst), 0);
}
