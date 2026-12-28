use betterlite_bedrock::aws_endpoints::provider::invoke_provider;
use betterlite_bedrock::model_routes::{ModelRouteSelector, ParamMap};
use betterlite_context::chat_config_selection::facts::BedrockFacts;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::resolution::inference::constants::BEDROCK_CONVERSE_MODELS;

use crate::bedrock_dispatch::selection::{catalog_entries, family_fact, route_fact};
use crate::bedrock_dispatch_contract::{BedrockAwsSettings, BedrockPlanRequest};

// get_bedrock_chat_config's facts: the route over the price rows the dispatch reads, then the invoke family.
pub(super) fn facts<'model>(
    cost_map: &ModelCostMap,
    model: &str,
    base_model: &'model str,
) -> Option<BedrockFacts<'model>> {
    let mut plan = BedrockPlanRequest {
        model: model.to_owned(),
        model_id: None,
        aws_region_name: None,
        api_base: None,
        aws_bedrock_runtime_endpoint: None,
        settings: BedrockAwsSettings::default(),
        request_params: ParamMap::new(),
        additional_drop_params: Vec::new(),
        price_map: ParamMap::new(),
        // LiteLLM's bedrock_converse_models holds its constant list beside the cost map's converse rows
        converse_models: BEDROCK_CONVERSE_MODELS
            .map(str::to_owned)
            .into_iter()
            .collect(),
        request_metadata_owned: false,
    };
    catalog_entries(&cost_map.entries, &mut plan).ok()?;
    let selector = ModelRouteSelector::new(&plan.price_map, &plan.converse_models, false).ok()?;
    let route = selector.route(model, None).ok()?;
    Some(BedrockFacts {
        route: route_fact(route),
        invoke_provider: invoke_provider(model).map(family_fact),
        base_model,
    })
}
