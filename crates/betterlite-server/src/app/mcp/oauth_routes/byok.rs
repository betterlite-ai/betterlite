mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_user_credentials::store::store_user_credential;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::byok_token_exchange::ports::{ByokCredentialSink, SinkError};
use betterlite_mcp::credential_contracts::byok_cache::ByokCredentialCache;
use betterlite_redis::config_sync::publish::{PublishChange, redis_config_change_publisher};
use betterlite_server_base::middleware::request_root_paths::normalize::normalize_root_paths;
use betterlite_server_mcp::mcp::ops_scoping::ancillary::invalidate_byok;
use secrecy::{ExposeSecret as _, SecretString};

use super::facts::OriginFacts;
use crate::app::mcp::state::McpState;
use crate::routes::mcp_byok_oauth::{ByokOauthRoutes, routes};
use crate::state::ServerState;

// byok_token's credential write: store_user_credential over the proxy's database, then _invalidate_byok_cred_cache
pub struct ByokCredentials {
    pub db: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
    pub publish: PublishChange<TableError>,
    pub cipher: Arc<DbCipher>,
    pub cache: Arc<ByokCredentialCache>,
    pub transport: PubSubTransport<RedisAuthPubSub>,
}

impl ByokCredentialSink for ByokCredentials {
    async fn store_credential(
        &self,
        user_id: &str,
        server_id: &str,
        credential: &SecretString,
    ) -> Result<(), SinkError> {
        let client = PrismaClient {
            writer: &self.db,
            reader: &self.db,
            availability: &self.availability,
        };
        let rows =
            McpTableStore::new(Some(client), Arc::clone(&self.publish)).map_err(|error| {
                SinkError::Store {
                    message: error.to_string(),
                }
            })?;
        let secret = credential.expose_secret();
        store_user_credential(&rows, &self.cipher, user_id, server_id, secret)
            .await
            .map_err(|error| SinkError::Store {
                message: error.to_string(),
            })
    }

    // the local eviction cannot fail and the peer publish is best effort, as in LiteLLM
    async fn invalidate_cache(&self, user_id: &str, server_id: &str) -> Result<(), SinkError> {
        invalidate_byok(&self.cache, &self.transport, user_id, server_id).await;
        Ok(())
    }
}

// mcp_byok_oauth's routes over the consent page's code store; with no database the token route stores nothing, as LiteLLM does without prisma_client
pub fn router(mcp: &McpState, state: &Arc<ServerState>, suffix: &str) -> Router {
    let shared = &state.shared;
    let registry = &mcp.core.registry;
    let credentials = shared.db.as_ref().map(|db| ByokCredentials {
        db: Arc::clone(db),
        availability: Arc::new(Availability::default()),
        publish: redis_config_change_publisher(shared.redis.usage.clone()),
        cipher: Arc::clone(&registry.parts.cipher),
        cache: Arc::clone(&registry.byok_credentials),
        transport: PubSubTransport {
            tasks: PublishTasks::default(),
            endpoint: shared.redis.usage.as_ref().map(|cache| {
                Arc::new(RedisAuthPubSub {
                    cache: Arc::clone(cache),
                })
            }),
        },
    });
    let byok = ByokOauthRoutes {
        codes: Arc::clone(&mcp.byok_codes),
        credentials,
        master_key: state.config.general_settings.master_key.clone(),
        base_url: OriginFacts {
            network: Arc::clone(&state.trusted_network.settings),
        },
        // get_server_root_paths, read once since the route table is built once
        root_prefixes: normalize_root_paths(
            &state.config.sections.request_root_paths.server_root_paths,
        ),
    };
    routes(Arc::new(byok), suffix)
}
