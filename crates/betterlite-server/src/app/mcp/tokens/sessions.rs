mod tests;

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_cache::backend::CacheBackend;
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::{
    server_reads::get_mcp_server, store::McpTableStore, types::McpTableError,
};
use betterlite_db::mcp_server_encoding::request::McpServerRequest;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::server_build::{BuildError, BuildOptions, ServerBuilder};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::ui_session::{SessionReadError, UiSessionError};
use betterlite_redis::config_sync::publish::{PublishChange, redis_config_change_publisher};
use betterlite_server_guardrails::failure_hook::ports::Clock;
// ast-grep-ignore: no-long-names - B4718 exports the shared session lifetime under its wire name
use betterlite_server_mcp::mcp::oauth_sessions::TEMPORARY_MCP_SERVER_TTL_SECONDS as SESSION_TTL;
use betterlite_server_mcp::mcp::oauth_sessions::store::{
    SessionStore, SessionStoreParts,
    ports::{ServerFromTable, SessionDatabase, UuidSessionIds},
};
use betterlite_server_mcp::mcp::server_writes::{
    DraftOptions, ServerWriteError,
    draft::{create_draft_mcp_server, get_draft_mcp_server},
    store::PostgresServerWrites,
};
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use chrono::{DateTime, FixedOffset, Utc};
use futures_util::future::BoxFuture;

use super::per_user::{Caches, Credentials};
use crate::app::inference::response_cache::facade::SlotBackend;
use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::{McpIdentity, access::LiveServerAccess};
use crate::state::shared::Shared;

pub type Sessions = SessionStore<SessionAccess>;

pub struct SessionAccess(Option<Arc<LiveServerAccess>>);

impl ServerAccessCheck for SessionAccess {
    type Error = UiSessionError;

    async fn can_access(
        &self,
        auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> Result<bool, Self::Error> {
        let access = self.0.as_ref().ok_or_else(|| {
            SessionReadError::Failed("MCP caller authentication unavailable".to_owned())
        })?;
        access.can_access(auth, server_id).await
    }
}

struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

type ServerRead<'db> = BoxFuture<'db, Result<Option<McpServerTable>, McpTableError>>;
type DraftRead<'db> = BoxFuture<'db, Result<Option<McpServerTable>, ServerWriteError>>;
type DraftWrite<'db> = BoxFuture<'db, Result<McpServerTable, ServerWriteError>>;
type ServerBuild<'build> = BoxFuture<'build, Result<MCPServer, BuildError>>;

struct Drafts {
    stores: RoutedStores,
    cipher: Arc<DbCipher>,
    publish: PublishChange<TableError>,
    caches: Arc<Caches>,
}

impl SessionDatabase for Drafts {
    fn get_server<'db>(&'db self, server_id: &'db str) -> ServerRead<'db> {
        Box::pin(async move {
            let table = McpTableStore::new(Some(self.stores.client()), Arc::clone(&self.publish))?;
            get_mcp_server(&table, &self.cipher, server_id).await
        })
    }

    fn get_draft<'db>(&'db self, server_id: &'db str) -> DraftRead<'db> {
        Box::pin(async move {
            let writes = PostgresServerWrites {
                client: self.stores.client(),
                publish: Arc::clone(&self.publish),
            };
            get_draft_mcp_server(&writes, &self.cipher, server_id, SESSION_TTL).await
        })
    }

    fn create_draft<'db>(
        &'db self,
        request: &'db McpServerRequest,
        options: &'db DraftOptions,
    ) -> DraftWrite<'db> {
        Box::pin(async move {
            let writes = PostgresServerWrites {
                client: self.stores.client(),
                publish: Arc::clone(&self.publish),
            };
            create_draft_mcp_server(
                &writes,
                &self.cipher,
                request,
                options,
                self.caches.as_ref(),
            )
            .await
        })
    }
}

struct Builder(Arc<McpRegistry>);

impl ServerFromTable for Builder {
    fn build_server<'build>(
        &'build self,
        table: &'build McpServerTable,
        credentials_are_encrypted: bool,
    ) -> ServerBuild<'build> {
        Box::pin(async move {
            let parts = &self.0.parts;
            let builder = ServerBuilder {
                decryptor: parts.cipher.as_ref(),
                env_cipher: parts.cipher.as_ref(),
                fetcher: &parts.fetcher,
                settings: &parts.discovery,
                stdio: &parts.stdio,
                slots: self.0.slots.as_ref(),
                prefixes: self.0.prefixes.clone(),
            };
            let options = BuildOptions {
                credentials_are_encrypted,
                env_vars_are_encrypted: None,
            };
            builder.build_from_table(table, options).await
        })
    }
}

fn redis_backend(shared: &Shared) -> Option<Arc<dyn CacheBackend>> {
    let cache = shared
        .response_cache
        .get()
        .filter(|cache| cache.cache_type == LiteLlmCacheType::Redis)?;
    Some(Arc::new(SlotBackend { cache }))
}

pub(super) fn build(
    core: &McpCore,
    identity: &McpIdentity,
    shared: &Shared,
    credentials: &Credentials,
    caches: &Arc<Caches>,
) -> Arc<Sessions> {
    let database = credentials
        .stores
        .clone()
        .map(|stores| -> Arc<dyn SessionDatabase> {
            Arc::new(Drafts {
                stores,
                cipher: Arc::clone(&credentials.cipher),
                publish: redis_config_change_publisher(shared.redis.usage.clone()),
                caches: Arc::clone(caches),
            })
        });
    let access = identity
        .callers
        .as_ref()
        .ok()
        .map(|callers| Arc::clone(&callers.server_access));
    Arc::new(SessionStore::new(SessionStoreParts {
        clock: Arc::new(SystemClock),
        cipher: Arc::clone(&credentials.cipher),
        redis: redis_backend(shared),
        database,
        builder: Arc::new(Builder(Arc::clone(&core.registry))),
        ids: Arc::new(UuidSessionIds),
        access: SessionAccess(access),
    }))
}
