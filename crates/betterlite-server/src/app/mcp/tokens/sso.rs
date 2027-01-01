mod tests;

use std::sync::{Arc, Mutex};

use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;
use betterlite_mcp::sso_assertions::read::{AssertionStoreUnavailable, SsoAssertionStore};
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use betterlite_secrets::secret_codec::{OsNonces, diagnostics::TracingDiagnostics};
use betterlite_server_mcp::mcp::outbound_credentials::{
    SystemWallClock,
    refresh_store::InProcessRefreshCoordinator,
    sso_assertion_refresher::{
        client_config::{SsoClientConfig, SsoClientSource},
        refresher::AssertionRefresher,
        store::{DEFAULT_EXPIRY_SKEW, RefreshingAssertionStore, RenewalUnavailable},
        transport::{GrantPostTransport, HttpGrantFormPost},
    },
};

use super::redis::Redis;
use crate::app::mcp::core::{McpCore, settings::McpSettings};
use crate::state::shared::Shared;

pub type Database = DbSsoAssertionStore<PostgresAssertionRows>;
pub type Assertions = RefreshingAssertionStore<
    SharedAssertions,
    GrantPostTransport<HttpGrantFormPost>,
    ClientSource,
    Database,
    Redis,
>;

pub struct SharedAssertions(Arc<Database>);

impl SsoAssertionStore for SharedAssertions {
    async fn fetch(
        &self,
        user_id: &str,
    ) -> Result<Option<SsoIdentityAssertion>, AssertionStoreUnavailable> {
        self.0.fetch(user_id).await
    }
}

pub struct ClientSource(Arc<McpSettings>);

impl SsoClientSource for ClientSource {
    fn client(&self) -> Option<SsoClientConfig> {
        // McpSettings already parsed GENERIC_* at config load. Keep the secret in SecretString.
        let config = self.0.sso_client.as_ref()?;
        Some(SsoClientConfig {
            token_endpoint: config.token_endpoint.clone(),
            client_id: config.client_id.clone(),
            client_secret: config.client_secret.clone(),
            auth_method: config.auth_method,
        })
    }
}

pub(super) fn build(core: &McpCore, shared: &Shared, redis: Redis) -> Arc<Assertions> {
    let access = Arc::new(DbSsoAssertionStore {
        rows: shared
            .db
            .as_deref()
            .cloned()
            .map(|store| PostgresAssertionRows { store }),
        cipher: DbCipher {
            settings: core.decryptor.cipher.settings.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
        cache: Arc::clone(&core.sso_assertions),
        config_declares_id_jag: core.config_declares_id_jag,
    });
    let post = HttpGrantFormPost {
        client: Arc::new(shared.http.clone()),
        deadline: shared.http.limits.read_timeout,
    };
    Arc::new(RefreshingAssertionStore {
        inner: SharedAssertions(Arc::clone(&access)),
        refresher: AssertionRefresher {
            transport: GrantPostTransport { post },
            client_source: ClientSource(Arc::clone(&core.settings)),
            access: Arc::clone(&access),
        },
        access,
        factory: redis,
        in_process: Arc::new(InProcessRefreshCoordinator::<(), RenewalUnavailable>::default()),
        distributed: Mutex::new(None),
        skew: DEFAULT_EXPIRY_SKEW,
        clock: Arc::new(SystemWallClock),
    })
}
