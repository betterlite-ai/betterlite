use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::usage_report::ModelBudgetUsage;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_server_management::key_info::source::{
    KeyInfoRow, KeyInfoSource, KeyInfoSourceError,
};
use betterlite_server_management::key_info::spend::{KeySpend, KeySpendError, WindowSpendRequest};
use betterlite_server_management::key_info::usage::window_max_budget;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use super::Input;

pub(super) struct ScriptedSource {
    live: Option<KeyInfoRow>,
    deleted: Option<KeyInfoRow>,
    aliases: Vec<KeyInfoRow>,
    rows: Vec<KeyInfoRow>,
}

impl ScriptedSource {
    pub(super) fn new(input: &Input) -> Self {
        Self {
            live: input.live.clone(),
            deleted: input.deleted.clone(),
            aliases: input.alias_rows.clone(),
            rows: input.rows.clone(),
        }
    }
}

impl KeyInfoSource for ScriptedSource {
    async fn find_live(&self, _hashed_key: &str) -> Result<Option<KeyInfoRow>, KeyInfoSourceError> {
        Ok(self.live.clone())
    }

    async fn find_deleted(
        &self,
        _hashed_key: Option<&str>,
    ) -> Result<Option<KeyInfoRow>, KeyInfoSourceError> {
        Ok(self.deleted.clone())
    }

    async fn find_by_aliases(
        &self,
        _aliases: &[String],
    ) -> Result<Vec<KeyInfoRow>, KeyInfoSourceError> {
        Ok(self.aliases.clone())
    }

    async fn find_by_tokens(
        &self,
        _tokens: &[String],
    ) -> Result<Vec<KeyInfoRow>, KeyInfoSourceError> {
        Ok(self.rows.clone())
    }

    async fn attach_object_permission(
        &self,
        _row: &mut KeyInfoRow,
    ) -> Result<(), KeyInfoSourceError> {
        Ok(())
    }
}

pub(super) struct ScriptedSpend {
    windows: BTreeMap<String, Decimal>,
    model_spend: BTreeMap<String, Decimal>,
}

impl ScriptedSpend {
    pub(super) fn new(input: &Input) -> Self {
        Self {
            windows: input.windows.clone(),
            model_spend: input.model_spend.clone(),
        }
    }
}

impl KeySpend for ScriptedSpend {
    async fn window_spend(
        &self,
        request: WindowSpendRequest<'_>,
    ) -> Result<Decimal, KeySpendError> {
        Ok(self
            .windows
            .get(&request.counter_key)
            .copied()
            .unwrap_or(request.fallback_spend))
    }

    async fn model_spend(
        &self,
        api_key_hash: &str,
        model_max_budget: &BTreeMap<String, JsonData>,
    ) -> Result<BTreeMap<String, ModelBudgetUsage>, KeySpendError> {
        let mut usage = BTreeMap::new();
        for (model, raw) in model_max_budget {
            let JsonData::Object(fields) = raw else {
                continue;
            };
            let Some(JsonData::String(duration)) = fields.get("budget_duration") else {
                continue;
            };
            if !matches!(duration.as_str(), "1h" | "30d") {
                continue;
            }
            let Some(limit) = window_max_budget(fields) else {
                continue;
            };
            let counter = format!("virtual_key_spend:{api_key_hash}:{model}:{duration}");
            let current = self
                .model_spend
                .get(&counter)
                .copied()
                .unwrap_or(Decimal::ZERO);
            usage.insert(
                model.clone(),
                ModelBudgetUsage {
                    current_spend: current,
                    budget_limit: Some(limit),
                    time_period: duration.clone(),
                },
            );
        }
        Ok(usage)
    }
}

pub(super) struct OracleDurations;

impl DurationParser for OracleDurations {
    fn seconds(&self, spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        if spec == "1h" {
            Some(3_600)
        } else if spec == "30d" {
            Some(2_592_000)
        } else {
            None
        }
    }
}

struct NoCaches;

#[async_trait]
impl TeamCache for NoCaches {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(None)
    }

    async fn write_team(
        &self,
        _key: &str,
        _team: &LiteLLMTeamTableCachedObj,
        _ttl: f64,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn cache_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn read_access_group(
        &self,
        _key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

#[async_trait]
impl ObjectPermissionCache for NoCaches {
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _permission: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0_f64
    }
}

#[async_trait]
impl ObjectPermissionStore for NoCaches {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

pub(super) fn no_teams() -> TeamLookup {
    let caches = Arc::new(NoCaches);
    let cache: Arc<dyn TeamCache> = Arc::clone(&caches);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::clone(&caches);
    TeamLookup {
        cache,
        permission_cache,
        database: None,
        provisioner: None,
        cadence: Arc::new(Cadence::new(1_000, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}
