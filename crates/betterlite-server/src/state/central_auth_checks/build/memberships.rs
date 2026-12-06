use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::membership_load::rows::{DatabaseTeamMembership, TeamMembershipRows as _};
use betterlite_auth::team_budget_admission::sources::{Membership, MembershipSource};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use chrono::Utc;
use tokio_util::task::TaskTracker;

use crate::auth::team_budget_admission::TeamBudgetRule;

pub(super) struct MembershipRows(pub(super) DatabaseTeamMembership);

// the team budget rule common_checks and the key model check carry, over the member rows this port owns
pub(super) fn member_checks(
    store: Option<&Arc<PostgresStore>>,
    deadline_seconds: f64,
    tasks: &TaskTracker,
) -> Arc<TeamBudgetRule> {
    Arc::new(TeamBudgetRule {
        team: None,
        auth: None,
        user_email: None,
        model: RequestedModels::None,
        membership: Membership::Unloaded,
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        reader: None,
        memberships: store.map(|writer| -> Arc<dyn MembershipSource> {
            Arc::new(MembershipRows(DatabaseTeamMembership {
                reader: Arc::clone(writer),
                writer: Arc::clone(writer),
                availability: Arc::new(Availability::default()),
                default_deadline_seconds: deadline_seconds,
                tracker: Arc::new(super::tracker()),
                tasks: tasks.clone(),
            }))
        }),
        defaults: None,
        member_alerts: None,
        team_alerts: None,
        durations: None,
        clock: Utc::now,
    })
}

#[async_trait]
impl MembershipSource for MembershipRows {
    async fn team_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError> {
        self.0
            .find_membership(user_id, team_id)
            .await
            .map_err(MembershipLoadError::from)
    }
}
