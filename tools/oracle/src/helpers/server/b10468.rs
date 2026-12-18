use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_core::cost::prepare::{BillingTokenCounter, ResponseView};
use betterlite_core::cost::recording::answer_parts::{answer_kind, answer_view};
use betterlite_core::cost::recording::{CostCalculation as _, CostRequest};
use betterlite_core::cost::special::request::LoggingView;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::cost_estimate_route::testing::service_from;
use betterlite_server::cost_service::calculation::ServiceCost;
use betterlite_tokenizer::count::error::CountError;
use indexmap::IndexMap;
use serde::Deserialize;
use serde::de::value::{Error as ParseError, StrDeserializer};
use serde_json::json;
use tokio::runtime::Builder;

const TOKEN_COUNT: usize = 7;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model_cost: BTreeMap<String, BTreeMap<String, Json>>,
    model: String,
    call_type: String,
    answer: Json,
    cache_hit: Option<bool>,
    custom_llm_provider: Option<String>,
    base_model: Option<String>,
    optional_params: IndexMap<String, Json>,
    custom_pricing: bool,
    prompt: String,
    standard_built_in_tools_params: Option<IndexMap<String, Json>>,
    router_model_id: Option<String>,
    data_residency: Option<String>,
    vertex_location: Option<String>,
    region_name: Option<String>,
}

struct FixedCounter;

#[async_trait]
impl BillingTokenCounter for FixedCounter {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        Ok(TOKEN_COUNT)
    }

    async fn count_text(&self, _model: &str, _text: &str) -> Result<usize, CountError> {
        Ok(TOKEN_COUNT)
    }
}

const COUNTER: FixedCounter = FixedCounter;

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "ValueError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

fn call_type(input: &Input) -> Result<CallType, Box<HelperError>> {
    CallType::deserialize(StrDeserializer::<ParseError>::new(input.call_type.as_str()))
        .map_err(|error| failure(error.to_string()))
}

fn cost_request<'request>(
    input: &'request Input,
    response: &'request ResponseView<'request>,
    tools: &'request IndexMap<String, Json>,
) -> CostRequest<'request> {
    CostRequest {
        model: input.model.as_str(),
        cache_hit: input.cache_hit,
        custom_llm_provider: input.custom_llm_provider.as_deref(),
        base_model: input.base_model.as_deref(),
        call_type: input.call_type.as_str(),
        optional_params: &input.optional_params,
        custom_pricing: input.custom_pricing,
        prompt: input.prompt.as_str(),
        standard_built_in_tools_params: tools,
        router_model_id: input.router_model_id.as_deref(),
        data_residency: input.data_residency.as_deref(),
        vertex_location: input.vertex_location.as_deref(),
        region_name: input.region_name.as_deref(),
        body: Some(&input.answer),
        logging: LoggingView {
            model: None,
            params: None,
            timing: None,
        },
        response,
    }
}

async fn price(input: &Input, calculator: &ServiceCost<'_>, kind: CallType) -> HelperResult {
    let response = answer_view(answer_kind(kind), &input.answer)
        .map_err(|error| failure(error.to_string()))?;
    let empty_params: IndexMap<String, Json> = IndexMap::new();
    let tools = input
        .standard_built_in_tools_params
        .as_ref()
        .unwrap_or(&empty_params);
    let request = cost_request(input, &response, tools);
    let calculated = calculator
        .calculate(&request)
        .await
        .map_err(|error| failure(error.to_string()))?;
    Ok(json!({ "cost": calculated.amount.normalize().to_string() }))
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let bytes =
            serde_json::to_vec(&input.model_cost).map_err(|error| failure(error.to_string()))?;
        let service = service_from(&bytes).map_err(|error| failure(error.to_string()))?;
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let kind = call_type(input)?;
            let calculator = ServiceCost {
                service: &service,
                counter: &COUNTER,
            };
            price(input, &calculator, kind).await
        })
    }
}
