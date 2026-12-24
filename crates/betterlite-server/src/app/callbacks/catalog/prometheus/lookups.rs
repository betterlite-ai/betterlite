use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::keys::CacheKey;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, OrgLookup, get_org_object};
use betterlite_auth::auth_org_lookup::ports::{GatewayOrgCache, OrgStore};
use betterlite_auth::auth_org_lookup::store::DatabaseOrgStore;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::{LiteLLMBudgetTable, Timestamp};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::prometheus::budget_gauges::lists::BudgetTableSnapshot;
use betterlite_logging::prometheus::budget_lookups::lookups::{
    BudgetLookupError, BudgetLookups, UserLookupOptions,
};
use betterlite_logging::prometheus::budget_lookups::records::{
    CachedEndUser, KeyRecord, OrgRecord, TeamRecord, UserRecord,
};
use betterlite_server_management::team_info::source::TeamInfoStore as _;
use betterlite_server_management::team_info::source::postgres::PostgresTeamInfoStore;
use serde::Deserialize;

use crate::state::central_auth_checks::build::{GatewayCache, tracker};
use crate::state::end_user_identity::{ResolverSettings, user_lookup};
use crate::state::shared::Shared;

use super::teams::team_lookup;

const NO_USER_LOOKUP: &str = "the user lookup is unavailable";

// the one column PrometheusLogger reads off the cached key object
#[derive(Deserialize)]
struct CachedKey {
    budget_reset_at: Option<Timestamp>,
}

// get_team_object, get_org_object, get_key_object and get_user_object over proxy_server's prisma_client and user_api_key_cache
pub struct SharedBudgetLookups {
    teams: TeamLookup,
    orgs: OrgLookup,
    users: Option<Arc<UserLookup>>,
    cache: Arc<GatewayCache>,
    database: Option<Arc<PostgresStore>>,
    availability: Availability,
}

impl SharedBudgetLookups {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let settings = ResolverSettings {
            registry: config.sections.end_user_registry.clone(),
            cache: config.sections.auth_cache,
            deadline_seconds: config.sections.database_failures.deadline_seconds,
            defaults: config
                .sections
                .auth_user_lookup
                .default_internal_user_params
                .clone(),
        };
        let tasks = &shared.http.tracker;
        let orgs = OrgLookup {
            store: shared.db.as_ref().map(|store| -> Arc<dyn OrgStore> {
                Arc::new(DatabaseOrgStore {
                    reader: store.as_ref().clone(),
                    writer: store.as_ref().clone(),
                    availability: Arc::new(Availability::default()),
                    default_deadline_seconds: settings.deadline_seconds,
                    tracker: Arc::new(tracker()),
                    tasks: tasks.clone(),
                })
            }),
            cache: Arc::new(GatewayOrgCache {
                cache: Arc::clone(&shared.auth_cache),
            }),
            in_memory_ttl: config.sections.auth_org_lookup.in_memory_ttl,
        };
        let routed = shared.db.clone().map(RoutedStores::writer_only);
        Self {
            teams: team_lookup(config, shared, &settings),
            orgs,
            users: user_lookup(routed.as_ref(), &shared.auth_cache, &settings, tasks),
            cache: Arc::clone(&shared.auth_cache),
            database: shared.db.clone(),
            availability: Availability::default(),
        }
    }
}

// LiteLLM_BudgetTable declares no budget_reset_at, so a joined budget row carries none
const fn snapshot(table: &LiteLLMBudgetTable) -> BudgetTableSnapshot {
    BudgetTableSnapshot {
        max_budget: table.max_budget,
        budget_reset_at: None,
    }
}

#[async_trait]
impl BudgetLookups for SharedBudgetLookups {
    fn database_configured(&self) -> bool {
        self.database.is_some()
    }

    async fn team_info(&self, team_id: &str) -> Result<TeamRecord, BudgetLookupError> {
        let request = TeamRequest {
            team_id,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: false,
        };
        let team = get_team_object(&self.teams, request)
            .await
            .map_err(|error| BudgetLookupError {
                message: error.to_string(),
            })?;
        let fields = team.team.fields;
        Ok(TeamRecord {
            budget_reset_at: fields.budget_reset_at.map(Timestamp::utc),
            max_budget: fields.base.max_budget,
        })
    }

    async fn org_info(
        &self,
        org_id: &str,
        include_budget_table: bool,
    ) -> Result<Option<OrgRecord>, BudgetLookupError> {
        let found = get_org_object(
            &self.orgs,
            OrgId::Text(org_id.to_owned()),
            include_budget_table,
        )
        .await
        .map_err(|error| BudgetLookupError {
            message: error.to_string(),
        })?;
        Ok(found.map(|org| OrgRecord {
            spend: Some(org.spend),
            litellm_budget_table: org.litellm_budget_table.as_ref().map(snapshot),
            organization_alias: org.organization_alias,
        }))
    }

    // PrometheusLogger only ever asks with check_cache_only=True, so the key is read from user_api_key_cache alone
    async fn key_info(
        &self,
        hashed_token: &str,
        _check_cache_only: bool,
    ) -> Result<KeyRecord, BudgetLookupError> {
        if self.database.is_none() {
            return Err(BudgetLookupError {
                message: KeyLookupError::NoDatabase.to_string(),
            });
        }
        let cached = self
            .cache
            .async_get_typed::<CachedKey>(hashed_token, false)
            .await
            .map_err(|error| BudgetLookupError {
                message: error.to_string(),
            })?;
        let Some(key) = cached else {
            let missing = KeyLookupError::NotInCache {
                key: hashed_token.to_owned(),
            };
            return Err(BudgetLookupError {
                message: missing.to_string(),
            });
        };
        Ok(KeyRecord {
            budget_reset_at: key.budget_reset_at.map(Timestamp::utc),
        })
    }

    async fn user_info(
        &self,
        user_id: &str,
        options: UserLookupOptions,
    ) -> Result<Option<UserRecord>, BudgetLookupError> {
        let Some(users) = self.users.as_ref() else {
            return Err(BudgetLookupError {
                message: NO_USER_LOOKUP.to_owned(),
            });
        };
        let request = UserLookupRequest {
            user_id: Some(user_id),
            sso_user_id: None,
            user_email: None,
            user_id_upsert: options.user_id_upsert,
            check_db_only: Some(options.check_db_only),
        };
        let found = users
            .get_user_object(request)
            .await
            .map_err(|error| BudgetLookupError {
                message: error.to_string(),
            })?;
        Ok(found.map(|user| UserRecord {
            budget_reset_at: user.budget_reset_at.map(Timestamp::utc),
            max_budget: user.max_budget,
            user_email: user.user_email,
            user_alias: user.user_alias,
        }))
    }

    async fn cached_customer(
        &self,
        end_user_id: &str,
    ) -> Result<Option<CachedEndUser>, BudgetLookupError> {
        let key = CacheKey::EndUserId(end_user_id).render();
        let found = self
            .cache
            .async_get_typed::<LiteLLMEndUserTable>(&key, false)
            .await
            .map_err(|error| BudgetLookupError {
                message: error.to_string(),
            })?;
        Ok(found.map(|row| CachedEndUser {
            spend: row.spend,
            litellm_budget_table: row.litellm_budget_table.as_ref().map(snapshot),
        }))
    }

    // BudgetRepository(prisma_client).table.find_unique: the full row, so its budget_reset_at comes along
    async fn default_customer_budget(
        &self,
        budget_id: &str,
    ) -> Result<Option<BudgetTableSnapshot>, BudgetLookupError> {
        let Some(database) = self.database.as_deref() else {
            return Ok(None);
        };
        let rows = PostgresTeamInfoStore {
            store: database,
            availability: &self.availability,
        };
        let found = rows
            .budget(budget_id)
            .await
            .map_err(|error| BudgetLookupError {
                message: error.to_string(),
            })?;
        Ok(found.map(|row| BudgetTableSnapshot {
            max_budget: row.budget.max_budget,
            budget_reset_at: row.budget_reset_at.map(Timestamp::utc),
        }))
    }
}
