use std::str::FromStr as _;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_model_budgets::global_spend::ProxyBudgetRows as _;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::startup_checks::spend::GlobalSpendFetch;

pub struct DatabaseGlobalSpend {
    database: DatabaseHandle,
    cache: Arc<GatewayAuthCache>,
}

impl DatabaseGlobalSpend {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10294 wires this fixed constructor
    pub const fn new(database: DatabaseHandle, cache: Arc<GatewayAuthCache>) -> Self {
        Self { database, cache }
    }
}

#[async_trait]
impl GlobalSpendFetch for DatabaseGlobalSpend {
    async fn fetch_global_spend(&self) -> Result<(), PortError> {
        let spend = self
            .database
            .store
            .find_proxy_budget()
            .await
            .map_err(PortError::from_error)?;
        let value = spend_to_json(spend);
        self.cache
            .cache
            .async_set(
                Some(GLOBAL_PROXY_SPEND_CACHE_KEY),
                &value,
                WriteOptions::default(),
            )
            .await
            .map_err(PortError::from_error)?;
        Ok(())
    }
}

fn spend_to_json(spend: Option<Decimal>) -> Json {
    let Some(amount) = spend else {
        return Json::Null;
    };
    Number::from_str(&amount.normalize().to_string()).map_or(Json::Null, Json::Number)
}
