use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_common_checks::context::{
    EndUserBudgetPort, ResourceGrantPort, TeamOrganizationPort, UserAlertSink,
};
use betterlite_auth::auth_key_budgets::alerts::BudgetAlertSink;
use betterlite_auth::auth_key_budgets::spend::SpendReader;
use betterlite_auth::auth_model_patterns::pattern::ProviderInference;
use betterlite_auth::auth_model_patterns::view::{ModelAccessView, ModelGroupAlias};
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_pricing::catalog::PricingCatalog;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_tag_budgets::cache::TagBudgetCache;
use betterlite_auth::auth_tag_budgets::rows::{BudgetRows, ModelAccessGroupBudgetRow};
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_tenant_budgets::alerts::TenantAlertSink;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_grant_intersection::sources::{GrantSources, ServingGroups};
use betterlite_auth::team_budget_admission::alerts::TeamAlertSink;
use betterlite_auth::team_budget_admission::sources::{
    DefaultBudgetSource, Membership, MembershipSource,
};
use betterlite_config::types::Config;
use betterlite_db::managed_resource_rows::tag::TagTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::key_info::spend::OwnedDurations;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;

use crate::auth::team_budget_admission::TeamBudgetRule;
use crate::router_views::RouterViews;
use crate::router_views::view::RouterView;
use crate::state::ServerState;

use super::PortsInstall;
use super::alerts::CommonAlerts;
use super::budget_rows;
use super::grants::{GrantReads, RouterServing, TeamOrganizations};
use super::model_access::{BundledProvider, RouterDeployments};
use super::pricing::RouterPricing;
use super::resources::ObjectPermissions;
use super::spend::{CentralSpend, EndUserBudgets};

// the rule common_checks carries, with every collaborator built once over the shared rows, caches and cells
pub(crate) struct CheckCollaborators {
    pub(crate) pricing: Arc<dyn PricingCatalog>,
    pub(crate) view: Arc<dyn ModelAccessView>,
    pub(crate) provider: Arc<dyn ProviderInference>,
    pub(crate) serving: Arc<dyn ServingGroups>,
    pub(crate) grants: Arc<dyn GrantSources>,
    pub(crate) team_org: Arc<dyn TeamOrganizationPort>,
    pub(crate) resources: Arc<dyn ResourceGrantPort>,
    pub(crate) end_user_budget: Arc<dyn EndUserBudgetPort>,
    pub(crate) spend: Arc<dyn SpendReader>,
    pub(crate) cache: Arc<dyn TagBudgetCache>,
    pub(crate) tags: Arc<dyn BudgetRows<TagTable>>,
    pub(crate) groups: Arc<dyn BudgetRows<ModelAccessGroupBudgetRow>>,
    pub(crate) user_alerts: Arc<dyn UserAlertSink>,
    pub(crate) tenant_alerts: Arc<dyn TenantAlertSink>,
    pub(crate) global_model_aliases: BTreeMap<String, String>,
    pub(crate) model_group_alias: IndexMap<String, ModelGroupAlias>,
    pub(crate) teams: Arc<TeamBudgetRule>,
}

// the one build's inputs: the shared lookups and caches, the late cells, and the proxy's own clock
pub(super) struct Parts<'build> {
    pub(super) state: &'build Arc<ServerState>,
    pub(super) slot: &'build PortsInstall,
    pub(super) store: Option<&'build Arc<PostgresStore>>,
    pub(super) cache: Arc<dyn TagBudgetCache>,
    pub(super) team_lookup: Arc<TeamLookup>,
    pub(super) org: Arc<OrgLookup>,
    pub(super) users: Arc<UserLookup>,
    pub(super) memberships: Option<Arc<dyn MembershipSource>>,
    pub(super) defaults: Arc<dyn DefaultBudgetSource>,
    pub(super) deadline_seconds: f64,
    pub(super) tasks: &'build TaskTracker,
}

struct RouterParts {
    pricing: Arc<dyn PricingCatalog>,
    view: Arc<dyn ModelAccessView>,
    provider: Arc<dyn ProviderInference>,
    serving: Arc<dyn ServingGroups>,
    global_model_aliases: BTreeMap<String, String>,
    model_group_alias: IndexMap<String, ModelGroupAlias>,
}

struct ReadParts {
    tags: Arc<dyn BudgetRows<TagTable>>,
    groups: Arc<dyn BudgetRows<ModelAccessGroupBudgetRow>>,
    grants: Arc<dyn GrantSources>,
    team_org: Arc<dyn TeamOrganizationPort>,
    resources: Arc<dyn ResourceGrantPort>,
    end_user_budget: Arc<dyn EndUserBudgetPort>,
    spend: Arc<dyn SpendReader>,
}

struct AlertParts {
    user: Arc<dyn UserAlertSink>,
    tenant: Arc<dyn TenantAlertSink>,
    member: Arc<dyn BudgetAlertSink>,
    team: Arc<dyn TeamAlertSink>,
}

pub(super) fn build(parts: Parts<'_>) -> Arc<CheckCollaborators> {
    let router = router_parts(&parts);
    let reads = read_parts(&parts);
    let alerts = alert_parts(&parts);
    let teams = teams(&parts, &router, &reads, &alerts);
    Arc::new(CheckCollaborators {
        pricing: router.pricing,
        view: router.view,
        provider: router.provider,
        serving: router.serving,
        grants: reads.grants,
        team_org: reads.team_org,
        resources: reads.resources,
        end_user_budget: reads.end_user_budget,
        spend: reads.spend,
        cache: parts.cache,
        tags: reads.tags,
        groups: reads.groups,
        user_alerts: alerts.user,
        tenant_alerts: alerts.tenant,
        global_model_aliases: router.global_model_aliases,
        model_group_alias: router.model_group_alias,
        teams,
    })
}

fn router_parts(parts: &Parts<'_>) -> RouterParts {
    let views = Arc::clone(&parts.slot.router);
    let catalog = &parts.state.shared.bundled_catalog;
    let model_group_alias = model_group_alias(&parts.state.config);
    RouterParts {
        pricing: Arc::new(RouterPricing::new(Arc::clone(&views), catalog)),
        view: Arc::new(RouterDeployments::new(
            Arc::clone(&views),
            model_group_alias.clone(),
        )),
        provider: Arc::new(BundledProvider(Arc::clone(catalog))),
        serving: Arc::new(RouterServing { views }),
        global_model_aliases: parts.state.config.sections.pre_call.model_alias_map.clone(),
        model_group_alias,
    }
}

fn read_parts(parts: &Parts<'_>) -> ReadParts {
    let tags = budget_rows::tags(parts.store.cloned(), parts.deadline_seconds, parts.tasks);
    let groups = budget_rows::groups(parts.store.cloned(), parts.deadline_seconds, parts.tasks);
    let budget = Arc::clone(&parts.slot.budget);
    ReadParts {
        grants: Arc::new(GrantReads {
            team_lookup: Arc::clone(&parts.team_lookup),
            users: Arc::clone(&parts.users),
            org: Arc::clone(&parts.org),
            memberships: parts.memberships.clone(),
            cache: Arc::clone(&parts.cache),
            groups: Arc::clone(&groups),
        }),
        team_org: Arc::new(TeamOrganizations {
            lookup: Arc::clone(&parts.team_lookup),
        }),
        resources: Arc::new(ObjectPermissions {
            store: parts.store.cloned(),
            deadline_seconds: parts.deadline_seconds,
            tasks: parts.tasks.clone(),
        }),
        end_user_budget: Arc::new(EndUserBudgets {
            budget: Arc::clone(&budget),
        }),
        spend: Arc::new(CentralSpend { budget }),
        tags,
        groups,
    }
}

fn alert_parts(parts: &Parts<'_>) -> AlertParts {
    let alerts = Arc::new(CommonAlerts {
        alerts: Arc::clone(&parts.slot.alerts),
        tasks: parts.tasks.clone(),
    });
    AlertParts {
        user: Arc::clone(&alerts),
        tenant: Arc::clone(&alerts),
        member: Arc::clone(&alerts),
        team: alerts,
    }
}

fn teams(
    parts: &Parts<'_>,
    router: &RouterParts,
    reads: &ReadParts,
    alerts: &AlertParts,
) -> Arc<TeamBudgetRule> {
    Arc::new(TeamBudgetRule {
        team: None,
        auth: None,
        user_email: None,
        model: RequestedModels::None,
        membership: Membership::Unloaded,
        view: Some(Arc::clone(&router.view)),
        provider: Some(Arc::clone(&router.provider)),
        global_model_aliases: router.global_model_aliases.clone(),
        reader: Some(Arc::clone(&reads.spend)),
        memberships: parts.memberships.clone(),
        defaults: Some(Arc::clone(&parts.defaults)),
        member_alerts: Some(Arc::clone(&alerts.member)),
        team_alerts: Some(Arc::clone(&alerts.team)),
        durations: Some(durations()),
        clock: chrono::Utc::now,
    })
}

fn durations() -> Arc<dyn DurationParser + Send + Sync> {
    Arc::new(OwnedDurations {
        zones: TimeZoneDatabase::from_env(),
    })
}

// the router's current view, read at call time so a router installed after the build is seen
pub(super) fn current_router(views: &Mutex<Option<Arc<RouterViews>>>) -> Option<RouterView> {
    let views = views.lock().unwrap_or_else(PoisonError::into_inner).clone();
    views.and_then(|views| views.current())
}

// deployment_catalog.model_group_alias as the model checks read it
fn model_group_alias(config: &Config) -> IndexMap<String, ModelGroupAlias> {
    config
        .sections
        .deployment_catalog
        .model_group_alias
        .iter()
        .map(|(name, alias)| {
            (
                name.clone(),
                ModelGroupAlias {
                    model: alias.model.clone(),
                    hidden: alias.hidden,
                },
            )
        })
        .collect()
}
