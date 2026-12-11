use super::{
    effects,
    policy::Policy,
    services::{self, Services},
};
use crate::state::ServerState;
use betterlite_auth::{
    auth_identity::records::Principal, auth_model_patterns::decision::ModelAccessContext,
    resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::{
    auxiliary_repository::repository::PrismaClient, database_replica::availability::Availability,
    mcp::table_access::store::McpTableStore,
};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_base::{
    key_fields::{
        bulk::{BulkUpdateKeyResponse, BulkUpdateTeamKeysRequest},
        decode::TypedValue,
    },
    team_access::access::TeamAccess,
};
use betterlite_server_management::{
    key_bulk_update::{
        Batch, bulk_update_keys, error::BulkError, runtime::NativeRuntime,
        team::bulk_update_team_keys,
    },
    key_create_caller::CreateCaller,
    key_limit_policy::upperbound::TimeContext,
    key_patch_policy::deps::PatchDeps,
    key_policy_fields::hooks::KeyHooks,
    key_reassignment::team_change::TeamChangeDeps,
    key_update_write::{
        UpdateContext,
        effects::{UpdateEffects, UpdatedDelivery},
        teams::TeamServices,
    },
    team_fields::rows::GeneralSettingsMap,
};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::RwLock;
use tokio_util::task::TaskTracker;
pub(super) const UNAVAILABLE: BulkError = BulkError::Http {
    status: 500,
    message: "bulk update dependencies are unavailable",
};

pub(super) enum Input {
    Ordinary(TypedValue),
    Team(Box<BulkUpdateTeamKeysRequest>),
}
pub(super) struct Call<'call> {
    pub(super) auth: &'call UserAPIKeyAuth,
    pub(super) principal: &'call Principal,
    pub(super) input: &'call Input,
    pub(super) tasks: &'call TaskTracker,
    pub(super) hooks: &'call KeyHooks,
    pub(super) delivery: &'call Arc<dyn UpdatedDelivery>,
    pub(super) changed_by: Option<&'call str>,
}

#[cfg_attr(test, mutants::skip)]
pub(super) async fn execute(
    state: &Arc<ServerState>,
    call: Call<'_>,
) -> Result<BulkUpdateKeyResponse, BulkError> {
    let caller = CreateCaller::from_auth(call.auth).map_err(|_source| UNAVAILABLE)?;
    if matches!(call.input, Input::Ordinary(_)) && !caller.is_proxy_admin() {
        return Err(BulkError::Http {
            status: 403,
            message: "bulk key updates require a proxy administrator",
        });
    }
    let services = services::resolve(state, call.tasks)?;
    let executor = Executor {
        state,
        call: &call,
        services: &services,
        caller: &caller,
    };
    executor.with_policy().await
}

pub(super) struct Executor<'run> {
    pub(super) state: &'run Arc<ServerState>,
    pub(super) call: &'run Call<'run>,
    pub(super) services: &'run Services,
    pub(super) caller: &'run CreateCaller,
}

impl Executor<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn with_policy(&self) -> Result<BulkUpdateKeyResponse, BulkError> {
        let availability = Availability::default();
        let client = PrismaClient {
            writer: &self.services.store,
            reader: &self.services.store,
            availability: &availability,
        };
        let registry = Arc::new(RwLock::new(ServerRegistry::new(
            RegistrySettings {
                public_mcp_servers: Vec::new(),
                public_hub_strict: false,
                internal_ip_ranges: None,
            },
            Vec::new(),
            Vec::new(),
        )));
        let rows = McpTableStore::new(Some(client), redis_config_change_publisher(None))
            .map_err(|_source| UNAVAILABLE)?;
        let policy = Policy {
            teams: &self.services.central.team_lookup,
            client,
            registry: &registry,
            rows: &rows,
        };
        self.with_deps(client, &policy).await
    }

    #[cfg_attr(test, mutants::skip)]
    async fn with_deps(
        &self,
        client: PrismaClient<'_>,
        policy: &Policy<'_>,
    ) -> Result<BulkUpdateKeyResponse, BulkError> {
        let zones = TimeZoneDatabase::from_env();
        let now = Utc::now();
        let deps = PatchDeps {
            caller: self.caller,
            auth: self.call.auth,
            principal: self.call.principal,
            client: Some(client),
            checks: policy,
            grants: policy,
            settings: &GeneralSettingsMap {
                entries: BTreeMap::new(),
            },
            reset: &self.state.config.sections.budget_reset,
            clocks: ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            timezones: &zones,
            llm_router_present: !self.state.config.model_list.is_empty(),
        };
        self.with_teams(&deps).await
    }

    #[cfg_attr(test, mutants::skip)]
    async fn with_teams(&self, deps: &PatchDeps<'_>) -> Result<BulkUpdateKeyResponse, BulkError> {
        let access = TeamAccess::from(Arc::clone(&self.services.users));
        let collaborators = &self.services.central.collaborators;
        let model_context = ModelAccessContext {
            view: Some(collaborators.view.as_ref()),
            global_model_aliases: &collaborators.global_model_aliases,
            compaction: None,
            provider: collaborators.provider.as_ref(),
            max_recurse_depth: 5,
        };
        let teams = TeamServices {
            lookup: &self.services.central.team_lookup,
            reads: &self.services.reads,
            change: TeamChangeDeps {
                access: &access,
                teams: Some(&self.services.central.team_lookup),
                context: &model_context,
            },
        };
        effects::with_models(self, deps, &teams).await
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) async fn with_runtime(
        &self,
        deps: &PatchDeps<'_>,
        teams: &TeamServices<'_>,
        effects: &dyn UpdateEffects,
    ) -> Result<BulkUpdateKeyResponse, BulkError> {
        let limits = &self.state.config.sections.key_limit_policy;
        let runtime = NativeRuntime {
            context: UpdateContext {
                deps,
                teams,
                hooks: self.call.hooks,
                upperbound: limits.upperbound_key_generate_params.as_ref(),
                time: TimeContext {
                    now: deps.clocks.reset_now,
                    timezone: None,
                    database: deps.timezones,
                },
                existing: None,
                effects,
                changed_by: self.call.changed_by,
            },
        };
        let batch = Batch {
            runtime: &runtime,
            principal: self.call.principal,
            admin: deps.caller.is_proxy_admin(),
            database: true,
            now: deps.clocks.reset_now,
        };
        match self.call.input {
            Input::Ordinary(input) => Box::pin(bulk_update_keys(input, &batch)).await,
            Input::Team(data) => Box::pin(bulk_update_team_keys(data, &batch)).await,
        }
    }
}
