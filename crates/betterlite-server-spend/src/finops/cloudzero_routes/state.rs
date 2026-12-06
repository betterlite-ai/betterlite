use std::sync::Arc;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_http::proxy::ProxiedClient;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use jiff::tz::TimeZoneDatabase;

use super::backend::CloudZeroBackend;
use super::database::DatabaseCloudZeroBackend;
use super::transport::{ProxiedBillingTransport, SystemClock};

// None is LiteLLM's prisma_client being unset: every route answers with the database error.
#[derive(Clone)]
pub struct CloudZeroRoutesState {
    pub backend: Option<Arc<dyn CloudZeroBackend>>,
}

impl CloudZeroRoutesState {
    // The production wiring behind betterlite's one pooled client and the shared stored cipher.
    #[must_use]
    pub fn proxied(
        store: Arc<PostgresStore>,
        availability: Availability,
        cipher: CipherSettings,
        http: Arc<ProxiedClient>,
        environment: Arc<dyn EnvironmentLookup>,
    ) -> Self {
        let backend = DatabaseCloudZeroBackend {
            store,
            availability,
            cipher: Arc::new(DbCipher {
                settings: cipher,
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            }),
            environment,
            timezone_database: TimeZoneDatabase::from_env(),
            transport: ProxiedBillingTransport { client: http },
            clock: SystemClock,
        };
        Self {
            backend: Some(Arc::new(backend)),
        }
    }
}
