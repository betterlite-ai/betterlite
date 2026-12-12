use super::Completion;
use super::converse::Identity;
use super::gateway::{classified, rejected, unavailable};
use super::runtime::{BedrockRuntime, mantle_globals, regions, signing_options};
use super::transform::{Body, Inputs, Payload};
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
use betterlite_bedrock::openai_invoke::{
    Surface,
    urls::{UrlRequest, complete_url},
};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_bedrock::signing::service::{ServiceName, ServiceRequest, sign_service_request};
use betterlite_bedrock::signing::target::RegionInputs;
use betterlite_bedrock::{
    agentcore_request::error::AgentCoreRequestError, mantle_settings::error::MantleSettingsError,
};
use betterlite_bedrock::{
    converse_call::prepare::CallPlan,
    invoke_primitives::signing::SignRequest,
    mantle_settings::auth as mantle,
    openai_invoke::auth::{self, AwsSigner},
    signing::error::SigningError,
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use futures_util::FutureExt as _;
use http::{HeaderMap, HeaderName, Method};
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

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

pub(crate) struct Signed {
    pub(crate) request: AwsSignedRequest,
    pub(crate) fake: Option<bool>,
    pub(crate) plan: Option<Box<CallPlan>>,
}
pub(super) async fn request(
    shared: &AnthropicRuntime,
    inputs: &Inputs<'_>,
) -> Result<Signed, OperationError> {
    let runtime = inputs.runtime;
    let settings = runtime
        .settings
        .deployments
        .get(inputs.index)
        .ok_or_else(unavailable)?;
    let region_inputs = regions(runtime, settings);
    let request = if inputs.call.tag == Tag::AgentCore {
        agentcore(inputs, settings, region_inputs).await?
    } else {
        match shared.bedrock_payload(inputs).await? {
            Payload::Body(body) => sign(inputs, settings, region_inputs, body).boxed().await?,
            Payload::Signed(signed) => return Ok(signed),
        }
    };
    #[rustfmt::skip]
    let fake = inputs.call.optional.get("fake_stream").map(convert).transpose()?;
    Ok(Signed {
        request,
        plan: None,
        fake,
    })
}

#[rustfmt::skip]
async fn sign(
    inputs: &Inputs<'_>,
    settings: &AwsSettings,
    region_inputs: RegionInputs<'_>,
    payload: Body,
) -> Result<AwsSignedRequest, OperationError> {
    let call = inputs.call;
    let runtime = inputs.runtime;
    let now = (runtime.sources.now)();
    let options = signing_options(call, settings)?;
    let url = destination(call, runtime, region_inputs, &options)?;
    let headers = &pairs(&payload.headers);
    let credentials = &runtime.credentials;
    let resolve = |_: &AwsSettings, region: &str| credentials.resolve(settings.clone(), region.to_owned()).boxed();
    let api_key = call.api_key.as_ref();
    let model = Some(call.model.as_str());
    let configured_bearer = settings.bearer_token.as_ref();
    let request_data = &payload.data;
    let stream = Some(call.stream.0);
    if matches!(call.tag, Tag::OpenAi | Tag::RuntimeChatCompletions) {
        let surface = if call.tag == Tag::OpenAi { Surface::Invoke } else { Surface::Runtime };
        let request = SignRequest { headers, optional_params: &options, request_data, api_base: &url,
            api_key, configured_bearer, model, stream, fake_stream: None, region_inputs, now };
        let signer = AwsSigner { credentials: Identity(credentials, settings) };
        return auth::sign_request(surface, request, &signer).await.map_err(auth_failure);
    }
    if call.tag == Tag::Mantle && call.target.is_none() {
        let mut globals = mantle_globals(runtime, region_inputs);
        if configured_bearer.is_some() {
            globals.aws_bearer_token = configured_bearer.cloned();
        }
        let request = mantle::SignRequest { headers, optional_params: &convert(options)?, request_data,
            api_base: &url, api_key, model, stream, fake_stream: None, globals: &globals, now };
        return mantle::sign_request(request, resolve).await.map_err(mantle_failure);
    }
    let platform = call.tag == Tag::ClaudePlatform;
    if platform && resolve_api_key(api_key, &runtime.platform.environment).is_some() {
        let body = serde_json::to_vec(request_data).map_err(rejected)?;
        return Ok(AwsSignedRequest { method: "POST".to_owned(), url, headers: payload.headers.into_iter().collect(), body });
    }
    let service = if platform { ServiceName::AwsExternalAnthropic } else { ServiceName::Bedrock };
    let request = ServiceRequest { service, headers, optional_params: &options.into_iter().collect(),
        request_data, api_base: &url, model, api_key, configured_bearer, region_inputs, now };
    sign_service_request(request, resolve).await.map_err(signing)
}

pub(super) fn auth_failure(error: auth::AuthError) -> OperationError {
    match error {
        auth::AuthError::Signing(source) => signing(source),
        other @ (auth::AuthError::Region(_) | auth::AuthError::Metadata(_)) => rejected(other),
    }
}

pub(super) fn mantle_failure(error: MantleSettingsError) -> OperationError {
    if let MantleSettingsError::Auth { source } = error {
        return signing(*source);
    }
    if let MantleSettingsError::Signing(source) = error {
        return signing(source);
    }
    rejected(error)
}

pub(super) fn signing(error: SigningError) -> OperationError {
    if matches!(
        error,
        SigningError::NoCredentials | SigningError::MissingRegion | SigningError::Credential(_)
    ) {
        OperationError::MissingApiKey
    } else {
        rejected(error)
    }
}

async fn agentcore(
    inputs: &Inputs<'_>,
    settings: &AwsSettings,
    region_inputs: RegionInputs<'_>,
) -> Result<AwsSignedRequest, OperationError> {
    let call = inputs.call;
    let mut options = call.optional.clone();
    if let Some(endpoint) = &inputs.runtime.endpoints.aws_bedrock_runtime_endpoint {
        options.insert(
            "aws_bedrock_runtime_endpoint".to_owned(),
            convert(endpoint)?,
        );
    }
    #[rustfmt::skip]
    let request = PrepareRequest {
        model: &call.model,
        messages: &convert::<_, Vec<_>>(&inputs.chat.request.messages)?,
        optional_params: &options,
        litellm_params: &call.metadata,
        headers: &pairs(&call.headers), api_key: call.api_key.as_ref(),
        configured_bearer: settings.bearer_token.as_ref(),
        region_inputs,
        now: (inputs.runtime.sources.now)(),
        generated_session_id: (inputs.runtime.sources.clock.next_id)(),
    };
    let credentials = &inputs.runtime.credentials;
    prepare_request(request, |_, region| {
        credentials
            .resolve(settings.clone(), region.to_owned())
            .boxed()
    })
    .await
    .map_err(|error| {
        if let AgentCoreRequestError::Signing { source } = error {
            return signing(source);
        }
        rejected(error)
    })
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
    optional_params: &Params,
) -> Result<String, OperationError> {
    let api_base = call.api_base.as_deref();
    let model = &call.model;
    let stream = call.stream.0;
    let environment = InvokeEnvironment {
        region_name: regions.environment_region_name,
        region: regions.environment_region,
        session_region: regions.session_region,
        runtime_endpoint: runtime.endpoints.aws_bedrock_runtime_endpoint.as_deref(),
    };
    if matches!(call.tag, Tag::ClaudePlatform | Tag::Mantle) {
        return special_url(call, runtime, regions, optional_params);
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
    regions: RegionInputs<'_>,
    options: &Params,
) -> Result<String, OperationError> {
    let api_base = call.api_base.as_deref();
    if call.tag == Tag::ClaudePlatform {
        let request = UrlInputs {
            api_base,
            litellm_api_base: runtime.globals.api_base.as_deref(),
            optional_params: &call.optional,
        };
        let mut endpoints = runtime.endpoints.clone();
        endpoints.aws_region_name = regions.environment_region_name.map(str::to_owned);
        return endpoint::complete_url(&request, &runtime.platform.environment, &endpoints)
            .map_err(|error| classified(error.status_code(), error));
    }
    let globals = mantle_globals(runtime, regions);
    if call.target.is_some() {
        return mantle_chat::url::complete_url(api_base, &call.model, options, &globals)
            .map_err(rejected);
    }
    let params = ChatEndpointParams {
        model: Some(&call.model),
        api_base,
        api_key: call.api_key.as_ref(),
        aws_region_name: options
            .get("aws_region_name")
            .map(|raw| serde_json::from_str(raw.get()))
            .transpose()
            .map_err(rejected)?,
    };
    let base = chat_endpoint_inputs(params, &globals, &call.price_map)
        .map_err(rejected)?
        .api_base;
    Ok(format!("{}/chat/completions", base.trim_end_matches('/')))
}
