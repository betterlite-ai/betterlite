use std::fmt::{self, Debug};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::reservation_cost::ModelInfoSource;
use betterlite_auth::reservation_cost::error::ModelInfoError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_server_mcp::lens_access::state::{Clock as RoutesClock, IdSource, ModelNames};
use betterlite_server_mcp::lens_inference::charge::{CostCalculator, CostError, CustomRates};
use betterlite_server_mcp::lens_inference::ports::{Clock as InferenceClock, ModelCatalog};
use betterlite_server_mcp::lens_inference::quote::{Deployment, DeploymentParams};
use chrono::{DateTime, Utc};
use rand::Rng as _;
use rand::rngs::StdRng;
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::proxy_router::handle::RouterHandle;

pub struct SystemClock;

impl RoutesClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

impl InferenceClock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

// the generator is seeded once from the operating system, so a worker token never waits on or fails a second read
pub struct RandomIds {
    pub rng: Mutex<StdRng>,
}

impl IdSource for RandomIds {
    fn new_id(&self) -> String {
        Uuid::new_v4().to_string()
    }

    fn random_bytes(&self, count: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; count];
        self.rng
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fill_bytes(&mut bytes);
        bytes
    }
}

// llm_router read per call, since the router is installed after the mount and a database sync can install one later
pub struct RouterModels {
    pub router: Arc<RouterHandle>,
}

impl ModelNames for RouterModels {
    fn get_model_names(&self, team_id: Option<&str>) -> Vec<String> {
        let Some(router) = self.router.get() else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        queries
            .lookup
            .get_model_names(team_id)
            .unwrap_or_else(|error| {
                tracing::error!(%error, "the Lens model names could not be read from the router");
                Vec::new()
            })
    }
}

pub(super) fn deployment(spec: &DeploymentSpec) -> Option<Deployment> {
    let params = serde_json::to_string(&spec.litellm_params)
        .and_then(|text| serde_json::from_str::<DeploymentParams>(&text));
    match params {
        Ok(litellm_params) => Some(Deployment { litellm_params }),
        Err(error) => {
            tracing::error!(%error, model_name = %spec.model_name, "a Lens analysis deployment has unreadable litellm_params");
            None
        }
    }
}

impl ModelCatalog for RouterModels {
    fn configured(&self) -> bool {
        self.router.get().is_some()
    }

    fn deployments(&self, model: &str, team_id: Option<&str>) -> Vec<Deployment> {
        let Some(router) = self.router.get() else {
            return Vec::new();
        };
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let queries = router.catalog_queries(&snapshot, &indexes);
        match queries.lookup.get_model_list(Some(model), team_id) {
            Ok(specs) => specs.iter().filter_map(deployment).collect(),
            Err(error) => {
                tracing::error!(%error, model, "the Lens analysis deployments could not be read from the router");
                Vec::new()
            }
        }
    }
}

// litellm.get_model_info over the installed router's cost map, and the per-token part of completion_cost
pub struct RouterPrices {
    pub router: Arc<RouterHandle>,
}

impl Debug for RouterPrices {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RouterPrices")
            .field("has_router", &self.router.get().is_some())
            .finish()
    }
}

impl ModelInfoSource for RouterPrices {
    fn get_model_info(&self, model: &str) -> Result<Option<JsonObject>, ModelInfoError> {
        Ok(self
            .router
            .get()
            .and_then(|router| router.model_info(model, None)))
    }
}

fn published_rate(info: &JsonObject, key: &str) -> Result<Decimal, CostError> {
    let Some(Json::Number(number)) = info.get(key) else {
        return Err(CostError::Unavailable);
    };
    parse_decimal_lexeme(&number.to_string()).map_err(|_error| CostError::Unavailable)
}

impl CostCalculator for RouterPrices {
    fn completion_cost(
        &self,
        response: &ChatResponse,
        custom: Option<&CustomRates<'_>>,
    ) -> Result<Decimal, CostError> {
        let (input, output) = match custom {
            Some(rates) => (rates.input_cost_per_token, rates.output_cost_per_token),
            None => {
                let info = self
                    .get_model_info(&response.model)
                    .map_err(|_error| CostError::Unavailable)?
                    .ok_or(CostError::Unavailable)?;
                (
                    published_rate(&info, "input_cost_per_token")?,
                    published_rate(&info, "output_cost_per_token")?,
                )
            }
        };
        let prompt = Decimal::from(response.usage.prompt_tokens).checked_mul(input);
        let completion = Decimal::from(response.usage.completion_tokens).checked_mul(output);
        prompt
            .zip(completion)
            .and_then(|(prompt_cost, completion_cost)| prompt_cost.checked_add(completion_cost))
            .ok_or(CostError::Unavailable)
    }
}
