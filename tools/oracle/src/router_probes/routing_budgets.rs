use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_provider::identity::spend_proxy::ProxySelection;
use betterlite_router::budget_windows::budget::{
    BudgetPeriod, DeploymentLimits, ProviderBudget, TagBudget,
};
use betterlite_router::budget_windows::service::BudgetWindows;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_core::candidates::{CandidateSet, deployment_ids};
use betterlite_router::routing_budget_state::spend_redis::{SpendRead, SpendRedis};
use betterlite_router::routing_budgets::{BudgetError, Filter};
use betterlite_server::spend::activity::deployments::ProviderResolution;
use futures_executor::block_on;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::{ProbeOutput, error::OperationError, random::InjectedRandom};

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Deployment {
    id: String,
    model: String,
    #[serde(default)]
    use_litellm_proxy: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    deployments: Vec<Deployment>,
    limit: i64,
    spends: Option<BTreeMap<String, i64>>,
    tags: Vec<String>,
    remove: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    selected: Option<Vec<String>>,
}

#[async_trait]
impl SpendRedis for Input {
    async fn read_spends(&self, keys: &[String]) -> SpendRead {
        let Some(values) = &self.spends else {
            return SpendRead::Failed;
        };
        SpendRead::Values(
            keys.iter()
                .map(|key| (key.clone(), values.get(key).copied().map(Decimal::from)))
                .collect(),
        )
    }
}

fn configured(input: &Input) -> BudgetWindows {
    let period = Some(BudgetPeriod {
        spec: "1d".to_owned(),
        seconds: Duration::from_hours(24),
    });
    let limit = Some(Decimal::from(input.limit));
    let provider = ProviderBudget {
        budget_limit: limit,
        period: period.clone(),
    };
    let tag = TagBudget {
        max_budget: limit,
        period: period.clone(),
    };
    let deployment = DeploymentLimits {
        model_id: Some("a".to_owned()),
        max_budget: limit,
        period,
    };
    let mut windows = BudgetWindows::new(
        Some(IndexMap::from([
            ("openai".to_owned(), provider.clone()),
            ("litellm_proxy".to_owned(), provider),
        ])),
        Some(IndexMap::from([("paid".to_owned(), tag)])),
        &[deployment],
    );
    if input.remove {
        windows.unregister_deployment_budget("a");
    }
    windows
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let deployments = input
        .deployments
        .iter()
        .map(|entry| DeploymentSpec {
            model_name: "gpt".to_owned(),
            litellm_params: IndexMap::from([
                ("model".to_owned(), Json::Text(entry.model.clone())),
                (
                    "use_litellm_proxy".to_owned(),
                    Json::Bool(entry.use_litellm_proxy),
                ),
            ]),
            model_info: IndexMap::from([("id".to_owned(), Json::Text(entry.id.clone()))]),
            extra: IndexMap::new(),
        })
        .collect();
    let providers = ProviderResolution::default();
    let policy = Filter {
        windows: &configured(input),
        cache: input,
        resolution: providers.context(),
        selection: ProxySelection::default(),
        observer: None,
    };
    let selected = match block_on(policy.filter(CandidateSet { deployments }, &input.tags)) {
        Ok(pool) => Some(deployment_ids(&pool.deployments)),
        Err(BudgetError::Exceeded) => None,
        Err(BudgetError::Routing(error)) => {
            return Err(OperationError::InvalidRequest {
                message: error.to_string(),
            });
        }
    };
    Ok(ProbeOutput::RoutingBudgets(Output { selected }))
}
