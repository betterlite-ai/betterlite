use super::credentials::attempt_settings;
use super::gateway::{rejected, unavailable};
use super::runtime::{BedrockRuntime, call_values};
use super::{BedrockChat, Call, Completion, compose, runtime_route, selection};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::bedrock_dispatch_contract::{BedrockAwsSettings, BedrockPlanRequest};
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};
use crate::prepared::body::{chat_request_fields, convert, parameter_policy};
use crate::prepared::deployment::Deployment;
use betterlite_bedrock::aws_settings::AUTHENTICATION_PARAMS;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_bedrock::model_routes::{BedrockRoute, ModelRouteSelector, ParamMap, ParamValue};
use betterlite_models::params::ParameterError;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use indexmap::IndexSet;
use std::collections::BTreeMap;

// The chat request as the provider sees it: fields, merged headers, prompts and the plan the route dispatch reads.
#[rustfmt::skip]
pub(super) fn parameters( chat: &ChatOperation, deployment: &Deployment, stream: bool, provider: BedrockChat, ) -> Result<Call, OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _global) = parameter_policy(&fields, deployment)?;
    let mut optional: ParamMap = convert(fields)?;
    let plan = BedrockPlanRequest {
        model: deployment.model.clone(),
        api_base: Some(deployment.api_base.clone()).filter(|value| !value.is_empty()),
        request_params: optional.clone(),
        additional_drop_params: policy.additional_drop_params,
        model_id: optional.get("model_id").map(convert).transpose()?.flatten(),
        aws_region_name: None,
        aws_bedrock_runtime_endpoint: None,
        settings: BedrockAwsSettings::default(),
        price_map: ParamMap::new(),
        converse_models: IndexSet::new(),
        request_metadata_owned: false,
    };
    let headers = merged_headers(&mut optional, &plan.model)?;
    let prompts = optional
        .shift_remove("custom_prompt_dict")
        .map(convert)
        .transpose()?
        .flatten()
        .unwrap_or_default();
    filter(&mut optional, &plan, provider, stream);
    Ok(Call {
        plan,
        headers,
        prompts,
        api_key: deployment.api_key.clone(),
        optional,
        metadata: ParamMap::new(),
        stream,
        provider,
        aws_environment: deployment.aws_environment.clone(),
    })
}

fn filter(optional: &mut ParamMap, plan: &BedrockPlanRequest, provider: BedrockChat, stream: bool) {
    // Direct Mantle treats both stream values as droppable options, independently of the transport.
    let direct_mantle = provider == BedrockChat::Mantle;
    if direct_mantle {
        optional.insert("stream".to_owned(), ParamValue::Bool(stream));
    }
    optional.retain(|name, value| {
        !matches!(value, ParamValue::Null)
            && !matches!(
                name.as_str(),
                "allowed_openai_params"
                    | "additional_drop_params"
                    | "drop_params"
                    | "aws_bedrock_client"
            )
            && !AUTHENTICATION_PARAMS.contains(&name.as_str())
            && !plan.additional_drop_params.contains(name)
    });
    if stream && !direct_mantle {
        optional.insert("stream".to_owned(), ParamValue::Bool(true));
    }
}

#[rustfmt::skip]
pub(super) fn configure( shared: &AnthropicRuntime, runtime: &BedrockRuntime, index: usize, deployment: &Deployment, input: &mut Call, ) -> Result<(), OperationError> {
    input.plan.request_metadata_owned = runtime.policy.is_some();
    // Mantle plans its endpoint from the same attempt region the credentials stage read around
    let aws = attempt_settings(runtime, index, deployment).ok_or_else(unavailable)?;
    let values = call_values(runtime, &aws, deployment);
    input.plan.settings = BedrockAwsSettings {
        aws_region_name: values.region_name.map(str::to_owned),
        aws_region: values.region.map(str::to_owned),
        session_region: values.session_region.map(str::to_owned),
        aws_bedrock_runtime_endpoint: values.runtime_endpoint.map(str::to_owned),
    };
    input.plan.aws_region_name.clone_from(&aws.region_name);
    if input.prompts.is_empty() {
        input.prompts = convert(runtime.invoke.resolve(index).custom_prompt_dict)?;
    }
    selection::catalog_entries(&shared.map.entries, &mut input.plan)
}

#[rustfmt::skip]
fn merged_headers( optional: &mut ParamMap, model: &str, ) -> Result<BTreeMap<String, String>, OperationError> {
    if !matches!(
        optional.get("aws_bedrock_runtime_endpoint"),
        None | Some(ParamValue::Null)
    ) {
        return Err(OperationError::Parameters {
            source: ParameterError::Unsupported {
                model: model.to_owned(),
                names: vec!["aws_bedrock_runtime_endpoint".to_owned()],
            },
        });
    }
    let mut headers = BTreeMap::new();
    for key in ["headers", "extra_headers"] {
        if let Some(value) = optional.shift_remove(key) {
            let supplied: Option<BTreeMap<String, String>> = convert(value)?;
            headers.extend(supplied.unwrap_or_default());
        }
    }
    Ok(headers)
}

// get_llm_provider's second pass: a converse_like model is re-routed on its stripped name alone.
#[rustfmt::skip]
pub(super) fn resolve( input: Call, runtime: &BedrockRuntime, catalog: &CatalogCapabilities, ) -> Result<Completion, OperationError> {
    let mut plan = input.plan.clone();
    let mut completion = compose(input, &runtime.globals, catalog).map_err(rejected)?;
    if completion.route == BedrockRoute::ConverseLike {
        plan.model.clone_from(&completion.model);
        // get_llm_provider runs again on the stripped model alone: the request's parameters and drops do not reach it.
        plan.request_params = ParamMap::new();
        plan.additional_drop_params.clear();
        let (route, target) = runtime_route(&plan).map_err(rejected)?;
        completion.tag = selection::select(&plan.model, route, catalog).map_err(rejected)?;
        completion.target = Some(target);
    }
    for key in ["metadata", "litellm_metadata", "aws_bedrock_project_id"] {
        if let Some(value) = completion.optional.shift_remove(key) {
            completion.metadata.insert(key.to_owned(), value);
        }
    }
    Ok(completion)
}

const CONVERSE_WRAPPERS: [&str; 3] = ["bedrock/converse/", "bedrock/", "converse/"];

// prepare's route selection over the same request: whether converse_handler.py moves the model's region prefix into aws_region_name, and the model_id it encodes when the drop list keeps it
pub(super) fn converse_facts(
    provider: BedrockChat,
    request: &OperationRequest,
    deployment: &Deployment,
) -> Option<(bool, Option<String>)> {
    let (shared, runtime, _) = deployment.bedrock().ok()?;
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = request.kind() else {
        return None;
    };
    let stream = matches!(request.kind(), RequestKind::Stream(_));
    let mut plan = parameters(chat, deployment, stream, provider).ok()?.plan;
    selection::catalog_entries(&shared.map.entries, &mut plan).ok()?;
    let owned = runtime.policy.is_some();
    let selector = ModelRouteSelector::new(&plan.price_map, &plan.converse_models, owned).ok()?;
    let drops = plan.additional_drop_params.as_slice();
    let route = selector
        .route_for_request(&plan.model, &plan.request_params, Some(drops))
        .ok()?;
    let kept = !drops.iter().any(|name| name == "model_id");
    let model_id = plan.model_id.filter(|_| kept);
    let wrapped = CONVERSE_WRAPPERS
        .iter()
        .find_map(|wrapper| plan.model.strip_prefix(wrapper));
    let (region, _) = split_region_prefix(wrapped.unwrap_or(&plan.model));
    let prefixed = route == BedrockRoute::Converse && model_id.is_none() && region.is_some();
    Some((prefixed, model_id))
}
