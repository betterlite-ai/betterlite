use crate::model_effective_fields::stored::StoredDeployment as StrategyDeployment;
use crate::model_effective_fields::strategy::{
    RouterMarker, WriteGrant, check_strategy_router_write, member_router_marker,
};
use crate::state::{ServerState, audit_sink};
use async_trait::async_trait;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::{CatalogHandle, DeploymentCatalog};
use betterlite_server_base::audit_events::enums::AuditTable;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::ObjectAuditLog;
use betterlite_server_management::model_effective_fields::error::ModelFieldError;
use betterlite_server_management::model_reload::cache::ReconcileOutcome;
use betterlite_server_management::model_reload::live_ids::live_model_ids_snapshot;
use betterlite_server_management::model_team_assignment::types::StoredDeployment;
use betterlite_server_management::model_write::{Audit, Runtime};
use std::sync::Arc;

pub(super) struct Pod<'request> {
    pub(super) server: &'request ServerState,
    pub(super) identity: CallerIdentity,
    pub(super) audit: Arc<audit_sink::Parts>,
}

#[async_trait]
impl Runtime for Pod<'_> {
    fn snapshot(&self) -> Option<Arc<DeploymentCatalog>> {
        self.server
            .shared
            .router
            .get()
            .map(|router| router.catalog_snapshot())
    }

    fn strategy(
        &self,
        cipher: &DbCipher,
        existing: &StoredDeployment,
        incoming: Option<&JsonObject>,
        member: bool,
    ) -> Result<Option<bool>, ModelFieldError> {
        check_strategy_router_write(cipher, incoming, Some(&existing.litellm_params))?;
        let grant = if member {
            WriteGrant::MemberAutoRouter
        } else {
            WriteGrant::Standard
        };
        let deployment = StrategyDeployment {
            model_id: existing.model_id.clone(),
            model_name: existing.model_name.clone(),
            litellm_params: existing.litellm_params.clone(),
            model_info: existing.model_info.clone(),
            blocked: existing.blocked,
        };
        Ok(
            match member_router_marker(cipher, incoming, &deployment, grant) {
                RouterMarker::Set => Some(true),
                RouterMarker::Cleared => Some(false),
                RouterMarker::Unchanged => None,
            },
        )
    }

    async fn reload(&self) -> ReconcileOutcome {
        let shared = &self.server.shared;
        if shared.router.get().is_some() {
            // The lifespan port takes the reconcile lock itself.
            shared.model_sync.deployment_sync.add_deployment().await;
        }
        let catalog = self.snapshot().map(CatalogHandle::new);
        ReconcileOutcome {
            still_desired: None,
            live_after: Some(live_model_ids_snapshot(catalog.as_ref())),
        }
    }

    fn schedule(&self, entry: Audit) {
        let audit = Arc::clone(&self.audit.sink);
        let caller = self.identity.clone();
        self.audit.spawner.spawn(Box::pin(async move {
            let event = ObjectAuditLog {
                caller: &caller,
                action: entry.action,
                object_id: &entry.id,
                table_name: AuditTable::ProxyModel,
                before_value: Some(&entry.before),
                after_value: entry.after.as_deref(),
                litellm_changed_by: entry.actor.as_deref(),
                litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
            };
            audit.create_object_audit_log(event).await;
        }));
    }
}
