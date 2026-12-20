use std::collections::BTreeMap;
use std::future::Future;
use std::future::ready;

use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::usage_report::ModelBudgetUsage;
use betterlite_db::budget_permission_rows::JsonData;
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
    fn find_live(
        &self,
        _hashed_key: &str,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send {
        ready(Ok(self.live.clone()))
    }

    fn find_deleted(
        &self,
        _hashed_key: Option<&str>,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send {
        ready(Ok(self.deleted.clone()))
    }

    fn find_by_aliases(
        &self,
        _aliases: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send {
        ready(Ok(self.aliases.clone()))
    }

    fn find_by_tokens(
        &self,
        _tokens: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send {
        ready(Ok(self.rows.clone()))
    }

    fn attach_object_permission(
        &self,
        _row: &mut KeyInfoRow,
    ) -> impl Future<Output = Result<(), KeyInfoSourceError>> + Send {
        ready(Ok(()))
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
    fn window_spend(
        &self,
        request: WindowSpendRequest<'_>,
    ) -> impl Future<Output = Result<Decimal, KeySpendError>> + Send {
        ready(Ok(self
            .windows
            .get(&request.counter_key)
            .copied()
            .unwrap_or(request.fallback_spend)))
    }

    fn model_spend(
        &self,
        api_key_hash: &str,
        model_max_budget: &BTreeMap<String, JsonData>,
    ) -> impl Future<Output = Result<BTreeMap<String, ModelBudgetUsage>, KeySpendError>> + Send
    {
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
        ready(Ok(usage))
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
