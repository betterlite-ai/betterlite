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
use betterlite_prometheus::no_op_metric::NoOpMetric;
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
use super::engine::{Engine, RouteDeps};

// The three collaborators a call cannot run without; a server missing one answers 500.
fn route_deps<'engine>(
    engine: &'engine Engine,
    route: &str,
) -> Result<RouteDeps<'engine>, MemberWriteError> {
    let Some(deps) = engine.deps() else {
        return Err(MemberWriteError::Internal {
            message: format!("the team member {route} route is not wired"),
        });
    };
    Ok(deps)
}

fn membership_eviction<'engine>(
    engine: &'engine Engine,
    deps: &RouteDeps<'engine>,
) -> AuthMembershipEviction<'engine> {
    AuthMembershipEviction {
        invalidation: deps.invalidation,
        inflight: &engine.inflight,
    }
}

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
    let deps = route_deps(engine, "add")?;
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
    let eviction = membership_eviction(engine, &deps);
    add_service(engine, &session, &lookup, &identity, &eviction, deps)
        .add_members(request, auth)
        .await
}

fn add_service<'deps>(
    engine: &'deps Engine,
    session: &'deps PostgresMemberAdd<'deps>,
    lookup: &'deps PostgresMemberResets,
    identity: &'deps PostgresMemberIdentity<'deps>,
    eviction: &'deps AuthMembershipEviction<'deps>,
    deps: RouteDeps<'deps>,
) -> TeamMemberAdd<'deps, NoOpMetric> {
    TeamMemberAdd {
        session: Some(session),
        identity,
        lookup,
        access: deps.access,
        available_teams: available_teams(engine),
        created_audit: &deps.audit.created,
        membership_audit: &deps.audit.membership,
        team_cache: deps.invalidation,
        user_cache: deps.invalidation,
        membership_eviction: eviction,
        gauge: Some(&engine.gauge),
        labels: LabelSource::Values {
            settings: &engine.labels,
            end_user_settings: EndUserCostTrackingSettings::default(),
        },
        reset: &engine.reset,
        database: &engine.database,
    }
}

fn available_teams(engine: &Engine) -> Option<&[String]> {
    match &engine.available_teams {
        AvailableTeams::Configured(teams) => Some(teams.as_slice()),
        AvailableTeams::Absent | AvailableTeams::Invalid(_) => None,
    }
}

// The update's collaborators, built once so the service literal stays short.
struct UpdateWiring<'deps> {
    engine: &'deps Engine,
    deps: RouteDeps<'deps>,
    info: PostgresTeamInfoStore<'deps>,
    session: PostgresMemberUpdate<'deps>,
    budget: SpendMemberBudgetWrite<'deps>,
    zones: ZoneDurations<'deps>,
    policy: SpendPolicy,
    eviction: AuthMembershipEviction<'deps>,
}

impl<'deps> UpdateWiring<'deps> {
    fn new(engine: &'deps Engine, store: &'deps PostgresStore) -> Result<Self, MemberWriteError> {
        let deps = route_deps(engine, "update")?;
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
        let eviction = membership_eviction(engine, &deps);
        Ok(Self {
            engine,
            deps,
            info,
            session,
            budget,
            zones,
            policy: SpendPolicy,
            eviction,
        })
    }

    fn service(&self) -> TeamMemberUpdate<'_> {
        TeamMemberUpdate {
            session: Some(&self.session),
            info: Some(&self.info),
            access: self.deps.access,
            general_settings: &self.engine.general_settings,
            budget_policy: &self.policy,
            runtime: BudgetRuntime {
                durations: &self.zones,
                now: Utc::now(),
            },
            reset: &self.engine.reset,
            database: &self.engine.database,
            budget: &self.budget,
            invalidation: &self.eviction,
            membership_audit: &self.deps.audit.membership,
        }
    }
}

pub(super) async fn update(
    engine: &Engine,
    store: &PostgresStore,
    request: &TeamMemberUpdateRequest,
    provided: &BTreeMap<String, JsonData>,
    auth: &UserAPIKeyAuth,
) -> Result<TeamMemberUpdateResponse, MemberWriteError> {
    let wiring = UpdateWiring::new(engine, store)?;
    let input = MemberUpdateInput {
        request,
        team_id: Some(request.base.team_id.as_str()),
        provided,
    };
    wiring.service().update_member(&input, auth).await
}
