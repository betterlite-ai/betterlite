mod tests;

use std::future::ready;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use betterlite_auth::auth_invalidation::transport::{InvalidationTransport as _, PubSubTransport};
use betterlite_auth::auth_pubsub::endpoint::{AuthPubSub, RedisAuthPubSub};
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::server_reads::get_mcp_servers;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::store::{
    delete_user_credential, get_user_oauth_credential, store_user_credential,
};
use betterlite_db::mcp_user_credentials::types::{
    CredentialError, McpUserCredentialListItem, OAuthCredentialPayload, StoreOAuthCredential,
};
use betterlite_db::mcp_user_credentials::{
    list_server_user_credentials, list_user_oauth_credentials, store_user_oauth_credential,
};
use betterlite_db::oauth_token_resolution::invalidate_user_token_cache;
use betterlite_mcp::byok_token_exchange::ports::SinkError;
use betterlite_mcp::credential_contracts::byok_cache::ByokCredentialCache;
use betterlite_server_guardrails::failure_hook::ports::Clock;
use betterlite_server_management::management_effects::wrapper::SystemClock;
use betterlite_server_mcp::mcp::ops_scoping::ancillary::invalidate_byok;
use betterlite_server_mcp::mcp::outbound_credentials::PER_USER_TOKEN_KEY_PREFIX;
use betterlite_server_mcp::mcp_user_credential_routes::UserCredentialRoutesState;
use betterlite_server_mcp::mcp_user_credential_routes::ports::{
    ByokCredentialInvalidation, OAuthTokenCache, ServerBatchRead, UserCredentialStore,
};
use betterlite_server_mcp::mcp_user_credential_routes::router::routes as credential_routes;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::OnceCell;
use tokio::time::sleep;
use tokio_util::task::TaskTracker;

use super::Rows;
use crate::app::mcp::identity::Callers;
use crate::app::mcp::state::McpState;
use crate::app::mcp::tokens::per_user::Caches;
use crate::state::ServerState;

struct Store {
    rows: Arc<Rows>,
    clock: Arc<dyn Clock>,
}

#[async_trait]
impl UserCredentialStore for Store {
    async fn store_byok(
        &self,
        user_id: &str,
        server_id: &str,
        credential: &SecretString,
    ) -> Result<(), CredentialError> {
        let table = self.rows.table()?;
        let cipher = &self.rows.credentials.cipher;
        store_user_credential(
            &table,
            cipher,
            user_id,
            server_id,
            credential.expose_secret(),
        )
        .await
    }

    async fn store_oauth(&self, request: &StoreOAuthCredential<'_>) -> Result<(), CredentialError> {
        let table = self.rows.table()?;
        let now = DateTime::<Utc>::from(self.clock.now());
        store_user_oauth_credential(&table, &self.rows.credentials.cipher, request, now).await
    }

    async fn get_oauth(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> Result<Option<OAuthCredentialPayload>, CredentialError> {
        let table = self.rows.table()?;
        get_user_oauth_credential(&table, &self.rows.credentials.cipher, user_id, server_id).await
    }

    async fn delete(&self, user_id: &str, server_id: &str) -> Result<(), CredentialError> {
        delete_user_credential(&self.rows.table()?, user_id, server_id).await
    }

    async fn list_user_oauth(
        &self,
        user_id: &str,
    ) -> Result<Vec<OAuthCredentialPayload>, CredentialError> {
        let table = self.rows.table()?;
        list_user_oauth_credentials(&table, &self.rows.credentials.cipher, user_id).await
    }

    async fn list_server_credentials(
        &self,
        server_id: &str,
    ) -> Result<Vec<McpUserCredentialListItem>, CredentialError> {
        let table = self.rows.table()?;
        list_server_user_credentials(&table, &self.rows.credentials.cipher, server_id).await
    }
}

#[async_trait]
impl ServerBatchRead for Rows {
    async fn get_mcp_servers(
        &self,
        server_ids: &[String],
    ) -> Result<Vec<McpServerTable>, McpTableError> {
        get_mcp_servers(&self.table()?, &self.credentials.cipher, server_ids).await
    }
}

fn peer_transport<Endpoint: AuthPubSub + 'static>(
    endpoint: Option<Arc<Endpoint>>,
    server: &TaskTracker,
) -> Arc<PubSubTransport<Endpoint>> {
    let peers = Arc::new(PubSubTransport {
        tasks: PublishTasks::default(),
        endpoint,
    });
    if peers.endpoint.is_some() {
        let pending = Arc::clone(&peers);
        let closing = server.clone();
        // Background closes the tracker after HTTP requests stop. A discarded router can retire earlier.
        let _drain = server.spawn(async move {
            while !closing.is_closed() && Arc::strong_count(&pending) > 1 {
                sleep(Duration::from_millis(100)).await;
            }
            pending.tasks.shutdown().await;
        });
    }
    peers
}

struct CredentialDrop {
    cache: Arc<ByokCredentialCache>,
    endpoint: Option<Arc<RedisAuthPubSub>>,
    server: TaskTracker,
    peers: OnceCell<Arc<PubSubTransport<RedisAuthPubSub>>>,
    tokens: Arc<Caches>,
}

impl CredentialDrop {
    async fn transport(&self) -> &PubSubTransport<RedisAuthPubSub> {
        self.peers
            .get_or_init(|| ready(peer_transport(self.endpoint.clone(), &self.server)))
            .await
            .as_ref()
    }
}

#[async_trait]
impl OAuthTokenCache for CredentialDrop {
    async fn invalidate(&self, user_id: &str, server_id: &str) {
        invalidate_user_token_cache(self.tokens.as_ref(), user_id, server_id).await;
        let key = format!("{PER_USER_TOKEN_KEY_PREFIX}{user_id}:{server_id}");
        self.transport().await.publish(&key, None, None).await;
    }
}

#[async_trait]
impl ByokCredentialInvalidation for CredentialDrop {
    async fn invalidate(&self, user_id: &str, server_id: &str) -> Result<(), SinkError> {
        invalidate_byok(&self.cache, self.transport().await, user_id, server_id).await;
        // A BYOK write or delete can replace or remove an OAuth grant at the same database key.
        OAuthTokenCache::invalidate(self, user_id, server_id).await;
        Ok(())
    }
}

fn invalidation(mcp: &McpState, state: &ServerState) -> Arc<CredentialDrop> {
    let server = state
        .shared
        .audit
        .tasks
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let coordination = state.shared.redis.usage.as_ref();
    let endpoint = coordination.map(|cache| {
        Arc::new(RedisAuthPubSub {
            cache: Arc::clone(cache),
        })
    });
    Arc::new(CredentialDrop {
        cache: Arc::clone(&state.shared.mcp_registry.byok_credentials),
        endpoint,
        server,
        peers: OnceCell::new(),
        tokens: Arc::clone(&mcp.tokens.caches),
    })
}

pub(super) fn routes(
    mcp: &McpState,
    state: &ServerState,
    callers: &Callers,
    rows: &Arc<Rows>,
) -> Router {
    let registry = &state.shared.mcp_registry;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let eviction = invalidation(mcp, state);
    credential_routes(UserCredentialRoutesState {
        database: state.shared.db.clone(),
        store: Arc::new(Store {
            rows: Arc::clone(rows),
            clock: Arc::clone(&clock),
        }),
        byok: Arc::<CredentialDrop>::clone(&eviction),
        tokens: eviction,
        servers: Arc::<Rows>::clone(rows),
        registry: Arc::clone(&registry.servers),
        db_lookup: Arc::<Rows>::clone(rows),
        access: Arc::clone(&callers.server_access),
        sources: Arc::clone(&callers.sources),
        clock,
    })
}
