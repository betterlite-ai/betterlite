use super::Completion;
use super::gateway::{rejected, unavailable};
use super::runtime::BedrockRuntime;
use super::transform::{Inputs, Payload};
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::{
    PreparedChat, PreparedHttp,
    body::{convert, header_value},
};
use crate::transform_retry::TransformRetry;
use betterlite_bedrock::agentcore_request::prepare::{PrepareRequest, prepare_request};
use betterlite_bedrock::claude_platform::resolve_api_key;
use betterlite_bedrock::claude_platform_inputs::endpoint::{self, UrlInputs};
use betterlite_bedrock::credentials::CredentialSource as _;
use betterlite_bedrock::invoke_primitives::config::Params;
use betterlite_bedrock::invoke_primitives::url::{
    CompleteUrl, InvokeEnvironment, invoke_model_url,
};
use betterlite_bedrock::mantle_chat;
use betterlite_bedrock::mantle_inputs::chat_endpoint::{ChatEndpointParams, chat_endpoint_inputs};
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_bedrock::openai_invoke::{
    Surface,
    urls::{UrlRequest, complete_url},
};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_bedrock::signing::service::{ServiceName, ServiceRequest, sign_service_request};
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use futures_util::FutureExt as _;
use http::{HeaderMap, HeaderName, Method};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};
use url::Url;
use uuid::Uuid;

pub(super) fn http(
    signed: AwsSignedRequest,
    deadline: Duration,
) -> Result<PreparedChat, OperationError> {
    let mut headers = HeaderMap::new();
    for (name, text) in signed.headers {
        let key = HeaderName::try_from(name.as_str()).map_err(rejected)?;
        let mut value = header_value(&text, &name)?;
        value.set_sensitive(true);
        headers.insert(key, value);
    }
    let url = Url::parse(&signed.url).map_err(rejected)?;
    Ok(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url,
            headers,
            body: signed.body,
            deadline,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: None,
    })
}

pub(super) async fn request(
    shared: &AnthropicRuntime,
    inputs: &Inputs<'_>,
) -> Result<AwsSignedRequest, OperationError> {
    let runtime = inputs.runtime;
    let deployments = &runtime.settings.deployments;
    let settings = deployments.get(inputs.index).ok_or_else(unavailable)?;
    let call = inputs.call;
    let region_inputs = regions(runtime, settings);
    if call.tag == Tag::AgentCore {
        return agentcore(inputs, settings, region_inputs).await;
    }
    let payload = match shared.bedrock_payload(inputs).await? {
        Payload::Body(body) => body,
        Payload::Signed(request) => return Ok(request),
    };
    let url = destination(call, runtime, region_inputs)?;
    let platform = call.tag == Tag::ClaudePlatform;
    if platform && resolve_api_key(call.api_key.as_ref(), &runtime.platform.environment).is_some() {
        return Ok(AwsSignedRequest {
            method: "POST".to_owned(),
            url,
            headers: payload.headers.into_iter().collect(),
            body: serde_json::to_vec(&payload.data).map_err(rejected)?,
        });
    }
    let service = if platform {
        ServiceName::AwsExternalAnthropic
    } else {
        ServiceName::Bedrock
    };
    #[rustfmt::skip]
    let request = ServiceRequest {
        service, headers: &pairs(&payload.headers), optional_params: &BTreeMap::new(),
        request_data: &payload.data, api_base: &url, model: Some(&call.model),
        api_key: call.api_key.as_ref(), configured_bearer: settings.bearer_token.as_ref(), region_inputs, now: SystemTime::now(),
    };
    let credentials = &runtime.credentials;
    sign_service_request(request, |_, region| {
        credentials
            .resolve(settings.clone(), region.to_owned())
            .boxed()
    })
    .await
    .map_err(rejected)
}

async fn agentcore(
    inputs: &Inputs<'_>,
    settings: &AwsSettings,
    region_inputs: RegionInputs<'_>,
) -> Result<AwsSignedRequest, OperationError> {
    let call = inputs.call;
    let request = PrepareRequest {
        model: &call.model,
        messages: &convert::<_, Vec<_>>(&inputs.chat.request.messages)?,
        optional_params: &call.optional,
        litellm_params: &ParamMap::new(),
        headers: &pairs(&call.headers),
        api_key: call.api_key.as_ref(),
        configured_bearer: settings.bearer_token.as_ref(),
        region_inputs,
        now: SystemTime::now(),
        generated_session_id: Uuid::new_v4(),
    };
    prepare_request(request, |_, region| {
        inputs
            .runtime
            .credentials
            .resolve(settings.clone(), region.to_owned())
            .boxed()
    })
    .await
    .map_err(rejected)
}

fn regions<'aws>(runtime: &'aws BedrockRuntime, settings: &'aws AwsSettings) -> RegionInputs<'aws> {
    let endpoints = &runtime.endpoints;
    RegionInputs {
        environment_region_name: settings
            .region_name
            .as_deref()
            .or(endpoints.aws_region_name.as_deref()),
        environment_region: endpoints.aws_region.as_deref(),
        session_region: endpoints.session_region.as_deref(),
    }
}

fn pairs(headers: &BTreeMap<String, String>) -> Vec<(String, Option<String>)> {
    headers
        .iter()
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .collect()
}

fn destination(
    call: &Completion,
    runtime: &BedrockRuntime,
    regions: RegionInputs<'_>,
) -> Result<String, OperationError> {
    let api_base = call.api_base.as_deref();
    let model = &call.model;
    let optional_params = &Params::new();
    let stream = call.stream;
    let environment = InvokeEnvironment {
        region_name: regions.environment_region_name,
        region: regions.environment_region,
        session_region: regions.session_region,
        runtime_endpoint: runtime.endpoints.aws_bedrock_runtime_endpoint.as_deref(),
    };
    if matches!(call.tag, Tag::ClaudePlatform | Tag::Mantle) {
        return special_url(call, runtime, environment);
    }
    if matches!(call.tag, Tag::OpenAi | Tag::RuntimeChatCompletions) {
        let surface = if call.tag == Tag::OpenAi {
            Surface::Invoke
        } else {
            Surface::Runtime
        };
        #[rustfmt::skip]
        let url = UrlRequest { model, surface, api_base, optional_params, stream, environment };
        return complete_url(&url).map_err(rejected);
    }
    #[rustfmt::skip]
    let url = CompleteUrl { api_base, model, optional_params, stream, environment };
    let target = invoke_model_url(url).map_err(rejected)?;
    Ok(target.endpoint_url)
}

fn special_url(
    call: &Completion,
    runtime: &BedrockRuntime,
    environment: InvokeEnvironment<'_>,
) -> Result<String, OperationError> {
    let api_base = call.api_base.as_deref();
    if call.tag == Tag::ClaudePlatform {
        let request = UrlInputs {
            api_base,
            litellm_api_base: runtime.globals.api_base.as_deref(),
            optional_params: &call.optional,
        };
        let mut endpoints = runtime.endpoints.clone();
        endpoints.aws_region_name = environment.region_name.map(str::to_owned);
        return endpoint::complete_url(&request, &runtime.platform.environment, &endpoints)
            .map_err(rejected);
    }
    let variables = &runtime.globals.environment;
    let globals = MantleGlobals {
        aws_region_name: environment.region_name.map(str::to_owned),
        aws_region: environment.region.map(str::to_owned),
        mantle_api_base: variables.get("BEDROCK_MANTLE_API_BASE").cloned(),
        mantle_region: variables.get("BEDROCK_MANTLE_REGION").cloned(),
        mantle_api_key: None,
        aws_bearer_token: None,
    };
    if call.target.is_some() {
        return mantle_chat::url::complete_url(api_base, &call.model, &Params::new(), &globals)
            .map_err(rejected);
    }
    let params = ChatEndpointParams {
        model: Some(&call.model),
        api_base,
        api_key: call.api_key.as_ref(),
        aws_region_name: environment.region_name,
    };
    let base = chat_endpoint_inputs(params, &globals, &call.price_map)
        .map_err(rejected)?
        .api_base;
    Ok(format!("{}/chat/completions", base.trim_end_matches('/')))
}
