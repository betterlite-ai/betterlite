use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_pubsub::endpoint::AuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::{KeyUpdateResult, KeyUserWrites, WritePorts};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_mcp::server_record::MCPServer;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use secrecy::SecretString;

use super::columns::token_write;
use super::effects::{UpdateEffects, UpdateEvents};
use super::error::UpdateError;
use crate::access_group_sync::cache::AccessGroupCache;
use crate::access_group_sync::key::{
    KeyAccessGroupUpdate, KeyMembershipDatabase, sync_key_update_access_groups,
};
use crate::key_events::types::{KeyEventCaller, UpdatedEvent};
use crate::key_patch_fields::Row;
use crate::key_patch_fields::prepare::{PrepareContext, prepare_key_update_data};
use crate::key_policy_fields::KeyClock;
use crate::object_permissions::cache::invalidate_cached_object_permissions as evict_permissions; // ast-grep-ignore: no-long-names - shared B816 entry point

pub struct ServerEffects<'deps, N, D, E, G, C> {
    pub store: &'deps PostgresStore,
    pub writes: &'deps WritePorts<'deps>,
    pub cipher: &'deps StoredCipher<N, D>,
    pub clock: KeyClock<'deps>,
    pub flags: FeatureFlags,
    pub models: Option<&'deps ModelRepository<'deps>>,
    pub configured: Option<&'deps DeploymentCatalog>,
    pub registry: &'deps [&'deps MCPServer],
    pub invalidation: &'deps AuthInvalidation,
    pub tasks: &'deps PublishTasks,
    pub endpoint: Option<&'deps Arc<E>>,
    pub groups: &'deps G,
    pub group_cache: &'deps C,
    pub events: &'deps dyn UpdateEvents,
}

#[async_trait]
impl<N, D, E, G, C> UpdateEffects for ServerEffects<'_, N, D, E, G, C>
where
    N: NonceSource + Sync,
    D: SecretDiagnostics + Sync,
    E: AuthPubSub + 'static,
    G: KeyMembershipDatabase,
    C: AccessGroupCache,
{
    async fn prepare(
        &self,
        request: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<Row, UpdateError> {
        let mut warnings = Vec::new();
        let mut context = PrepareContext {
            existing,
            clock: self.clock,
            flags: self.flags,
            models: self.models,
            configured: self.configured,
            warnings: &mut warnings,
        };
        let patch = prepare_key_update_data(request, self.cipher, &mut context).await?;
        Ok(patch)
    }
    fn registry(&self) -> &[&MCPServer] {
        self.registry
    }
    async fn write(
        &self,
        key: &SecretString,
        patch: &Row,
    ) -> Result<Option<KeyUpdateResult>, UpdateError> {
        let connection = self.store.session().await?;
        let writer = KeyUserWrites {
            client: &connection,
            ports: WritePorts {
                clock: self.writes.clock,
                jitter: self.writes.jitter,
                pause: self.writes.pause,
                sink: self.writes.sink,
            },
        };
        let result = writer.update_key(key, &token_write(patch)?).await?;
        Ok(Some(result))
    }
    async fn evict_permissions(&self, ids: [Option<&str>; 2]) {
        evict_permissions(&ids, self.invalidation, self.tasks, self.endpoint).await;
    }
    async fn evict_key(&self, hashed: &str) {
        self.invalidation.delete_cache_key_object(hashed).await;
    }
    async fn sync(
        &self,
        hashed: &str,
        update: KeyAccessGroupUpdate<'_>,
        existing: Option<&[String]>,
    ) -> Result<(), UpdateError> {
        sync_key_update_access_groups(self.groups, self.group_cache, hashed, update, existing)
            .await?;
        Ok(())
    }
    fn schedule(&self, event: UpdatedEvent, caller: KeyEventCaller, changed_by: Option<&str>) {
        self.events.schedule(event, caller, changed_by);
    }
}
