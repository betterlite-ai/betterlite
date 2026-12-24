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
use betterlite_server_management::team_member_writes::error::{InternalFailure, MemberWriteError};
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
    route: &'static str,
) -> Result<RouteDeps<'engine>, MemberWriteError> {
    let Some(deps) = engine.deps() else {
        return Err(MemberWriteError::Internal(InternalFailure::Unwired {
            route,
        }));
    };
    Ok(deps)
}

const fn membership_eviction<'engine>(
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

// The add's long-lived collaborators, built once so the service literal stays short.
pub(super) struct AddWiring<'deps> {
    engine: &'deps Engine,
    store: &'deps PostgresStore,
    deps: RouteDeps<'deps>,
    lookup: PostgresMemberResets,
    identity: PostgresMemberIdentity<'deps>,
    selection: SpendBudgetSelection<'deps>,
    eviction: AuthMembershipEviction<'deps>,
}

impl<'deps> AddWiring<'deps> {
    pub(super) fn new(
        engine: &'deps Engine,
        store: &'deps PostgresStore,
    ) -> Result<Self, MemberWriteError> {
        let deps = route_deps(engine, "add")?;
        let lookup = PostgresMemberResets::new(
            Arc::new(store.clone()),
            engine.deadline_seconds,
            TaskTracker::new(),
        );
        let eviction = membership_eviction(engine, &deps);
        Ok(Self {
            engine,
            store,
            deps,
            lookup,
            identity: PostgresMemberIdentity { store },
            selection: SpendBudgetSelection {
                reset: &engine.reset,
                database: &engine.database,
            },
            eviction,
        })
    }

    pub(super) async fn add(
        &self,
        request: &TeamMemberAddRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<TeamAddMemberResponse, MemberWriteError> {
        let defaults = self.engine.defaults.users();
        let session = PostgresMemberAdd {
            client: PrismaClient {
                writer: self.store,
                reader: self.store,
                availability: &self.engine.availability,
            },
            settings: &self.engine.settings,
            params: defaults.params.as_ref(),
            budget: &self.selection,
            timeout: MEMBER_ADD_TX_TIMEOUT,
        };
        self.service(&session, &defaults.available_teams)?
            .add_members(request, auth)
            .await
    }

    fn service<'service>(
        &'service self,
        session: &'service PostgresMemberAdd<'_>,
        configured: &'service AvailableTeams,
    ) -> Result<TeamMemberAdd<'service, NoOpMetric>, MemberWriteError> {
        let available_teams = match configured {
            AvailableTeams::Configured(teams) => Some(teams.as_slice()),
            AvailableTeams::Absent => None,
            AvailableTeams::Invalid(defect) => {
                tracing::error!(error = %defect, "the available_teams setting is invalid");
                return Err(MemberWriteError::from(InternalFailure::from(
                    defect.clone(),
                )));
            }
        };
        Ok(TeamMemberAdd {
            session: Some(session),
            identity: &self.identity,
            lookup: &self.lookup,
            access: self.deps.access,
            available_teams,
            created_audit: &self.deps.audit.created,
            membership_audit: &self.deps.audit.membership,
            team_cache: self.deps.invalidation,
            user_cache: self.deps.invalidation,
            membership_eviction: &self.eviction,
            gauge: Some(&self.engine.gauge),
            labels: LabelSource::Values {
                settings: &self.engine.labels,
                end_user_settings: EndUserCostTrackingSettings::default(),
            },
            reset: &self.engine.reset,
            database: &self.engine.database,
        })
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

impl UpdateWiring<'_> {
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
    let deps = route_deps(engine, "update")?;
    let wiring = UpdateWiring {
        engine,
        info: PostgresTeamInfoStore {
            store,
            availability: &engine.availability,
        },
        session: PostgresMemberUpdate {
            store,
            timeout: MEMBER_TX_TIMEOUT,
        },
        budget: SpendMemberBudgetWrite {
            reset: &engine.reset,
            database: &engine.database,
        },
        zones: ZoneDurations {
            database: &engine.database,
        },
        policy: SpendPolicy,
        eviction: membership_eviction(engine, &deps),
        deps,
    };
    let input = MemberUpdateInput {
        request,
        team_id: Some(request.base.team_id.as_str()),
        provided,
    };
    wiring.service().update_member(&input, auth).await
}
