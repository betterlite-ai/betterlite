use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_prometheus::collector_factory::collector::Collector;

use super::audit::{DeletedKeyAudit, UserDeletionAudit, bounded_user_audits};
use super::batch::delete_users_tx;
use super::error::UserBatchError;
use super::invalidation::BatchInvalidation;
use super::preflight::{ONLY_ADMIN_DELETE_DETAIL, Precheck, caller_admin_org_ids, teams_of};
use super::results::{BatchOutcome, build_results};
use super::session::{BatchRequest, UserBatchSession};
use super::tables::UserBatchDeletion;
use crate::bulk_team_removal::caller::RemovalCaller;
use crate::team_membership_effects::metric::emit_team_members_metric;
use crate::team_problems::forbidden;
use crate::user_contracts::bulk_delete::{BulkDeleteUserRequest, UserDeleteResult};

// litellm_proxy_admin_name and litellm_changed_by as the route received them
pub struct ChangeContext<'change> {
    pub admin_name: Option<&'change str>,
    pub changed_by: Option<&'change str>,
}

pub struct UserBulkDelete<'deps, Gauge: Collector> {
    pub session: &'deps dyn UserBatchSession,
    pub jwt: &'deps dyn JwtMappingSource,
    pub key_audit: &'deps dyn DeletedKeyAudit,
    pub user_audit: &'deps dyn UserDeletionAudit,
    pub invalidation: &'deps dyn BatchInvalidation,
    pub gauge: Option<&'deps GaugeField<Gauge>>,
    pub labels: LabelSource<'deps>,
}

impl<Gauge: Collector + Send + Sync> UserBulkDelete<'_, Gauge> {
    pub async fn bulk_delete_users(
        &self,
        request: &BulkDeleteUserRequest,
        auth: &UserAPIKeyAuth,
        change: &ChangeContext<'_>,
    ) -> Result<Vec<UserDeleteResult>, UserBatchError> {
        let caller = RemovalCaller::from_auth(auth)?;
        let caller_is_proxy_admin = caller.user_role == Some(UserRole::ProxyAdmin);
        let caller_org_ids = caller_admin_org_ids(self.session, &caller).await?;
        if !caller_is_proxy_admin && caller_org_ids.is_empty() {
            return Err(UserBatchError::from(forbidden(
                ONLY_ADMIN_DELETE_DETAIL.to_owned(),
            )));
        }
        let unique_ids: Vec<String> = request
            .user_ids
            .iter()
            .cloned()
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        let precheck = Precheck::load(
            self.session,
            &unique_ids,
            caller_is_proxy_admin,
            &caller_org_ids,
        )
        .await?;
        let candidate_ids: Vec<String> = precheck
            .candidates
            .iter()
            .map(|user| user.user_id.clone())
            .collect();
        let memberships = self.session.team_memberships(&candidate_ids).await?;
        let teams_of = teams_of(&precheck.candidates, &memberships);
        let outcome = if precheck.candidates.is_empty() {
            BatchOutcome::Deleted(UserBatchDeletion::default())
        } else {
            self.delete_users(&precheck.candidates, &teams_of, &caller, change)
                .await?
        };
        Ok(build_results(&request.user_ids, &precheck, &outcome))
    }

    async fn delete_users(
        &self,
        candidates: &[LiteLLMUserTable],
        teams_of: &BTreeMap<String, BTreeSet<String>>,
        caller: &RemovalCaller,
        change: &ChangeContext<'_>,
    ) -> Result<BatchOutcome, UserBatchError> {
        let identity = caller.identity();
        let batch_request = BatchRequest {
            users: candidates,
            teams_of,
            caller: &identity,
            changed_by: change.changed_by,
            jwt: self.jwt,
        };
        let deletion = match self.session.delete_batch(&batch_request).await {
            Ok(deletion) => deletion,
            Err(failure) => {
                let message = failure.error_message();
                let user_ids: Vec<&str> = candidates
                    .iter()
                    .map(|user| user.user_id.as_str())
                    .collect();
                tracing::error!(
                    "users/bulk_delete: failed to delete users {user_ids:?}: {message}"
                );
                return Ok(BatchOutcome::RolledBack(message));
            }
        };
        self.apply_post_commit(&deletion, candidates, caller, change)
            .await?;
        Ok(BatchOutcome::Deleted(deletion))
    }

    // the committed batch's order: key audit, key eviction, JWT eviction, user eviction, metrics, audits
    async fn apply_post_commit(
        &self,
        deletion: &UserBatchDeletion,
        candidates: &[LiteLLMUserTable],
        caller: &RemovalCaller,
        change: &ChangeContext<'_>,
    ) -> Result<(), UserBatchError> {
        if !deletion.deleted_keys.is_empty() {
            self.key_audit.schedule_deleted(
                &deletion.deleted_keys,
                &caller.key_event_caller(),
                change.changed_by,
            )?;
        }
        self.invalidation
            .delete_key_objects(&deletion.deleted_key_tokens())
            .await?;
        self.invalidation
            .evict_and_broadcast(&deletion.jwt_mapping_cache_keys)
            .await?;
        let user_ids: Vec<String> = candidates.iter().map(|user| user.user_id.clone()).collect();
        self.invalidation.evict_and_broadcast(&user_ids).await?;
        for removal in deletion.removals.values() {
            emit_team_members_metric(
                self.gauge,
                self.labels,
                &removal.team.fields.base.team_id,
                removal.team.fields.base.team_alias.as_deref(),
                &removal.team.fields.base.members_with_roles,
            );
        }
        let identity = caller.identity();
        let outcomes = bounded_user_audits(self.user_audit, candidates, &identity, change).await;
        for (user, outcome) in candidates.iter().zip(outcomes) {
            if outcome.is_err() {
                tracing::warn!("Failed to create audit log for user {}", user.user_id);
            }
        }
        Ok(())
    }
}
