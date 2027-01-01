use std::collections::BTreeSet;
use std::error::Error as StdError;

use betterlite_logging::exporter_options::redaction::REDACTED_TEXT;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::error::PrePostError;
use betterlite_logging::logging_pre_post::masking::masked_chat_body;
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_models::decisions::Json;
use betterlite_openai::request::is_credential_header;
use betterlite_prompts::arguments::json::Json as PromptJson;
use http::HeaderMap;
use http::header::{HeaderName, HeaderValue};
use indexmap::IndexMap;

use crate::anthropic_http_stream::completion::ParameterError;
use crate::anthropic_http_stream::transport::StreamTransport;
use crate::headers::AnthropicHeaders;
use crate::headers::environment::{
    EnvironmentRequest, HeaderLiteLlmParams, HeaderParams, validate_environment,
};
use crate::request::BillingHeader;
use crate::request::beta_headers::ANTHROPIC_BETA_HEADER;
use crate::usage::ReasoningTokenCounter;

use super::config::{ChatConfig, TransformOutcome, TransformRequest};
use super::error::ChatCallError;
use super::transport::ChatTransport;
use super::{CallStyle, ChatCall, ChatDeps};

pub struct Prepared {
    pub body: IndexMap<String, Json>,
    pub recorded_body: IndexMap<String, Json>,
    pub header_map: HeaderMap,
    pub optional_params: IndexMap<String, Json>,
    pub stream: bool,
    pub json_mode: bool,
}
struct Params {
    optional: IndexMap<String, Json>,
    transform: IndexMap<String, Json>,
    is_vertex_request: bool,
}
type PrepareResult<Client, Counter> = Result<
    Prepared,
    ChatCallError<
        <Client as StreamTransport>::Failure,
        <Counter as ReasoningTokenCounter>::Failure,
    >,
>;

pub(super) async fn prepare<'request, 'deps, Config, Client, Counter>(
    call: &'request ChatCall<'_>,
    deps: &'request mut ChatDeps<'deps, Config, Client, Counter>,
) -> PrepareResult<Client, Counter>
where
    'deps: 'request,
    Config: ChatConfig,
    Client: ChatTransport,
    Counter: ReasoningTokenCounter + Send,
{
    let mut optional_params = call.optional_params.clone();
    let stream = take_bool(&mut optional_params, "stream", false)?;
    let json_mode = take_bool(&mut optional_params, "json_mode", false)?;
    let params = take_params(optional_params)?;
    let mut outcome = map_request(deps.config, call, &params).await?;
    deps.config
        .filter_request_betas(
            call.custom_llm_provider,
            &mut outcome.headers.values,
            &mut outcome.body,
        )
        .map_err(|source| ChatCallError::Filter { source })?;
    // The pre-call record shares the provider's final stream flag.
    if stream {
        outcome.body.insert("stream".to_owned(), Json::Bool(true));
    }
    let header_map = header_map(&outcome.headers.values)?;
    mask_log_headers(&mut outcome.headers.values, &call.caller_headers);
    let recorded_body = deps.record_request(call.api_base, &call.messages, &outcome, None)?;
    Ok(Prepared {
        body: outcome.body,
        recorded_body,
        header_map,
        optional_params: params.optional,
        stream,
        json_mode,
    })
}
async fn map_request<Config, ClientFailure, CounterFailure>(
    config: &Config,
    call: &ChatCall<'_>,
    params: &Params,
) -> Result<TransformOutcome, ChatCallError<ClientFailure, CounterFailure>>
where
    Config: ChatConfig,
    ClientFailure: StdError + Send + Sync + 'static,
    CounterFailure: StdError + Send + Sync + 'static,
{
    let validated = validated_headers(call, &params.optional, params.is_vertex_request)?;
    let transform = TransformRequest {
        model: call.model,
        custom_llm_provider: Some(call.custom_llm_provider),
        messages: &call.messages,
        optional_params: &params.transform,
        litellm_params: &call.litellm_params,
        headers: &validated,
        billing_header: BillingHeader::Keep,
    };
    let result = if call.style == CallStyle::Async {
        config.async_transform_outcome(&transform).await
    } else {
        config.transform_outcome(&transform)
    };
    result.map_err(|source| ChatCallError::Prepare { source })
}
fn take_params(mut popped: IndexMap<String, Json>) -> Result<Params, ParameterError> {
    let is_vertex_request = take_bool(&mut popped, "is_vertex_request", false)?;
    let _vertex_location = popped.shift_remove("vertex_count_tokens_location");
    let mut transform_params = popped.clone();
    transform_params.insert(
        "is_vertex_request".to_owned(),
        Json::Bool(is_vertex_request),
    );
    Ok(Params {
        optional: popped,
        transform: transform_params,
        is_vertex_request,
    })
}
fn validated_headers<ClientFailure, CounterFailure>(
    call: &ChatCall<'_>,
    optional_params: &IndexMap<String, Json>,
    is_vertex_request: bool,
) -> Result<AnthropicHeaders, ChatCallError<ClientFailure, CounterFailure>>
where
    ClientFailure: StdError + Send + Sync + 'static,
    CounterFailure: StdError + Send + Sync + 'static,
{
    let header_options = HeaderParams {
        tools: option_list(optional_params, "tools")?,
        mcp_servers: option_list(optional_params, "mcp_servers")?,
        thinking: non_null(optional_params, "thinking").map(prompt_json),
        is_vertex_request,
        container: non_null(optional_params, "container").cloned(),
    };
    let messages: Vec<PromptJson> = call.messages.iter().map(prompt_json).collect();
    let litellm_params = lite_llm_params(&call.litellm_params)?;
    validate_environment(
        &EnvironmentRequest {
            model: call.model,
            caller_headers: &call.caller_headers,
            api_key: call.api_key,
            api_base: Some(call.api_base),
            litellm_params: &litellm_params,
            messages: &messages,
            optional_params: &header_options,
            effort_used: call.effort_used,
        },
        call.settings,
    )
    .map_err(ChatCallError::from)
}
impl<Config, Client, Counter> ChatDeps<'_, Config, Client, Counter> {
    pub fn record_request(
        &mut self,
        api_base: &str,
        messages: &[Json],
        outcome: &TransformOutcome,
        extra_body: Option<&Json>,
    ) -> Result<IndexMap<String, Json>, PrePostError> {
        let recorded = masked_chat_body(&outcome.body, extra_body).map_err(|error| {
            PrePostError::BodyMasking {
                message: error.to_string(),
            }
        })?;
        let call = PreCall {
            input: Json::List(messages.to_vec()),
            model: None,
            additional_args: AdditionalArgs {
                api_base: Some(api_base.to_owned()),
                headers: Some(headers_args(&outcome.headers.values)),
                complete_input_dict: Some(RawBody::Object(recorded.clone())),
                request_str: None,
                openai_sdk: None,
                passthrough: IndexMap::new(),
            },
        };
        pre_call(self.state, &call, self.env)?;
        Ok(recorded)
    }
}
fn take_bool(
    options: &mut IndexMap<String, Json>,
    field: &'static str,
    default: bool,
) -> Result<bool, ParameterError> {
    match options.shift_remove(field) {
        None | Some(Json::Null) => Ok(default),
        Some(Json::Bool(value)) => Ok(value),
        Some(_) => Err(ParameterError { field }),
    }
}
fn option_list(
    options: &IndexMap<String, Json>,
    field: &'static str,
) -> Result<Option<Vec<PromptJson>>, ParameterError> {
    match non_null(options, field) {
        None => Ok(None),
        Some(Json::List(items)) => Ok(Some(items.iter().map(prompt_json).collect())),
        Some(_) => Err(ParameterError { field }),
    }
}
fn non_null<'options>(
    options: &'options IndexMap<String, Json>,
    field: &str,
) -> Option<&'options Json> {
    options
        .get(field)
        .filter(|value| !matches!(value, Json::Null))
}
fn lite_llm_params(params: &IndexMap<String, Json>) -> Result<HeaderLiteLlmParams, ParameterError> {
    let api_base = match params.get("api_base") {
        None | Some(Json::Null) => None,
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            return Err(ParameterError { field: "api_base" });
        }
    };
    let use_bearer_for_custom_base = match params.get("use_bearer_for_custom_base") {
        None | Some(Json::Null) => false,
        Some(Json::Bool(value)) => *value,
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            return Err(ParameterError {
                field: "use_bearer_for_custom_base",
            });
        }
    };
    Ok(HeaderLiteLlmParams {
        api_base,
        use_bearer_for_custom_base,
    })
}
// LiteLLM passes the same values to the header checks and to the request transform, which keeps them as sent
fn prompt_json(value: &Json) -> PromptJson {
    match value {
        Json::Null => PromptJson::Null,
        Json::Bool(flag) => PromptJson::Bool(*flag),
        Json::Number(number) => PromptJson::Number(number.clone()),
        Json::Text(text) => PromptJson::Text(text.clone()),
        Json::List(items) => PromptJson::List(items.iter().map(prompt_json).collect()),
        Json::Object(fields) => PromptJson::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), prompt_json(item)))
                .collect(),
        ),
    }
}
fn mask_log_headers(headers: &mut IndexMap<String, String>, caller: &IndexMap<String, String>) {
    // The beta filter can merge caller flags or replace them entirely with provider flags.
    let betas: BTreeSet<_> = caller
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case(ANTHROPIC_BETA_HEADER))
        .flat_map(|(_, value)| value.split(',').map(str::trim))
        .collect();
    for (name, value) in headers {
        let supplied = if name == ANTHROPIC_BETA_HEADER {
            value.split(',').any(|beta| betas.contains(beta.trim()))
        } else {
            caller.contains_key(name)
        };
        if is_credential_header(&name.to_ascii_lowercase()) || supplied {
            REDACTED_TEXT.clone_into(value);
        }
    }
}
fn headers_args(headers: &IndexMap<String, String>) -> IndexMap<String, Json> {
    headers
        .iter()
        .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
        .collect()
}
fn header_map<ClientFailure, CounterFailure>(
    headers: &IndexMap<String, String>,
) -> Result<HeaderMap, ChatCallError<ClientFailure, CounterFailure>>
where
    ClientFailure: StdError + Send + Sync + 'static,
    CounterFailure: StdError + Send + Sync + 'static,
{
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            HeaderName::try_from(name.as_str())?,
            HeaderValue::try_from(value.as_str())?,
        );
    }
    Ok(map)
}
