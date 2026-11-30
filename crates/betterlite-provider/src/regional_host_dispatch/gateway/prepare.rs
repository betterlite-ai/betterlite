use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::ParameterMapping;
use betterlite_openai::gigachat_chat::options::SUPPORTED_OPENAI_PARAMS;
use betterlite_openai::gigachat_chat::options::map_openai_params;
use betterlite_openai::minimax_chat;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, Object as OpenAiObject, OpenAiConfig,
    OpenAiSettings,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_prompts::message_content::Message;
use chrono::Utc;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method};
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use url::Url;
use uuid::Uuid;

use crate::anthropic_dispatch::gateway::logging as call_logging;
use crate::anthropic_dispatch::gateway::logging::TracingSink;
use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::hosted_platform_dispatch::handler::{ChatCompletionHandler, HandlerError};
use crate::operation::{ChatOperation, OperationError, OperationRequest, RequestKind};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedRequest};
use crate::regional_host_dispatch::chat;
use crate::regional_host_dispatch::context::{CallLogging, DispatchContext};
use crate::regional_host_dispatch::logging as regional_logging;
use crate::transform_retry::TransformRetry;

use super::execute::gigachat_error;
use super::runtime::RegionalRuntime;
use super::{
    Call, GigachatCall, Regional, RegionalPrepared, RegionalRequest, dispatch_error, failure,
    unavailable,
};
use crate::regional_host_dispatch::{compatible_gateway, embedding_gateway, nlp_cloud_gateway};

// The text route's bridge names this passthrough key when its client sent no stream flag, and LiteLLM's text arm then sends none.
pub const TEXT_COMPLETION_STREAM_ABSENT: &str = "text_completion_stream_absent";

// The capture handler: the arms run their chains once and hand back the call execute sends.
struct Capture;

impl ChatCompletionHandler for Capture {
    type Reply = CompletionCall;

    fn complete(&self, call: &CompletionCall) -> Result<CompletionCall, HandlerError> {
        Ok(call.clone())
    }
}

pub(super) fn prepare(
    regional: Regional,
    request: &OperationRequest,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Result<PreparedRequest, OperationError> {
    let (operation, stream) = match request.kind() {
        RequestKind::Chat(operation) => (operation, false),
        RequestKind::Stream(operation) => (operation, true),
        RequestKind::Embedding(operation) => {
            return embedding_gateway::prepare(regional, operation, deployment);
        }
        RequestKind::Other => return Err(unavailable(regional)),
    };
    // The ten members run their own arm: B10230's GigaChat and MiniMax, the NLP Cloud handler, or a compatible config.
    match regional {
        Regional::NlpCloud => nlp_cloud_gateway::prepare(operation, deployment, stream),
        Regional::Gigachat | Regional::Minimax => {
            // a buffered text call whose client named no stream keeps it absent; every other call names the flag
            let absent = !stream
                && operation
                    .request
                    .passthrough
                    .contains_key(TEXT_COMPLETION_STREAM_ABSENT);
            gateway_chat(
                regional,
                operation,
                deployment,
                catalog,
                (!absent).then_some(stream),
            )
        }
        Regional::Dashscope
        | Regional::Qwencloud
        | Regional::QwenAiPlatform
        | Regional::Ai21Chat
        | Regional::Modelscope
        | Regional::Tencent
        | Regional::Volcengine => {
            compatible_gateway::prepare(regional, operation, deployment, catalog, stream)
        }
    }
}

fn gateway_chat(
    regional: Regional,
    operation: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: Option<bool>,
) -> Result<PreparedRequest, OperationError> {
    let mut fields = body::chat_request_fields(&operation.request)?;
    // the bridge's own marker names the route's stream, so it is not a provider parameter
    fields
        .params
        .retain(|name, _value| name != TEXT_COMPLETION_STREAM_ABSENT);
    let messages: Vec<Message> =
        regional_logging::convert(&operation.request.messages).map_err(dispatch_error)?;
    let optional = options(regional, &fields.params, deployment, catalog, stream)?;
    let call = dispatched(
        regional,
        &messages,
        &optional,
        deployment,
        stream.unwrap_or(false),
    )?;
    let prepared = if matches!(regional, Regional::Gigachat) {
        Call::Gigachat(Box::new(GigachatCall { call }))
    } else {
        Call::Minimax(Box::new(minimax_call(
            &call,
            &fields.messages,
            deployment,
            operation.request.model.as_deref(),
        )?))
    };
    Ok(PreparedRequest::Regional(RegionalPrepared {
        call: prepared,
        request: RegionalRequest::Chat(Box::new(operation.request.clone())),
        stream: stream.unwrap_or(false),
    }))
}

// The chains of B8312's arm, run over the deployment's own values and the mapped options.
pub(crate) fn dispatched(
    regional: Regional,
    messages: &[Message],
    optional: &Object,
    deployment: &Deployment,
    stream: bool,
) -> Result<CompletionCall, OperationError> {
    let runtime = runtime_for(regional, deployment)?;
    let litellm_params = Object::new();
    let api_base = Some(deployment.api_base.as_str()).filter(|base| !base.is_empty());
    let context = DispatchContext {
        acompletion: true,
        api_base,
        api_key: deployment.api_key.as_ref(),
        custom_llm_provider: regional.slug(),
        headers: None,
        litellm_params: &litellm_params,
        messages,
        model: &deployment.model,
        optional_params: optional,
        provider_config: Some(regional.tag()),
        stream: Some(stream),
        timeout: Some(deployment.timeout),
        settings: &runtime.keys,
    };
    let (mut state, env) = call_logging::state(
        &TracingSink,
        &runtime.redactor,
        &deployment.model,
        &Uuid::new_v4().to_string(),
        Utc::now().fixed_offset(),
    )
    .map_err(|source| failure(format!("the call logging could not start: {source}")))?;
    let mut log = CallLogging {
        state: &mut state,
        env: &env,
    };
    let reply = chat::dispatch(regional.tag(), &context, &Capture, &mut log).ok_or_else(|| {
        failure(format!(
            "the {} arm does not run through the gateway",
            regional.slug()
        ))
    })?;
    reply.map_err(dispatch_error)
}

// The runtime every built arm sends through, and the uploader key a GigaChat call needs.
fn runtime_for(
    regional: Regional,
    deployment: &Deployment,
) -> Result<&RegionalRuntime, OperationError> {
    let Some(runtime) = deployment.regional.as_deref() else {
        return Err(unavailable(regional));
    };
    // The uploader is kept per deployment, so a GigaChat call without the id cannot pick one.
    if (regional, deployment.model_id.as_deref()) == (Regional::Gigachat, None) {
        return Err(unavailable(regional));
    }
    Ok(runtime)
}

fn options(
    regional: Regional,
    params: &IndexMap<String, JsonValue>,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: Option<bool>,
) -> Result<Object, OperationError> {
    let (policy, _call_drop) = body::parameter_policy(params, deployment)?;
    let supported = supported_names(regional, deployment, catalog);
    let mapping = body::listed_parameters(params, &supported, &deployment.model, deployment)?;
    let mut optional = options_body(regional, mapping, stream)?;
    body::drop_nested_paths(&mut optional, &policy.additional_drop_params)?;
    regional_logging::convert(&optional).map_err(dispatch_error)
}

// _check_valid_arg runs against GigaChat's own list, or MiniMax's config list, before any name is mapped.
fn supported_names(
    regional: Regional,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
) -> Vec<&'static str> {
    if matches!(regional, Regional::Gigachat) {
        return SUPPORTED_OPENAI_PARAMS.to_vec();
    }
    // _complete_minimax runs an OpenAI config of its own; the deployment's key and base are resolved later.
    let config = OpenAiConfig {
        family: ConfigFamily::OpenAi,
        api_key: None,
        headers: Headers::new(),
        settings: OpenAiSettings::default(),
    };
    // litellm.supports_reasoning: MiniMax's config adds thinking when the cost map entry says the model reasons.
    let reasons = deployment.regional.as_deref().is_some_and(|runtime| {
        runtime.supports_reasoning(&deployment.model, minimax_chat::PROVIDER)
    });
    minimax_chat::supported_params(&deployment.model, &config, catalog, reasons)
}

// GigaChat's OpenAI names run through map_openai_params; MiniMax's pass through with the stream options its config adds.
fn options_body(
    regional: Regional,
    mapping: ParameterMapping,
    stream: Option<bool>,
) -> Result<IndexMap<String, JsonValue>, OperationError> {
    if matches!(regional, Regional::Gigachat) {
        let mut requested: OpenAiObject = body::convert(mapping.standard)?;
        // GigaChat's transform copies stream from the optional params, and the text route's absent flag stays absent
        if let Some(named) = stream {
            requested.insert(
                String::from("stream"),
                body::convert(JsonValue::Bool(named))?,
            );
        }
        let mut mapped =
            map_openai_params(&requested, OpenAiObject::new()).map_err(gigachat_error)?;
        mapped.extend(body::convert::<_, OpenAiObject>(mapping.provider_fields)?);
        return regional_logging::convert(&mapped).map_err(dispatch_error);
    }
    let mut optional: IndexMap<String, JsonValue> = body::convert(mapping.standard)?;
    optional.extend(body::convert::<_, IndexMap<_, _>>(mapping.provider_fields)?);
    // LiteLLM's OpenAI transform_request writes the stream flag it was given, and the text route gives none
    if let Some(named) = stream {
        optional.insert(String::from("stream"), JsonValue::Bool(named));
        if named && !optional.contains_key("stream_options") {
            let usage = IndexMap::from([(String::from("include_usage"), JsonValue::Bool(true))]);
            optional.insert(String::from("stream_options"), JsonValue::Object(usage));
        }
    }
    Ok(optional)
}

// The whole MiniMax request: the OpenAI body its GPT config maps and the bearer validate_environment writes.
fn minimax_call(
    call: &CompletionCall,
    messages: &JsonValue,
    deployment: &Deployment,
    request_model: Option<&str>,
) -> Result<PreparedChat, OperationError> {
    let url = minimax_chat::complete_url(call.api_base.as_deref(), None);
    let parsed = Url::parse(&url).map_err(|source| {
        failure(format!(
            "the MiniMax chat url {url} cannot be read: {source}"
        ))
    })?;
    let mut body: OpenAiObject = OpenAiObject::new();
    body.insert(
        String::from("model"),
        body::convert(JsonValue::Text(deployment.model.clone()))?,
    );
    body.insert(String::from("messages"), body::convert(messages.clone())?);
    body.extend(body::convert::<_, OpenAiObject>(
        call.optional_params.clone(),
    )?);
    let encoded = serde_json::to_vec(&body).map_err(|source| OperationError::Encode { source })?;
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Some(key) = &call.api_key {
        let value = body::authorization_value(&format!("Bearer {}", key.expose_secret()))?;
        headers.insert(AUTHORIZATION, value);
    }
    Ok(PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: parsed,
            headers,
            body: encoded,
            deadline: deployment.timeout,
            body_limit: None,
        },
        retry: TransformRetry::DISABLED,
        client_model: request_model.map(str::to_owned),
    })
}
