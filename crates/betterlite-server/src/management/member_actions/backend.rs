use super::{Call, Input, Reply, effects::Effects, error::ActionError, transaction::Transactions};
use crate::state::{ServerState, auth_key_lookup::Slot};
use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::member_removal_identity::identity::MemberIdentity;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::bulk_team_removal::{
    audit::KeyEventDeletedAudit,
    postgres::{BATCH_TX_TIMEOUT, PostgresTeamRemoval},
    service::BulkTeamRemoval,
};
use betterlite_server_management::key_archive::clock::SystemArchiveClock;
use betterlite_server_management::management_envelopes::ResourceResponse;
use betterlite_server_management::team_member_budgets::{
    bulk::BulkTeamMemberBudgets,
    error::TeamMemberBudgetError,
    ports::{MemberBudgetTeamSource, TeamBudgetDefaults},
};
use betterlite_server_management::team_request_contracts::bulk_members::{
    TeamMemberBudgetPatch, TeamMemberBudgetUpdateResult, TeamMemberDeleteResult, TeamMemberRef,
};
use betterlite_server_spend::team_budget_source::team_default_budget_id;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio_util::task::TaskTracker;

pub(super) struct Backend<'call> {
    pub state: &'call Arc<ServerState>,
    pub store: &'call Arc<PostgresStore>,
    pub tasks: &'call TaskTracker,
}

impl Backend<'_> {
    async fn dependencies(
        &self,
    ) -> Result<(TeamAccess, Effects, DatabaseJwtMappings), ActionError> {
        let audit = &self.state.config.sections.audit_events;
        if audit.is_audit_logging_enabled(None) && !audit.audit_log_callbacks.is_empty() {
            return Err(ActionError::Unavailable);
        }
        Slot::install(self.state)
            .await
            .ok_or(ActionError::Unavailable)?;
        let access = self
            .state
            .auth_key_validation
            .user_lookup(self.state, None)
            .map(TeamAccess::from)
            .ok_or(ActionError::Unavailable)?;
        let invalidation = Slot::composed(&self.state.auth_key_lookup)
            .map(|composed| Arc::clone(&composed.invalidation))
            .ok_or(ActionError::Unavailable)?;
        // member_actions keeps its writer store until B10363 routes the management stores
        let jwt = DatabaseJwtMappings {
            stores: RoutedStores::writer_only(Arc::clone(self.store)),
            default_deadline_seconds: self
                .state
                .config
                .sections
                .database_failures
                .deadline_seconds,
            tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            tasks: self.tasks.clone(),
        };
        Ok((access, Effects::build(self, invalidation), jwt))
    }

    pub(super) async fn execute(&self, call: &Call<'_>) -> Result<Reply, ActionError> {
        let (access, audit, jwt) = self.dependencies().await?;

        match call.input {
            Input::Delete(data) => {
                let rows = self
                    .remove(
                        call.team_id,
                        &data.members,
                        call.auth,
                        (&access, &audit, &jwt),
                    )
                    .await?;
                Ok(Reply::Deleted(ResourceResponse { data: rows }))
            }
            Input::Update(data) => {
                let changed_by = call
                    .headers
                    .get("litellm-changed-by")
                    .and_then(|value| value.to_str().ok());
                let rows = self
                    .update(
                        call.team_id,
                        &data.members,
                        (call.auth, changed_by, &access, &audit),
                    )
                    .await?;
                Ok(Reply::Updated(ResourceResponse { data: rows }))
            }
        }
    }

    async fn remove(
        &self,
        team_id: &str,
        members: &[TeamMemberRef],
        auth: &UserAPIKeyAuth,
        dependencies: (&TeamAccess, &Effects, &DatabaseJwtMappings),
    ) -> Result<Vec<TeamMemberDeleteResult>, ActionError> {
        let (access, audit, jwt) = dependencies;
        let session = PostgresTeamRemoval {
            store: self.store,
            clock: &SystemArchiveClock,
            timeout: BATCH_TX_TIMEOUT,
        };
        let keys = KeyEventDeletedAudit { audit: &audit.keys };
        let labels = PrometheusLabelSettings::with_defaults();
        let service = BulkTeamRemoval::<NoOpMetric> {
            session: &session,
            access,
            jwt,
            audit: &keys,
            invalidation: &audit.invalidation,
            gauge: None,
            labels: LabelSource::Values {
                settings: &labels,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
        };
        let identities = members
            .iter()
            .map(|member| MemberIdentity {
                user_id: member.user_id.clone(),
                user_email: member.user_email.clone(),
            })
            .collect::<Vec<_>>();
        service
            .bulk_remove_team_members(team_id, &identities, auth)
            .await
            .map_err(ActionError::from)
    }

    async fn update(
        &self,
        team_id: &str,
        members: &[TeamMemberBudgetPatch],
        context: (&UserAPIKeyAuth, Option<&str>, &TeamAccess, &Effects),
    ) -> Result<Vec<TeamMemberBudgetUpdateResult>, ActionError> {
        let (auth, changed_by, access, effects) = context;
        let transactions = Transactions {
            store: Arc::clone(self.store),
            reset: self.state.config.sections.budget_reset.clone(),
        };
        let service = BulkTeamMemberBudgets {
            teams: self,
            access,
            transactions: &transactions,
            invalidation: effects,
            audit: effects,
            defaults: self,
            litellm_proxy_admin_name: LITELLM_PROXY_ADMIN_NAME,
            litellm_changed_by: changed_by,
        };
        service
            .bulk_update_team_member_budgets(team_id, members, auth)
            .await
            .map_err(ActionError::from)
    }
}

#[async_trait]
impl MemberBudgetTeamSource for Backend<'_> {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamMemberBudgetError> {
        TeamRepository {
            database: TeamDatabase {
                db: self.store.as_ref(),
                writer_db: self.store.as_ref(),
            },
            use_writer: true,
        }
        .find_by_id(team_id)
        .await
        .map_err(TeamMemberBudgetError::from)
    }
}

impl TeamBudgetDefaults for Backend<'_> {
    fn default_budget_id(&self, metadata: Option<&BTreeMap<String, JsonData>>) -> Option<String> {
        team_default_budget_id(metadata).map(str::to_owned)
    }
}
