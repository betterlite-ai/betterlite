mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_user_credentials::store::store_user_credential;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::byok_consent::store::AuthCodeStore;
use betterlite_mcp::byok_token_exchange::ports::{
    AuthCodeLookup, AuthCodeRecord, ByokCredentialSink, SinkError,
};
use betterlite_mcp::credential_contracts::byok_cache::ByokCredentialCache;
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_server_base::middleware::request_root_paths::normalize::normalize_root_paths;
use betterlite_server_mcp::mcp::oauth_protected::RequestFacts as _;
use betterlite_server_mcp::mcp::ops_scoping::ancillary::invalidate_byok;
use http::request::Parts;
use secrecy::{ExposeSecret as _, SecretString};

use super::facts::Discovery;
use crate::app::mcp::state::McpState;
use crate::routes::mcp_byok_consent;
use crate::routes::mcp_byok_oauth::{self, ByokOauthRoutes, RequestBaseUrl};

pub(super) fn router(mcp: &McpState, facts: &Discovery, suffix: &str) -> Router {
    let state = &facts.server;
    let config = &state.config;
    let prefixes = &config.sections.request_root_paths.server_root_paths;
    let codes = Arc::new(AuthCodeStore::new());
    let consent = mcp_byok_consent::routes(state, Arc::clone(&codes));
    let credentials = &mcp.tokens.credentials;
    let sink = credentials.stores.as_ref().map(|stores| Credentials {
        stores: stores.clone(),
        cipher: Arc::clone(&credentials.cipher),
        publish: Arc::clone(&mcp.oauth.flows.0.dcr.store.publish),
        cache: Arc::clone(&mcp.core.registry.byok_credentials),
        peers: PubSubTransport {
            tasks: PublishTasks::default(),
            endpoint: mcp.oauth.redis.as_ref().map(|cache| {
                Arc::new(RedisAuthPubSub {
                    cache: Arc::clone(cache),
                })
            }),
        },
    });
    let oauth = ByokOauthRoutes {
        codes: Codes(codes),
        credentials: sink,
        master_key: config.general_settings.master_key.clone(),
        base_url: facts.clone(),
        root_prefixes: normalize_root_paths(prefixes),
    };
    mcp_byok_oauth::routes(Arc::new(oauth), suffix).merge(consent)
}

impl RequestBaseUrl for Discovery {
    fn base_url(&self, parts: &Parts) -> String {
        self.request_base_url(parts)
    }
}

struct Codes(Arc<AuthCodeStore>);

impl AuthCodeLookup for Codes {
    fn purge_expired(&self, now: f64) {
        self.0.purge_expired(now);
    }

    fn get(&self, code: &str) -> Option<AuthCodeRecord> {
        self.0.get(code)
    }

    fn remove(&self, code: &str) {
        self.0.remove(code);
    }
}

struct Credentials {
    stores: RoutedStores,
    cipher: Arc<DbCipher>,
    publish: PublishChange<TableError>,
    cache: Arc<ByokCredentialCache>,
    peers: PubSubTransport<RedisAuthPubSub>,
}

impl ByokCredentialSink for Credentials {
    async fn store_credential(
        &self,
        user_id: &str,
        server_id: &str,
        credential: &SecretString,
    ) -> Result<(), SinkError> {
        // The exchange logs SinkError. Database messages may contain the credential row.
        let failed = || SinkError::Store {
            message: "BYOK credential write failed".to_owned(),
        };
        let rows = McpTableStore::new(Some(self.stores.client()), Arc::clone(&self.publish))
            .map_err(|_error| failed())?;
        store_user_credential(
            &rows,
            &self.cipher,
            user_id,
            server_id,
            credential.expose_secret(),
        )
        .await
        .map_err(|_error| failed())
    }

    async fn invalidate_cache(&self, user_id: &str, server_id: &str) -> Result<(), SinkError> {
        invalidate_byok(&self.cache, &self.peers, user_id, server_id).await;
        Ok(())
    }
}
