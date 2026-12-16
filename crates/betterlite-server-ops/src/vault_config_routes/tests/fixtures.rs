#![cfg(test)]

use super::super::{
    state::{Runtime, VaultControl, VaultState},
    store::VaultStore,
};
use crate::db_settings_reload::ports::SecretManagerSelection;
use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::{auxiliary_repository::repository::TableError, stored_cipher::DbCipher};
use betterlite_secret_managers::{
    secret_read_dispatch::{
        http_transport::{
            ExchangeFuture, HttpError, HttpExchange, HttpRequest, HttpResponse, TlsVerification,
        },
        vault_http::VaultHttpTransport,
    },
    secret_types::KeyManagementSystem,
    vault::HashicorpSecretManager,
};
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, diagnostics::TracingDiagnostics,
};
use betterlite_server_base::{
    audit_events::record::AuditLogRecord, auth_context::testing::master_caller,
};
use betterlite_server_management::{
    audit::service::AuditSubmission,
    config_override_support::{
        audit::ConfigOverrideAudit,
        environment::{EnvironmentSnapshot, RuntimeEnvironment},
        persist::{ConfigOverrideStore, ConfigOverrideStoreError},
        state::{OverrideRuntimeState, SecretManagerInitError},
    },
};
use chrono::{DateTime, FixedOffset};
use secrecy::SecretString;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
};
use tokio::time::Instant;
use tower::ServiceExt as _;

#[derive(Default)]
pub(crate) struct Store {
    pub row: Mutex<Option<JsonValue>>,
}
#[async_trait]
impl ConfigOverrideStore for Store {
    async fn upsert_config_override(
        &self,
        config_type: &str,
        config_value: &str,
    ) -> Result<(), ConfigOverrideStoreError> {
        if config_type != "hashicorp_vault" {
            return Err(ConfigOverrideStoreError::Table(TableError::MissingRow));
        }
        *self.row.lock().unwrap() = Some(serde_json::from_str(config_value).unwrap());
        Ok(())
    }
}
#[async_trait]
impl VaultStore for Store {
    async fn read(&self) -> Result<Option<JsonValue>, TableError> {
        Ok(self.row.lock().unwrap().clone())
    }
    async fn delete(&self) -> Result<bool, TableError> {
        Ok(self.row.lock().unwrap().take().is_some())
    }
}
#[derive(Default)]
pub(crate) struct Audit(pub Mutex<Vec<AuditLogRecord>>);
impl ConfigOverrideAudit for Audit {
    fn new_record_id(&self) -> String {
        "audit-id".to_owned()
    }
    fn record_time(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap()
    }
    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        self.0.lock().unwrap().push(record);
        AuditSubmission::Accepted
    }
}
pub(crate) struct Exchange {
    pub calls: Mutex<Vec<HttpRequest>>,
    pub status: AtomicU16,
}
impl HttpExchange for Exchange {
    fn send(&self, request: HttpRequest) -> ExchangeFuture<'_> {
        self.calls.lock().unwrap().push(request);
        Box::pin(async {
            let status = self.status.load(Ordering::SeqCst);
            if status == 0 {
                return Err(HttpError::Timeout);
            }
            Ok(HttpResponse {
                status,
                body: b"{}".to_vec(),
            })
        })
    }
    fn send_blocking(&self, _request: HttpRequest) -> Result<HttpResponse, HttpError> {
        Err(HttpError::BlockingInAsyncRuntime)
    }
}
pub(crate) struct Control {
    pub client: Option<Arc<HashicorpSecretManager<VaultHttpTransport>>>,
    pub exchange: Arc<Exchange>,
}
impl SecretManagerSelection for Control {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        self.client
            .as_ref()
            .map(|_| KeyManagementSystem::HashicorpVault)
    }
    fn drop_active_manager(&mut self) {
        self.client = None;
    }
    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        if kind != KeyManagementSystem::HashicorpVault {
            return Err(SecretManagerInitError {
                message: "unexpected manager".to_owned(),
            });
        }
        let transport = VaultHttpTransport {
            exchange: Arc::<Exchange>::clone(&self.exchange),
            tls: TlsVerification::Enabled,
        };
        let client =
            HashicorpSecretManager::new(&environment.values, transport, Arc::new(Instant::now))
                .map_err(|source| SecretManagerInitError {
                    message: format!("secret initialization detail: {source}"),
                })?;
        self.client = Some(Arc::new(client));
        Ok(())
    }
}
impl VaultControl for Control {
    fn vault_client(&self) -> Option<Arc<HashicorpSecretManager<VaultHttpTransport>>> {
        self.client.as_ref().map(Arc::clone)
    }
}
pub(crate) struct Fixture {
    pub state: VaultState,
    pub store: Arc<Store>,
    pub audit: Arc<Audit>,
    pub exchange: Arc<Exchange>,
}
impl Fixture {
    pub(crate) fn new() -> Self {
        let store = Arc::new(Store::default());
        let audit = Arc::new(Audit::default());
        let exchange = Arc::new(Exchange {
            calls: Mutex::new(Vec::new()),
            status: AtomicU16::new(200),
        });
        let runtime = Runtime {
            environment: RuntimeEnvironment::default(),
            marker: OverrideRuntimeState::default(),
            control: Box::new(Control {
                client: None,
                exchange: Arc::clone(&exchange),
            }),
        };
        let cipher = DbCipher {
            settings: CipherSettings {
                signing_key: Some(SecretString::from("vault-test-key")),
                algorithm: Algorithm::XSalsa20Poly1305,
            },
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        };
        let state = VaultState {
            database: Some(Arc::<Store>::clone(&store)),
            cipher: Arc::new(cipher),
            runtime: Arc::new(Mutex::new(runtime)),
            exchange: Arc::<Exchange>::clone(&exchange),
            tls: TlsVerification::Enabled,
            audit: Arc::<Audit>::clone(&audit),
        };
        Self {
            state,
            store,
            audit,
            exchange,
        }
    }
    pub(crate) fn seed_environment(&self) {
        let mut runtime = self.state.runtime.lock().unwrap();
        runtime.environment.boot = BTreeMap::from([
            ("HCP_VAULT_ADDR".to_owned(), "https://boot".to_owned()),
            ("HCP_VAULT_TOKEN".to_owned(), "boot-token".to_owned()),
            ("UNRELATED".to_owned(), "keep".to_owned()),
        ]);
    }
    pub(crate) fn values(&self) -> BTreeMap<String, String> {
        let runtime = self.state.runtime.lock().unwrap();
        runtime.environment.snapshot().values
    }
}
pub(crate) async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, JsonValue) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("litellm-changed-by", "operator")
                .extension(master_caller())
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let reply: JsonValue = serde_json::from_slice(&bytes).unwrap();
    if status == 200 && method != "GET" {
        assert_eq!(reply["status"], "success");
        assert!(reply["message"].as_str().unwrap().contains("Vault"));
    }
    (status, reply)
}
