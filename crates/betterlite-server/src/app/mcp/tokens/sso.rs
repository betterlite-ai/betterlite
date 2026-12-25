use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_mcp::outbound_credentials::resolver::{Collaborators, UpstreamCredentialProvider};
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;
use betterlite_mcp::sso_assertions::read::{AssertionStoreUnavailable, SsoAssertionStore};
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{OsNonces, StoredCipher};
use betterlite_server_mcp::mcp::outbound_credentials::SystemWallClock;
use betterlite_server_mcp::mcp::outbound_credentials::refresh_store::InProcessRefreshCoordinator;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::client_config::{
    SsoClientConfig, SsoClientSource,
};
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::refresher::AssertionRefresher;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::store::{
    CoordinatorFactory, DEFAULT_EXPIRY_SKEW, RefreshingAssertionStore, RenewalCoordinator,
    RenewalUnavailable,
};
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::transport::{
    GrantPostTransport, HttpGrantFormPost,
};

use super::per_user::{PerUserStore, ResolverTokens};
use super::redis::UserKeyRedis;
use crate::app::mcp::core::McpCore;
use crate::app::mcp::core::settings::McpSettings;
use crate::state::shared::Shared;

// LiteLLM's _DEFAULT_TIMEOUT on the cached MCP httpx client the refresh POST goes through
const REFRESH_DEADLINE: Duration = Duration::from_secs(600);

// DbSSOAssertionStore(): the rows are None without a database, so every read is a miss
pub type DbAssertions = DbSsoAssertionStore<PostgresAssertionRows>;

// LiteLLM's default_sso_assertion_store: the stored assertion, renewed when it is near expiry
pub type SsoAssertions = RefreshingAssertionStore<
    SharedAssertions,
    GrantPostTransport<HttpGrantFormPost>,
    SettingsSsoClient,
    DbAssertions,
    UserKeyRedis,
>;

// sso_client_config over the GENERIC_* values McpSettings read once from the environment
pub struct SettingsSsoClient {
    pub settings: Arc<McpSettings>,
}

impl SsoClientSource for SettingsSsoClient {
    fn client(&self) -> Option<SsoClientConfig> {
        self.settings.sso_client.clone()
    }
}

// the renewal elects across replicas once user_api_key_cache has its Redis tier, and in process before that
impl CoordinatorFactory for UserKeyRedis {
    fn coordinator(&self) -> Option<RenewalCoordinator> {
        self.refresh_coordinator()
    }
}

// LiteLLM hands the refreshing store db_store and its fetch_uncached, so the cached read and the renewal share one store
pub struct SharedAssertions {
    pub store: Arc<DbAssertions>,
}

impl SsoAssertionStore for SharedAssertions {
    async fn fetch(
        &self,
        user_id: &str,
    ) -> Result<Option<SsoIdentityAssertion>, AssertionStoreUnavailable> {
        SsoAssertionStore::fetch(self.store.as_ref(), user_id).await
    }
}

// the refresher posts over the proxy client, and the store keeps McpCore's one assertion cache
#[must_use]
pub fn sso_assertions(core: &McpCore, shared: &Shared, redis: &UserKeyRedis) -> SsoAssertions {
    let store = Arc::new(DbSsoAssertionStore {
        rows: shared
            .db
            .as_deref()
            .map(|db| PostgresAssertionRows { store: db.clone() }),
        cipher: StoredCipher {
            settings: core.registry.parts.cipher.settings.clone(),
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
        cache: Arc::clone(&core.sso_assertions),
        config_declares_id_jag: core.config_declares_id_jag,
    });
    let post = HttpGrantFormPost {
        client: Arc::new(shared.http.clone()),
        deadline: REFRESH_DEADLINE,
    };
    RefreshingAssertionStore {
        inner: SharedAssertions {
            store: Arc::clone(&store),
        },
        refresher: AssertionRefresher {
            transport: GrantPostTransport { post },
            client_source: SettingsSsoClient {
                settings: Arc::clone(&core.settings),
            },
            access: Arc::clone(&store),
        },
        access: store,
        factory: redis.clone(),
        in_process: Arc::new(InProcessRefreshCoordinator::<(), RenewalUnavailable>::default()),
        distributed: Mutex::new(None),
        skew: DEFAULT_EXPIRY_SKEW,
        clock: Arc::new(SystemWallClock),
    }
}

// MCPServerManager's cred_provider: the lazy per-user store and the refreshing assertion store as its defaults
#[must_use]
pub fn credential_resolver(
    per_user: &Arc<PerUserStore>,
    assertions: &Arc<SsoAssertions>,
) -> UpstreamCredentialProvider {
    let collaborators = Collaborators::default()
        .with_oauth_token_store(Arc::new(ResolverTokens {
            store: Arc::clone(per_user),
        }))
        .with_sso_assertion_store(Arc::<SsoAssertions>::clone(assertions));
    UpstreamCredentialProvider { collaborators }
}
