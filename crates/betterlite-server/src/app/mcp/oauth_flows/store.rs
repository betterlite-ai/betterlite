mod tests;

use std::any::type_name;
use std::sync::{Arc, PoisonError};

use crate::app::mcp::tokens::per_user::{Caches, Credentials};
use betterlite_db::{
    auxiliary_repository::repository::TableError,
    database_replica::stores::RoutedStores,
    managed_resource_rows::mcp::{McpOAuth2Flow, McpServerTable},
    mcp::table_access::{
        actions::oauth_client_table_actions,
        rows::{KeyValues, RowFields},
        server_reads::get_mcp_server,
        store::McpTableStore,
        user_tables::db_find_dcr_client_blob,
    },
    mcp_server_encoding::{
        credentials::{CredentialBlob, encrypt_credentials},
        request::{FieldsSet, McpServerRequest},
    },
    mcp_stored_contracts::{JsonValue, MCPCredentials},
};
use betterlite_db::{
    mcp_user_credentials::{store_user_oauth_credential, types::StoreOAuthCredential},
    oauth_token_resolution::invalidate_user_token_cache,
};
use betterlite_mcp::server_record::{MCPServer, OAuth2Flow};
use betterlite_models::decisions::Json;
use betterlite_redis::config_sync::{publish::PublishChange, table_actions::TableActions as _};
use betterlite_server_guardrails::failure_hook::ports::Clock;
use betterlite_server_mcp::mcp::{
    auth_flows::{TokenWrite, UserTokenStore},
    oauth_caches::{compute_per_user_token_ttl, per_user::PerUserToken},
};
use betterlite_server_mcp::mcp::{
    dcr_flows::{ClientStore, DcrUpdate, DcrUpdateOutcome, DiscoveryJoin, ServerRow, StoreFailure},
    oauth_routes::ports::FlowError,
    server_admin::ports::McpRegistryAdmin as _,
    server_writes::{UpdatedServer, store::PostgresServerWrites, update::update_mcp_server},
};
use betterlite_server_ops::server_registries::mcp::{McpRegistry, ports::McpSlots};
use chrono::Utc;
use http::StatusCode;
use secrecy::ExposeSecret as _;

pub struct Discovery(pub Arc<McpSlots>);

impl DiscoveryJoin for Discovery {
    async fn ensure_endpoints(&self, server: &MCPServer) -> Result<MCPServer, FlowError> {
        self.0
            .ensure_discovered(server)
            .await
            .map_err(|error| FlowError {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: Json::Text(error.to_string()),
            })
    }
}

pub struct Clients {
    pub registry: Arc<McpRegistry>,
    pub publish: PublishChange<TableError>,
}

impl Clients {
    fn database(&self) -> Result<&RoutedStores, StoreFailure> {
        let database = &self.registry.parts.database;
        database.get().ok_or_else(|| StoreFailure {
            message: "No MCP database connected".to_owned(),
        })
    }
}

// StoreFailure is logged by the flow, so never forward an exception containing credential data.
fn failure<E>(_error: E) -> StoreFailure {
    tracing::warn!(cause = type_name::<E>(), "MCP OAuth storage failed");
    StoreFailure {
        message: "MCP OAuth storage failed".to_owned(),
    }
}

fn server_row(row: McpServerTable) -> Result<ServerRow, StoreFailure> {
    let credentials = row
        .credentials
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(failure)?
        .map(JsonValue::String);
    Ok(ServerRow { credentials, row })
}

fn update_request(data: DcrUpdate) -> Result<(McpServerRequest, FieldsSet), StoreFailure> {
    let mut request: McpServerRequest = serde_json::from_str("{}").map_err(failure)?;
    request.server_id = Some(data.server_id);
    request.credentials = Some(data.credentials);
    request.oauth2_flow = Some(match data.oauth2_flow {
        OAuth2Flow::AuthorizationCode => McpOAuth2Flow::AuthorizationCode,
        OAuth2Flow::ClientCredentials => McpOAuth2Flow::ClientCredentials,
    });
    let mut fields = FieldsSet::from(["credentials".to_owned(), "oauth2_flow".to_owned()]);
    if data.token_url.is_some() {
        fields.insert("token_url".to_owned());
        request.token_url = data.token_url;
    }
    Ok((request, fields))
}

impl ClientStore for Clients {
    async fn server_row(&self, server_id: &str) -> Result<Option<ServerRow>, StoreFailure> {
        let table = McpTableStore::new(Some(self.database()?.client()), Arc::clone(&self.publish))
            .map_err(failure)?;
        get_mcp_server(&table, &self.registry.parts.cipher, server_id)
            .await
            .map_err(failure)?
            .map(server_row)
            .transpose()
    }

    async fn store_client(&self, server_id: &str) -> Result<Option<JsonValue>, StoreFailure> {
        db_find_dcr_client_blob(self.database()?.read_target(), server_id)
            .await
            .map_err(failure)
    }

    async fn update_server_credentials(
        &self,
        data: DcrUpdate,
    ) -> Result<DcrUpdateOutcome, StoreFailure> {
        let store = PostgresServerWrites {
            client: self.database()?.client(),
            publish: Arc::clone(&self.publish),
        };
        let (request, fields) = update_request(data)?;
        let result = update_mcp_server(
            &store,
            &self.registry.parts.cipher,
            &request,
            "mcp_oauth_dcr",
            &fields,
        )
        .await
        .map_err(failure)?;
        Ok(match result {
            UpdatedServer::Updated(Some(row)) => {
                DcrUpdateOutcome::Updated(Box::new(server_row(*row)?))
            }
            UpdatedServer::Updated(None) => DcrUpdateOutcome::NotFound,
            UpdatedServer::Conflict(_) => DcrUpdateOutcome::IdentifierConflict,
        })
    }

    async fn upsert_store_client(
        &self,
        server_id: &str,
        credentials: &MCPCredentials,
    ) -> Result<(), StoreFailure> {
        let actions =
            oauth_client_table_actions(Some(self.database()?.client()), Arc::clone(&self.publish))
                .map_err(failure)?;
        let mut blob: CredentialBlob =
            serde_json::from_slice(&serde_json::to_vec(credentials).map_err(failure)?)
                .map_err(failure)?;
        encrypt_credentials(&mut blob, self.registry.parts.cipher.as_ref()).map_err(failure)?;
        let sealed = serde_json::to_string(&blob).map_err(failure)?;
        let fields = RowFields::texts(&[("server_id", server_id), ("credentials", &sealed)]);
        let stored = actions.upsert(KeyValues::new(), fields).await;
        drop(stored.map_err(failure)?);
        Ok(())
    }

    async fn refresh_registry(&self, row: ServerRow) -> Result<(), StoreFailure> {
        self.database()?;
        self.registry.update(&row.row).await.map_err(failure)
    }

    fn is_config_declared(&self, server_id: &str) -> bool {
        let servers = &self.registry.config_servers;
        let configured = servers.read().unwrap_or_else(PoisonError::into_inner);
        configured.contains_key(server_id)
    }
}

pub struct Tokens {
    pub credentials: Arc<Credentials>,
    pub caches: Arc<Caches>,
    pub clock: Arc<dyn Clock>,
    pub publish: PublishChange<TableError>,
}

impl UserTokenStore for Tokens {
    async fn store(&self, write: &TokenWrite<'_>) -> Result<(), StoreFailure> {
        let table = McpTableStore::new(
            self.credentials.stores.as_ref().map(RoutedStores::client),
            Arc::clone(&self.publish),
        )
        .map_err(failure)?;
        let record = StoreOAuthCredential {
            server_id: &write.server.fields.server_id,
            user_id: write.user_id,
            access_token: write.token.access_token,
            refresh_token: write.token.refresh_token,
            scopes: write.token.scopes.as_deref(),
            expires_in: write.token.expires_in,
            identity_binding_proof: write.identity_binding_proof,
            skip_byok_guard: false,
        };
        let now = self.clock.now().with_timezone(&Utc);
        store_user_oauth_credential(&table, &self.credentials.cipher, &record, now)
            .await
            .map_err(failure)
    }

    fn warm_cache(
        &self,
        write: &TokenWrite<'_>,
    ) -> impl Future<Output = Result<(), StoreFailure>> + Send {
        let (user_id, server_id) = (write.user_id, &write.server.fields.server_id);
        let (access, proof) = (write.token.access_token, write.identity_binding_proof);
        let ttl_seconds = compute_per_user_token_ttl(write.server, write.token.expires_in);
        async move {
            invalidate_user_token_cache(self.caches.as_ref(), user_id, server_id).await;
            let entry = PerUserToken {
                access_token: access.expose_secret(),
                ttl_seconds,
                identity_binding_proof: proof,
            };
            self.caches.legacy.set(user_id, server_id, entry).await;
            Ok(())
        }
    }
}
