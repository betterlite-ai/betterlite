use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::membership_load::rows::{DatabaseTeamMembership, TeamMembershipRows as _};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::sources::{Membership, MembershipSource};
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use chrono::Utc;
use tokio_util::task::TaskTracker;

use self::cache::Uncached;
use crate::app::spend::cli_writer_store;
use crate::auth::entity_model_access::EntityModelRule;
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::state::ServerState;

mod cache;

pub(crate) fn production_rule(
    state: &Arc<ServerState>,
    key: &UserAPIKeyAuth,
    tasks: &TaskTracker,
) -> Arc<EntityModelRule> {
    let store = cli_writer_store(state).unwrap_or_else(|| Arc::new(PostgresStore { pool: None }));
    let context = ReadContext {
        default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        tracker: Arc::new(DbLookupStallTracker {
            clock: SystemClock,
            last_hit: Mutex::new(None),
        }),
        tasks: tasks.clone(),
    };
    Arc::new(EntityModelRule {
        key: Some(key.clone()),
        user: None,
        org: None,
        model: RequestedModels::None,
        view: None,
        provider: None,
        global_model_aliases: BTreeMap::new(),
        teams: Some(Arc::new(teams(&store, &context))),
        projects: Some(Arc::new(OrgLookup {
            store: Some(Arc::new(DatabaseOrgStore {
                reader: store.as_ref().clone(),
                writer: store.as_ref().clone(),
                availability: Arc::new(Availability::default()),
                default_deadline_seconds: context.default_deadline_seconds,
                tracker: Arc::clone(&context.tracker),
                tasks: context.tasks.clone(),
            })),
            cache: Arc::new(Uncached),
            in_memory_ttl: 0.0,
        })),
        member_checks: Arc::new(member_checks(&store, &context)),
        now: timestamp,
    })
}

fn member_checks(store: &Arc<PostgresStore>, context: &ReadContext) -> TeamBudgetRule {
    let rows = MembershipRows(DatabaseTeamMembership {
        writer: Arc::clone(store),
        reader: Arc::clone(store),
        availability: Arc::new(Availability::default()),
        default_deadline_seconds: context.default_deadline_seconds,
        tracker: Arc::clone(&context.tracker),
        tasks: context.tasks.clone(),
    });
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
        memberships: Some(Arc::new(rows)),
        defaults: None,
        member_alerts: None,
        team_alerts: None,
        durations: None,
        clock: Utc::now,
    }
}

fn teams(store: &PostgresStore, context: &ReadContext) -> TeamLookup {
    let permission = Arc::new(BoundedPermissionStore {
        table: Arc::new(PermissionTable {
            reader: store.clone(),
            writer: store.clone(),
            availability: Arc::new(Availability::default()),
            use_writer: false,
        }),
        context: ReadContext {
            default_deadline_seconds: context.default_deadline_seconds,
            tracker: Arc::clone(&context.tracker),
            tasks: context.tasks.clone(),
        },
    });
    TeamLookup {
        cache: Arc::new(Uncached),
        permission_cache: Arc::new(Uncached),
        database: Some(TeamDatabase {
            store: Arc::new(DatabaseTeamStore {
                reader: store.clone(),
                writer: store.clone(),
                availability: Arc::new(Availability::default()),
                default_deadline_seconds: context.default_deadline_seconds,
                tracker: Arc::clone(&context.tracker),
                tasks: context.tasks.clone(),
            }),
            permission_reader: Arc::<BoundedPermissionStore<PermissionTable>>::clone(&permission),
            permission_writer: permission,
        }),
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
