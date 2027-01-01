use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::membership_load::rows::{DatabaseTeamMembership, TeamMembershipRows as _};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::sources::{Membership, MembershipSource};
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_error::proxy_exception::ProxyException;
use chrono::Utc;
use tokio_util::task::TaskTracker;

use self::cache::Uncached;
use self::view::{ProviderCatalog, access_view};
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::state::ServerState;
use crate::state::central_auth_checks::build::serving_team_database;
use crate::state::shared::routed_stores;

mod cache;
mod tests;
pub(crate) mod view;

pub(crate) fn production_rule<Catalog>(
    state: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    tasks: &TaskTracker,
    catalog: Option<&Catalog>,
) -> Result<Arc<EntityModelRule>, Box<ProxyException>>
where
    Catalog: CredentialCatalog<Error = ProxyException>,
{
    let stores = routed_stores(state)
        .unwrap_or_else(|| RoutedStores::writer_only(Arc::new(PostgresStore { pool: None })));
    let context = ReadContext {
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::clone(&state.lookup_stalls),
        tasks: tasks.clone(),
    };
    let membership_rule = member_rule(&stores, &context);
    let provider = ProviderCatalog(Arc::clone(&state.shared.model_cost));
    let projects = OrgLookup {
        store: Some(Arc::new(DatabaseOrgStore {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            default_deadline_seconds: context.default_deadline_seconds,
            tracker: Arc::clone(&context.tracker),
            tasks: context.tasks.clone(),
        })),
        cache: Arc::new(Uncached),
        in_memory_ttl: 0.0,
    };
    Ok(Arc::new(EntityModelRule {
        key: Some(key.clone()),
        user: None,
        org: None,
        model: RequestedModels::None,
        view: Some(Arc::new(access_view(catalog, &state.config)?)),
        provider: Some(Arc::new(provider)),
        global_model_aliases: state.config.sections.pre_call.model_alias_map.clone(),
        teams: Some(Arc::new(teams(state, &stores, tasks))),
        projects: Some(Arc::new(projects)),
        member_checks: Arc::new(membership_rule),
        now: timestamp,
    }))
}

fn member_rule(stores: &RoutedStores, context: &ReadContext) -> TeamBudgetRule {
    let membership = DatabaseTeamMembership {
        reader: Arc::clone(&stores.reader),
        writer: Arc::clone(&stores.writer),
        availability: Arc::clone(&stores.availability),
        default_deadline_seconds: context.default_deadline_seconds,
        tracker: Arc::clone(&context.tracker),
        tasks: context.tasks.clone(),
    };
    TeamBudgetRule {
        team: None,
        auth: None,
        user_email: None,
        model: RequestedModels::None,
        membership: Membership::Unloaded,
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        reader: None,
        memberships: Some(Arc::new(MembershipRows(membership))),
        defaults: None,
        member_alerts: None,
        team_alerts: None,
        durations: None,
        clock: Utc::now,
    }
}

fn teams(state: &ServerState, stores: &RoutedStores, tasks: &TaskTracker) -> TeamLookup {
    TeamLookup {
        cache: Arc::new(Uncached),
        permission_cache: Arc::new(Uncached),
        database: Some(serving_team_database(
            &state.end_user_identity.validation.settings,
            stores,
            tasks,
        )),
        provisioner: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}

fn timestamp() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
}

struct MembershipRows(DatabaseTeamMembership);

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
