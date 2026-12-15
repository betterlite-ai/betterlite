use super::Completion;
use super::converse::Identity;
use super::gateway::{provider_error, rejected, unavailable};
use super::runtime::{mantle_globals, regions, signing_options};
use super::transform::{Body, Inputs, Payload};
use super::urls;
use crate::anthropic_dispatch::gateway::runtime::AnthropicRuntime;
use crate::operation::OperationError;
use crate::prepared::{
    PreparedChat, PreparedHttp,
    body::{convert, header_value},
};
use crate::transform_retry::TransformRetry;
use betterlite_bedrock::agentcore_request::{
    payload::transform_request as agentcore_payload, signing as agentcore_signing,
    url::complete_url as agentcore_url,
};
use betterlite_bedrock::claude_platform::resolve_api_key;
use betterlite_bedrock::credentials::CredentialSource as _;
use betterlite_bedrock::invoke_agent::{
    error::InvokeAgentRequestError,
    payload,
    policy::SHOULD_FAKE_STREAM,
    signing as agent_signing,
    url::{CompleteUrl, InvokeEnvironment, complete_url as agent_url},
};
use betterlite_bedrock::model_routes::ParamMap;
use betterlite_bedrock::openai_invoke::Surface;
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
use betterlite_models::decisions::Json;
use betterlite_models::provider_defaults_a::policies::MantleEndpoint;
use betterlite_openai::chat_choices::endpoint::complete_url;
use futures_util::FutureExt as _;
use http::{HeaderMap, HeaderName, Method};
use indexmap::IndexMap;
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

#[rustfmt::skip]
pub(crate) fn http( signed: AwsSignedRequest, deadline: Duration, ) -> Result<PreparedChat, OperationError> {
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
    pub(crate) fake: bool,
    pub(crate) json_mode: Option<bool>,
    pub(crate) plan: Option<Box<CallPlan>>,
}
#[rustfmt::skip]
pub(crate) async fn request( shared: &AnthropicRuntime, inputs: &Inputs<'_>, ) -> Result<Signed, OperationError> {
    let runtime = inputs.runtime;
    let settings = runtime
        .settings
        .deployments
        .get(inputs.index)
        .ok_or_else(unavailable)?;
    let region_inputs = regions(runtime, settings);
    let (request, json_mode, fake) = if inputs.call.tag == Tag::AgentCore {
        let signed = agentcore(inputs, settings, region_inputs).await?;
        (signed, None, false)
    } else if inputs.call.tag == Tag::InvokeAgent {
        let signed = invoke_agent(inputs, settings, region_inputs).await?;
        (signed, None, SHOULD_FAKE_STREAM)
    } else {
        let call = inputs.call;
        let mantle = if call.target.is_none() {
            Some(MantleEndpoint {
                api_base: call.api_base.clone().ok_or_else(unavailable)?,
                api_key: call.api_key.clone(),
                base_model: call.model.clone(),
            })
        } else {
            None
        };
        let mantle_url = mantle.as_ref().map(|endpoint| complete_url(Some(&endpoint.api_base)));
        match shared.bedrock_payload(inputs, mantle).await? {
            Payload::Body(body) => {
                let mode = body.json_mode;
                let simulated = body.fake_stream;
                let signed = sign(inputs, settings, region_inputs, body, mantle_url.as_deref()).boxed().await?;
                (signed, mode, simulated)
            }
            Payload::Signed(signed) => return Ok(signed),
        }
    };
    Ok(Signed {
        request,
        plan: None,
        fake,
        json_mode,
    })
}

#[rustfmt::skip]
async fn sign( inputs: &Inputs<'_>, settings: &AwsSettings, region_inputs: RegionInputs<'_>, payload: Body, mantle_url: Option<&str>, ) -> Result<AwsSignedRequest, OperationError> {
    let call = inputs.call;
    let runtime = inputs.runtime;
    let now = (runtime.sources.now)();
    let options = signing_options(call, settings)?;
    let headers = &pairs(&payload.headers);
    let credentials = &runtime.credentials;
    let resolve = |_: &AwsSettings, region: &str| credentials.resolve(settings.clone(), region.to_owned()).boxed();
    let api_key = call.api_key.as_ref();
    let model = Some(call.model.as_str());
    let configured_bearer = settings.bearer_token.as_ref();
    let request_data = &payload.data;
    let stream = Some(call.stream.0);
    if let Some(api_base) = mantle_url {
        let mut globals = mantle_globals(&runtime.globals, region_inputs);
        if configured_bearer.is_some() {
            globals.aws_bearer_token = configured_bearer.cloned();
        }
        let request = mantle::SignRequest { headers, optional_params: &convert(options)?, request_data,
            api_base, api_key, model, stream, fake_stream: Some(payload.fake_stream), globals: &globals, now };
        return mantle::sign_request(request, resolve).await.map_err(mantle_failure);
    }
    let url = urls::destination(call, runtime, region_inputs, &options)?;
    if matches!(call.tag, Tag::OpenAi | Tag::RuntimeChatCompletions) {
        let surface = if call.tag == Tag::OpenAi { Surface::Invoke } else { Surface::Runtime };
        let request = SignRequest { headers, optional_params: &options, request_data, api_base: &url,
            api_key, configured_bearer, model, stream, fake_stream: Some(payload.fake_stream), region_inputs, now };
        let signer = AwsSigner { credentials: Identity(credentials, settings) };
        return auth::sign_request(surface, request, &signer).await.map_err(auth_failure);
    }
    let platform = call.tag == Tag::ClaudePlatform;
    if platform && resolve_api_key(api_key, &runtime.platform.environment).is_some() {
        let mut unsigned = payload.data;
        if payload.fake_stream { unsigned.shift_remove("stream"); }
        return Ok(AwsSignedRequest { method: "POST".to_owned(), url, headers: payload.headers.into_iter().collect(), body: serde_json::to_vec(&unsigned).map_err(rejected)? });
    }
    let service = if platform { ServiceName::AwsExternalAnthropic } else { ServiceName::Bedrock };
    let request = ServiceRequest { service, headers, optional_params: &options.into_iter().collect(), request_data, api_base: &url, model, api_key, configured_bearer, region_inputs, now };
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
    let status = match &error {
        SigningError::NoCredentials | SigningError::Credential(_) => 401,
        SigningError::MissingRegion => 400,
        SigningError::Auth(_) => return rejected(error),
        SigningError::Endpoint(_)
        | SigningError::SigV4(_)
        | SigningError::Join(_)
        | SigningError::ExecutorClosed => 500,
    };
    provider_error(status, error)
}

#[rustfmt::skip]
async fn agentcore(inputs: &Inputs<'_>, settings: &AwsSettings, region_inputs: RegionInputs<'_>) -> Result<AwsSignedRequest, OperationError> {
    let call = inputs.call;
    let options = agentcore_options(call)?;
    let mut headers = pairs(&call.headers);
    let mut payload = agentcore_payload(&convert::<_, Vec<_>>(&inputs.chat.request.messages)?, &options, &call.metadata, &mut headers, (inputs.runtime.sources.clock.next_id)()).map_err(rejected)?;
    // LiteLLM's HTTP composition merges extra_body over the transformed AgentCore payload before signing.
    if let Some(extra) = &call.extra_body { let fields: IndexMap<String, Json> = convert(extra)?; payload.extend(fields); }
    let url = agentcore_url(&call.model, &options).map_err(rejected)?;
    let request = agentcore_signing::SignRequest {
        headers: &headers, optional_params: &options, request_data: &payload, api_base: &url,
        model: Some(&call.model), api_key: call.api_key.as_ref(),
        configured_bearer: settings.bearer_token.as_ref(), region_inputs,
        now: (inputs.runtime.sources.now)(),
    };
    let credentials = &inputs.runtime.credentials;
    agentcore_signing::sign_request(request, |_, region| credentials.resolve(settings.clone(), region.to_owned()).boxed())
        .await
        .map_err(|error| {
            if let AgentCoreRequestError::Signing { source } = error {
                return signing(source);
            }
            rejected(error)
        })
}

#[rustfmt::skip]
fn agentcore_options(call: &Completion) -> Result<ParamMap, OperationError> {
    let mut options = call.optional.clone();
    if let Some(endpoint) = &call.api_base { options.insert("aws_bedrock_runtime_endpoint".to_owned(), convert(endpoint)?); }
    Ok(options)
}

fn pairs(headers: &BTreeMap<String, String>) -> Vec<(String, Option<String>)> {
    headers
        .iter()
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .collect()
}

async fn invoke_agent(
    inputs: &Inputs<'_>,
    settings: &AwsSettings,
    region_inputs: RegionInputs<'_>,
) -> Result<AwsSignedRequest, OperationError> {
    let call = inputs.call;
    let runtime = inputs.runtime;
    let url = agent_endpoint(inputs, region_inputs)?;
    let messages: Vec<_> = convert(&inputs.chat.request.messages)?;
    let mut data = payload::transform_request(&messages, &call.optional).map_err(rejected)?;
    if let Some(extra) = &call.extra_body {
        data.extend(convert::<_, IndexMap<String, Json>>(extra)?);
    }
    let request = agent_signing::SignRequest {
        headers: &pairs(&call.headers),
        optional_params: &call.optional,
        request_data: &data,
        api_base: &url,
        api_key: call.api_key.as_ref(),
        configured_bearer: settings.bearer_token.as_ref(),
        model: Some(&call.model),
        stream: Some(call.stream.0),
        fake_stream: Some(SHOULD_FAKE_STREAM),
        region_inputs,
        now: (runtime.sources.now)(),
    };
    agent_signing::sign_request(request, |_, region| {
        runtime
            .credentials
            .resolve(settings.clone(), region.to_owned())
            .boxed()
    })
    .await
    .map_err(|error| {
        if let InvokeAgentRequestError::Signing { source } = error {
            return signing(source);
        }
        rejected(error)
    })
}

fn agent_endpoint(
    inputs: &Inputs<'_>,
    region_inputs: RegionInputs<'_>,
) -> Result<String, OperationError> {
    let call = inputs.call;
    let runtime = inputs.runtime;
    agent_url(CompleteUrl {
        api_base: call.api_base.as_deref(),
        model: &call.model,
        optional_params: &call.optional,
        environment: InvokeEnvironment {
            runtime_endpoint: runtime.endpoints.aws_bedrock_runtime_endpoint.as_deref(),
            region_inputs,
        },
        generated_session_id: (runtime.sources.clock.next_id)(),
    })
    .map_err(rejected)
}
