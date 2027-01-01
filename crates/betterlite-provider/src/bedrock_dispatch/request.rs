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
use betterlite_bedrock::model_routes::without_bedrock_route_prefix;
use betterlite_bedrock::model_routes::{BedrockRoute, ModelRouteSelector, ParamMap, ParamValue};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::bedrock_model::split_bedrock_region_path;
use betterlite_models::params::ParameterError;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use indexmap::IndexSet;
use std::borrow::Cow;
use std::collections::BTreeMap;

// The chat request as the provider sees it: fields, merged headers, prompts and the plan the route dispatch reads.
fn plan_request(
    chat: &ChatOperation,
    deployment: &Deployment,
) -> Result<BedrockPlanRequest, OperationError> {
    let fields = chat_request_fields(&chat.request)?.params;
    let (policy, _global) = parameter_policy(&fields, deployment)?;
    let optional: ParamMap = convert(fields)?;
    let plan = BedrockPlanRequest {
        model: deployment.model.clone(),
        api_base: Some(deployment.api_base.clone()).filter(|value| !value.is_empty()),
        model_id: optional.get("model_id").map(convert).transpose()?.flatten(),
        request_params: optional,
        additional_drop_params: policy.additional_drop_params,
        aws_region_name: None,
        aws_bedrock_runtime_endpoint: None,
        settings: BedrockAwsSettings::default(),
        price_map: ParamMap::new(),
        converse_models: IndexSet::new(),
        request_metadata_owned: false,
    };
    Ok(plan)
}

#[rustfmt::skip]
pub(super) fn parameters( chat: &ChatOperation, deployment: &Deployment, stream: bool, provider: BedrockChat, ) -> Result<Call, OperationError> {
    let plan = plan_request(chat, deployment)?;
    let mut optional = plan.request_params.clone();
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

pub(super) struct RegionFacts {
    pub(super) route: BedrockRoute,
    pub(super) path_region: Option<String>,
    pub(super) model_id: Option<String>,
    pub(super) dropped: Vec<String>,
}

pub(super) fn region_facts(
    request: &OperationRequest,
    deployment: &Deployment,
) -> Option<RegionFacts> {
    let (shared, runtime, _) = deployment.bedrock().ok()?;
    let (RequestKind::Chat(chat) | RequestKind::Stream(chat)) = request.kind() else {
        return None;
    };
    let mut plan = plan_request(chat, deployment).ok()?;
    selection::catalog_entries(&shared.map.entries, &mut plan).ok()?;
    let owned = runtime.policy.is_some();
    let selector = ModelRouteSelector::new(&plan.price_map, &plan.converse_models, owned).ok()?;
    let drops = plan.additional_drop_params.as_slice();
    let mut route = selector
        .route_for_request(&plan.model, &plan.request_params, Some(drops))
        .ok()?;
    // get_llm_provider re-routes a converse_like model on its stripped name alone, as resolve does
    if route == BedrockRoute::ConverseLike {
        plan.model = plan.model.replace("converse_like/", "");
        route = selector.route(&plan.model, Some(&ParamMap::new())).ok()?;
    }
    let kept = !drops.iter().any(|name| name == "model_id");
    let converse = route == BedrockRoute::Converse;
    let model_id = plan.model_id.filter(|_| kept && converse);
    let path_region = if route == BedrockRoute::ChatCompletions {
        split_bedrock_region_path(&plan.model).0
    } else {
        let normalized = without_bedrock_route_prefix(&plan.model);
        let (region, _) =
            split_region_prefix(normalized.strip_prefix("bedrock/").unwrap_or(&normalized));
        region
            .filter(|_| converse && model_id.is_none())
            .map(str::to_owned)
    };
    Some(RegionFacts {
        route,
        path_region,
        model_id,
        dropped: plan.additional_drop_params,
    })
}

pub(super) fn attempt_settings<'call>(
    runtime: &'call BedrockRuntime,
    index: usize,
    deployment: &'call Deployment,
) -> Option<Cow<'call, AwsSettings>> {
    let staged = deployment.aws_environment.as_ref();
    let keys = staged.and_then(|read| read.attempt_keys.as_ref());
    if let Some(resolved) = keys.and_then(|attempt| attempt.resolved.as_ref()) {
        return Some(Cow::Borrowed(resolved));
    }
    let mut settings = runtime.settings.deployments.get(index)?.clone();
    let targets = runtime.settings.embedding_targets.get(index);
    settings.region_name = targets.and_then(|(region, _)| region.clone());
    let Some(attempt) = keys.cloned() else {
        return Some(Cow::Owned(settings));
    };
    settings.access_key_id = attempt.access_key_id.or(settings.access_key_id);
    settings.secret_access_key = attempt.secret_access_key.or(settings.secret_access_key);
    settings.session_token = attempt.session_token.or(settings.session_token);
    settings.region_name = attempt.region_name.or(settings.region_name);
    settings.session_name = attempt.session_name.or(settings.session_name);
    settings.profile_name = attempt.profile_name.or(settings.profile_name);
    settings.role_name = attempt.role_name.or(settings.role_name);
    settings.web_identity_token = attempt.web_identity_token.or(settings.web_identity_token);
    settings.external_id = attempt.external_id.or(settings.external_id);
    settings.session_tags = attempt.session_tags.or(settings.session_tags);
    settings.sts_endpoint = attempt.sts_endpoint.or(settings.sts_endpoint);
    for name in &attempt.dropped {
        drop_field(&mut settings, name);
    }
    Some(Cow::Owned(settings))
}

pub(super) fn drop_field(settings: &mut AwsSettings, name: &str) {
    match name {
        "aws_access_key_id" => settings.access_key_id = None,
        "aws_secret_access_key" => settings.secret_access_key = None,
        "aws_session_token" => settings.session_token = None,
        "aws_region_name" => settings.region_name = None,
        "aws_session_name" => settings.session_name = None,
        "aws_profile_name" => settings.profile_name = None,
        "aws_role_name" => settings.role_name = None,
        "aws_web_identity_token" => settings.web_identity_token = None,
        "aws_sts_endpoint" => settings.sts_endpoint = None,
        "aws_external_id" => settings.external_id = None,
        "aws_session_tags" => settings.session_tags = None,
        _ => {}
    }
}
