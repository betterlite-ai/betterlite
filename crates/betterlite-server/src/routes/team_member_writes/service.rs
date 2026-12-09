use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_server_management::member_identity::tables::PostgresMemberIdentity;
use betterlite_server_management::member_request_contracts::members::{
    TeamMemberAddRequest, TeamMemberUpdateRequest,
};
use betterlite_server_management::team_info::response::{MemberBudgetSource, TeamBudgetPolicy};
use betterlite_server_management::team_info::source::postgres::PostgresTeamInfoStore;
use betterlite_server_management::team_limits::durations::ZoneDurations;
use betterlite_server_management::team_member_add_service::MEMBER_ADD_TX_TIMEOUT;
use betterlite_server_management::team_member_delete::postgres::MEMBER_TX_TIMEOUT;
use betterlite_server_management::team_member_resets::postgres::PostgresMemberResets;
use betterlite_server_management::team_member_writes::add::TeamMemberAdd;
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use betterlite_server_management::team_member_writes::ports::MemberUpdateInput;
use betterlite_server_management::team_member_writes::postgres::{
    PostgresMemberAdd, PostgresMemberUpdate,
};
use betterlite_server_management::team_member_writes::response::{
    TeamAddMemberResponse, TeamMemberUpdateResponse,
};
use betterlite_server_management::team_member_writes::update::TeamMemberUpdate;
use betterlite_server_management::team_org_move::eviction::AuthMembershipEviction;
use betterlite_server_spend::team_budget_source::{
    TeamMemberBudgetSource, member_budget_source as spend_member_budget_source,
    team_default_budget_id,
};
use chrono::Utc;
use tokio_util::task::TaskTracker;

use super::budget::{SpendBudgetSelection, SpendMemberBudgetWrite};
use super::engine::Engine;

// B10151's two decisions reach team_info through this policy; B862 supplies the spend-side values.
struct SpendPolicy;

impl TeamBudgetPolicy for SpendPolicy {
    fn default_budget_id<'metadata>(
        &self,
        metadata: Option<&'metadata BTreeMap<String, JsonData>>,
    ) -> Option<&'metadata str> {
        team_default_budget_id(metadata)
    }

    fn member_budget_source(
        &self,
        budget_id: Option<&str>,
        default_budget_id: Option<&str>,
    ) -> MemberBudgetSource {
        match spend_member_budget_source(budget_id, default_budget_id) {
            TeamMemberBudgetSource::TeamDefault => MemberBudgetSource::TeamDefault,
            TeamMemberBudgetSource::Custom => MemberBudgetSource::Custom,
            TeamMemberBudgetSource::NoBudget => MemberBudgetSource::NoBudget,
        }
    }
}

pub(super) async fn add(
    engine: &Engine,
    store: &PostgresStore,
    request: &TeamMemberAddRequest,
    auth: &UserAPIKeyAuth,
) -> Result<TeamAddMemberResponse, MemberWriteError> {
    let Some(deps) = engine.deps() else {
        return Err(MemberWriteError::Internal {
            message: String::from("the team member add route is not wired"),
        });
    };
    let client = PrismaClient {
        writer: store,
        reader: store,
        availability: &engine.availability,
    };
    let selection = SpendBudgetSelection {
        reset: &engine.reset,
        database: &engine.database,
    };
    let session = PostgresMemberAdd {
        client,
        settings: &engine.settings,
        params: engine.params.as_ref(),
        budget: &selection,
        timeout: MEMBER_ADD_TX_TIMEOUT,
    };
    let lookup = PostgresMemberResets::new(
        Arc::new(store.clone()),
        engine.deadline_seconds,
        TaskTracker::new(),
    );
    let identity = PostgresMemberIdentity { store };
    let eviction = AuthMembershipEviction {
        invalidation: deps.invalidation,
        inflight: &engine.inflight,
    };
    let available_teams = match &engine.available_teams {
        AvailableTeams::Configured(teams) => Some(teams.as_slice()),
        AvailableTeams::Absent | AvailableTeams::Invalid(_) => None,
    };
    TeamMemberAdd {
        session: Some(&session),
        identity: &identity,
        lookup: &lookup,
        access: deps.access,
        available_teams,
        created_audit: &deps.audit.created,
        membership_audit: &deps.audit.membership,
        team_cache: deps.invalidation,
        user_cache: deps.invalidation,
        membership_eviction: &eviction,
        gauge: Some(&engine.gauge),
        labels: LabelSource::Values {
            settings: &engine.labels,
            end_user_settings: EndUserCostTrackingSettings::default(),
        },
        reset: &engine.reset,
        database: &engine.database,
    }
    .add_members(request, auth)
    .await
}

pub(super) async fn update(
    engine: &Engine,
    store: &PostgresStore,
    request: &TeamMemberUpdateRequest,
    provided: &BTreeMap<String, JsonData>,
    auth: &UserAPIKeyAuth,
) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
    let Some(deps) = engine.deps() else {
        return Err(MemberWriteError::Internal {
            message: String::from("the team member update route is not wired"),
        });
    };
    let info = PostgresTeamInfoStore {
        store,
        availability: &engine.availability,
    };
    let session = PostgresMemberUpdate {
        store,
        timeout: MEMBER_TX_TIMEOUT,
    };
    let budget = SpendMemberBudgetWrite {
        reset: &engine.reset,
        database: &engine.database,
    };
    let zones = ZoneDurations {
        database: &engine.database,
    };
    let runtime = BudgetRuntime {
        durations: &zones,
        now: Utc::now(),
    };
    let policy = SpendPolicy;
    let eviction = AuthMembershipEviction {
        invalidation: deps.invalidation,
        inflight: &engine.inflight,
    };
    let service = TeamMemberUpdate {
        session: Some(&session),
        info: Some(&info),
        access: deps.access,
        general_settings: &engine.general_settings,
        budget_policy: &policy,
        runtime,
        reset: &engine.reset,
        database: &engine.database,
        budget: &budget,
        invalidation: &eviction,
        membership_audit: &deps.audit.membership,
    };
    let input = MemberUpdateInput {
        request,
        team_id: Some(request.base.team_id.as_str()),
        provided,
    };
    service.update_member(&input, auth).await
}
