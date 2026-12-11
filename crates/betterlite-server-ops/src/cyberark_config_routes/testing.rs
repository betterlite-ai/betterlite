#![cfg(any(test, feature = "testing"))]

use super::{
    state::{CyberArkControl, CyberArkState, Runtime},
    store::CyberArkStore,
};
use crate::db_settings_reload::ports::SecretManagerSelection;
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::{auxiliary_repository::repository::TableError, stored_cipher::DbCipher};
use betterlite_secret_managers::{
    cyberark::CyberArkSecretManager,
    secret_read_dispatch::{
        conjur_http::ConjurHttpTransport,
        http_transport::{ExchangeFuture, HttpError, HttpExchange, HttpRequest, HttpResponse},
    },
    secret_types::KeyManagementSystem,
};
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, diagnostics::TracingDiagnostics,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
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
        atomic::{AtomicBool, AtomicU16, Ordering},
    },
};
use tokio::time::Instant;

// Some(Null) is an existing row; audit action selection must not confuse it with no row.
#[derive(Default)]
pub struct Store {
    pub row: Mutex<Option<JsonValue>>,
    pub fail: AtomicBool,
}

#[async_trait]
impl ConfigOverrideStore for Store {
    async fn upsert_config_override(
        &self,
        config_type: &str,
        config_value: &str,
    ) -> Result<(), ConfigOverrideStoreError> {
        assert_eq!(config_type, "cyberark");
        if self.fail.load(Ordering::SeqCst) {
            return Err(ConfigOverrideStoreError::Table(TableError::MissingRow));
        }
        *self.row.lock().unwrap() = Some(serde_json::from_str(config_value).unwrap());
        Ok(())
    }
}

#[async_trait]
impl CyberArkStore for Store {
    async fn fetch(&self) -> Result<Option<JsonValue>, TableError> {
        Ok(self.row.lock().unwrap().clone())
    }
    async fn remove(&self) -> Result<bool, TableError> {
        Ok(self.row.lock().unwrap().take().is_some())
    }
}

#[derive(Default)]
pub struct Audit(pub Mutex<Vec<AuditLogRecord>>);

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

// The auth route answers with a token JSON, every other route with an empty object.
pub struct Exchange {
    pub calls: Mutex<Vec<HttpRequest>>,
    pub auth_status: AtomicU16,
    pub status: AtomicU16,
}

impl HttpExchange for Exchange {
    fn send(&self, request: HttpRequest) -> ExchangeFuture<'_> {
        let authenticate = request.url.ends_with("/authenticate");
        self.calls.lock().unwrap().push(request);
        Box::pin(async move {
            let status = if authenticate {
                self.auth_status.load(Ordering::SeqCst)
            } else {
                self.status.load(Ordering::SeqCst)
            };
            if status == 0 {
                return Err(HttpError::Timeout);
            }
            let body = if authenticate {
                b"{\"protected\":\"abc\"}".to_vec()
            } else {
                b"{}".to_vec()
            };
            Ok(HttpResponse { status, body })
        })
    }
    fn send_blocking(&self, _request: HttpRequest) -> Result<HttpResponse, HttpError> {
        Err(HttpError::BlockingInAsyncRuntime)
    }
}

pub struct Control {
    pub client: Option<Arc<CyberArkSecretManager<ConjurHttpTransport>>>,
    pub exchange: Arc<Exchange>,
    pub initializations: Arc<Mutex<Vec<EnvironmentSnapshot>>>,
    pub active: Option<KeyManagementSystem>,
}

impl SecretManagerSelection for Control {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        self.active
    }
    fn drop_active_manager(&mut self) {
        self.client = None;
        self.active = None;
    }
    fn initialize(
        &mut self,
        kind: KeyManagementSystem,
        environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        self.initializations
            .lock()
            .unwrap()
            .push(environment.clone());
        if kind == KeyManagementSystem::HashicorpVault {
            self.active = Some(kind);
            return Ok(());
        }
        let client = CyberArkSecretManager::new(
            &environment.values,
            ConjurHttpTransport {
                exchange: Arc::<Exchange>::clone(&self.exchange),
            },
            Arc::new(Instant::now),
        )
        .map_err(|_| SecretManagerInitError {
            message: "sensitive initialization detail".to_owned(),
        })?;
        self.client = Some(Arc::new(client));
        self.active = Some(kind);
        Ok(())
    }
}

impl CyberArkControl for Control {
    fn cyberark_client(&self) -> Option<Arc<CyberArkSecretManager<ConjurHttpTransport>>> {
        self.client.as_ref().map(Arc::clone)
    }
}

pub fn cipher(key: Option<&str>) -> Arc<DbCipher> {
    Arc::new(DbCipher {
        settings: CipherSettings {
            signing_key: key.map(SecretString::from),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    })
}

pub struct Fixture {
    pub state: CyberArkState,
    pub store: Arc<Store>,
    pub audit: Arc<Audit>,
    pub exchange: Arc<Exchange>,
    pub initializations: Arc<Mutex<Vec<EnvironmentSnapshot>>>,
}

impl Fixture {
    pub fn new() -> Self {
        Self::seeded(
            BTreeMap::from([
                ("CYBERARK_API_BASE".to_owned(), "https://conjur".to_owned()),
                ("CYBERARK_API_KEY".to_owned(), "boot-secret".to_owned()),
                ("CYBERARK_ACCOUNT".to_owned(), "boot-account".to_owned()),
                ("CYBERARK_USERNAME".to_owned(), "boot-user".to_owned()),
            ]),
            None,
        )
    }

    pub fn seeded(boot: BTreeMap<String, String>, manager: Option<KeyManagementSystem>) -> Self {
        let store = Arc::new(Store::default());
        let audit = Arc::new(Audit::default());
        let exchange = Arc::new(Exchange {
            calls: Mutex::new(Vec::new()),
            auth_status: AtomicU16::new(200),
            status: AtomicU16::new(200),
        });
        let initializations = Arc::new(Mutex::new(Vec::new()));
        let mut control = Control {
            client: None,
            exchange: Arc::<Exchange>::clone(&exchange),
            initializations: Arc::<Mutex<Vec<EnvironmentSnapshot>>>::clone(&initializations),
            active: None,
        };
        if manager == Some(KeyManagementSystem::Cyberark)
            && let Ok(client) = CyberArkSecretManager::new(
                &boot,
                ConjurHttpTransport {
                    exchange: Arc::<Exchange>::clone(&exchange),
                },
                Arc::new(Instant::now),
            )
        {
            control.client = Some(Arc::new(client));
            control.active = Some(KeyManagementSystem::Cyberark);
        } else if manager == Some(KeyManagementSystem::HashicorpVault) {
            control.active = Some(KeyManagementSystem::HashicorpVault);
        }
        let state = CyberArkState {
            database: Some(Arc::<Store>::clone(&store)),
            cipher: cipher(Some("test-master-key")),
            runtime: Arc::new(Mutex::new(Runtime {
                environment: RuntimeEnvironment {
                    boot,
                    overlay: BTreeMap::new(),
                },
                marker: OverrideRuntimeState::default(),
                control: Box::new(control),
            })),
            exchange: Arc::<Exchange>::clone(&exchange),
            audit: Arc::<Audit>::clone(&audit),
        };
        Self {
            state,
            store,
            audit,
            exchange,
            initializations,
        }
    }

    pub fn values(&self) -> BTreeMap<String, String> {
        let Self { state, .. } = self;
        state.runtime.lock().unwrap().environment.snapshot().values
    }
}
