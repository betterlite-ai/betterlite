use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::admitted_user::{AdmittedUserError, DelegatedHuman};
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::auth_key_budgets::spend::{SpendReadError, SpendReader};
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::GatewayOrgCache;
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::current_spend::SpendQuery;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::types::Config;
use betterlite_mcp::access::{AccessSettings, McpAccess};
use betterlite_mcp::ceilings::Ceilings;
use betterlite_mcp::ceilings::live::LiveCeilingReads;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_grants::ServerGrants;
use betterlite_mcp::server_grants::db_reads::DbGrantReads;
use betterlite_server_mcp::mcp::source_reads::LiveAccessReads;
use rust_decimal::Decimal;

use super::scope::{AgentOnly, RegistryExpansion, RosterPermissions};
use super::{SharedAccessGroups, UserReload};
use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::budget_services::BudgetServices;
use crate::state::central_auth_checks::build::tracker;
use crate::state::shared::{Shared, shared_stores};

type TeamGrants<'db> = DbGrantReads<'db, RosterPermissions<'db>, RegistryExpansion<'db>>;
type SourceCeilings<'db> =
    LiveCeilingReads<TeamGrants<'db>, SharedAccessGroups, RegistryExpansion<'db>, AgentOnly>;

pub(super) struct Roster {
    groups: SharedAccessGroups,
    settings: AccessSettings,
    servers: SharedRegistry,
    budget: Arc<BudgetServices>,
    organizations: Option<OrgLookup>,
}

impl Roster {
    pub(super) fn new(config: &Config, shared: &Shared, groups: &SharedAccessGroups) -> Self {
        let organizations = shared_stores(shared).map(|stores| OrgLookup {
            store: Some(Arc::new(DatabaseOrgStore {
                reader: stores.reader.as_ref().clone(),
                writer: stores.writer.as_ref().clone(),
                availability: stores.availability,
                default_deadline_seconds: config.sections.database_failures.deadline_seconds,
                tracker: Arc::new(tracker()),
                tasks: shared.http.tracker.clone(),
            })),
            cache: Arc::new(GatewayOrgCache {
                cache: Arc::clone(&shared.auth_cache),
            }),
            in_memory_ttl: config.sections.auth_org_lookup.in_memory_ttl,
        });
        Self {
            organizations,
            groups: groups.clone(),
            settings: config.sections.mcp_access_requirements.clone(),
            servers: Arc::clone(&shared.mcp_registry.servers),
            budget: Arc::clone(&shared.budget),
        }
    }

    pub(super) async fn sources(
        &self,
        reload: &UserReload,
        users: &UserLookup,
        human: &UserAPIKeyAuth,
        allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> Vec<UserAPIKeyAuth> {
        // The source walk only checks hard budgets, never membership defaults or model scope.
        let rule = TeamBudgetRule::default();
        let models = ModelAccessContext {
            view: None,
            global_model_aliases: &BTreeMap::new(),
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: 0,
        };
        let mut team_budget = rule.admission(&models);
        team_budget.reader = self;
        let reads = LiveAccessReads {
            teams: &self.groups.teams,
            team_budget: &team_budget,
            org_budget: &TenantAdmission {
                reader: self,
                alerts: None,
            },
            organizations: self.organizations.as_ref(),
            permissions: RosterPermissions(&self.groups.teams),
            managed_ceilings: AgentAccessGroups {
                reads: self.groups.clone(),
            },
        };
        let access = McpAccess {
            settings: self.settings.clone(),
            reads,
            registry: AgentOnly,
            grants: self.grants(users),
            ceilings: self.ceilings(users),
            human: BorrowedHuman(reload),
        };
        access
            .admitted_subject_sources(human, allowed_team_ids)
            .await
    }

    fn ceilings<'db>(&'db self, users: &'db UserLookup) -> Ceilings<SourceCeilings<'db>> {
        let reads = LiveCeilingReads {
            grants: self.grants(users),
            groups: AgentAccessGroups {
                reads: self.groups.clone(),
            },
            expansion: RegistryExpansion(&self.servers),
            marks: AgentOnly,
        };
        Ceilings { reads }
    }

    fn grants<'db>(&'db self, users: &'db UserLookup) -> ServerGrants<TeamGrants<'db>> {
        ServerGrants {
            reads: DbGrantReads {
                permissions: RosterPermissions(&self.groups.teams),
                registry: RegistryExpansion(&self.servers),
                teams: &self.groups.teams,
                users,
                servers: &self.servers,
                server_rows: None,
            },
        }
    }
}

#[async_trait]
impl SpendReader for Roster {
    async fn read_spend(&self, query: &SpendQuery<'_>) -> Result<Decimal, SpendReadError> {
        let counters =
            self.budget
                .spend_counters()
                .ok_or_else(|| SpendReadError::Unverifiable {
                    counter_key: query.counter_key.to_owned(),
                })?;
        counters
            .reader
            .read_spend(
                query.counter_key,
                query.fallback_spend,
                query.max_budget.unwrap_or(Decimal::MAX),
            )
            .await
    }
}

// McpAccess takes its human by value, but session contexts and agent grants must use the same reload.
struct BorrowedHuman<'deps>(&'deps UserReload);

impl DelegatedHuman for BorrowedHuman<'_> {
    fn reload_admitted_user(
        &self,
        user_id: &str,
        requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AdmittedUserError>> + Send {
        self.0.reload_admitted_user(user_id, requires_fresh_policy)
    }
}
