use crate::operation::{
    ChatOperation, EmbeddingOperation, OperationError, OperationRequest, OperationResult,
    RequestKind,
};
use crate::prepared::body;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::transform_retry::{TransformOnUnprocessable, send_with_retry};
use betterlite_azure::azure_chat_base_policy::SUPPORTED_OPENAI_PARAMS;
use betterlite_azure::chat_params::{error::ChatParamsError, gpt5, o_series};
use betterlite_context::chat_config_selection::azure::is_o_series_model;
use betterlite_context::owned_parameter_names::owned_names;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::params::{ParameterError, ParameterPolicy, classification};
use betterlite_openai::completion_chat_bridge::reasoning::Reasoning;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers, Object as Params};
use betterlite_openai::reasoning_models::{DropParams, gpt_5};
use betterlite_prompts::arguments::json::{Json, Object};
use error::AzureProviderError;
use futures_executor::block_on;
use secrecy::SecretString;
use serde::Deserialize;
pub mod call;
pub mod call_environment;
pub mod compose;
pub mod error;
pub mod fixtures;
// operation.rs names the dispatch outcome, and the fixture module holds the type
pub(crate) use fixtures::types::AzureResult;
mod reply;
mod resolve;
mod tests;
mod wire;
// The call kwargs LiteLLM reads before the provider body; none of them is sent to Azure
const DISCARDED_KEYS: &str = "api_type drop_params allowed_openai_params additional_drop_params stream_timeout num_retries organization mock_delay mock_timeout";
const EMBEDDING_KEYS: &str = "api_base api_key api_version timeout max_retries headers extra_headers extra_body azure_ad_token metadata";
const OPTION_KEYS: &str = "api_base api_version api_key headers extra_headers max_retries extra_body azure_ad_token timeout";
#[derive(Deserialize)]
struct CallOptions {
    api_base: Option<String>,
    api_version: Option<String>,
    api_key: Option<String>,
    headers: Option<Headers>,
    extra_headers: Option<Headers>,
    max_retries: Option<Json>,
    extra_body: Option<Json>,
    azure_ad_token: Option<String>,
    timeout: Option<f64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Azure {
    pub(crate) composition: call::AdapterComposition,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AzureRequest;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AzurePrepared;
impl Adapter for Azure {
    const NAME: &'static str = "azure";
    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        _catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        // a call site that skipped the live read would send no key, so it fails instead
        if self.composition.0.live_secrets.is_some() {
            return Err(OperationError::from(AzureProviderError::UnreadEnvironment));
        }
        prepared(&self.composition.0, call_request(request, deployment)?)
    }
    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        send_with_retry(client, prepared, deployment, self).await
    }
    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        reply::decode(prepared, upstream)
    }
}
impl TransformOnUnprocessable for Azure {}
fn prepared(
    composition: &call::Composition,
    request: call::Request,
) -> Result<PreparedRequest, OperationError> {
    compose::prepare(composition, request)
        .map(compose::prepared_request)
        .map_err(OperationError::from)
}
// LiteLLM's router passes its own stream default to a routed chat, so the chat body always carries the key
fn call_request(
    request: &OperationRequest,
    deployment: &Deployment,
) -> Result<call::Request, OperationError> {
    match request.kind() {
        RequestKind::Chat(chat) => chat_call(chat, deployment, false),
        RequestKind::Stream(chat) => chat_call(chat, deployment, true),
        RequestKind::Embedding(embedding) => Ok(call::Request::Embedding(Box::new(
            embedding_call(embedding, deployment)?,
        ))),
        RequestKind::Other => Err(reply::unsupported()),
    }
}
fn supported(config: &Reasoning<'_>, model: &str) -> Vec<&'static str> {
    let mut flags = config.flags;
    let catalog = &config.catalog;
    let mut names = |target: &str| {
        if is_o_series_model(config.model) {
            block_on(o_series::supported_params(&mut flags, target, catalog))
        } else {
            block_on(gpt5::supported_params(&mut flags, target, catalog))
        }
    };
    let mut accepted = names(model);
    if model != config.model {
        accepted.extend(names(config.model));
    }
    accepted
}

fn map_reasoning(
    config: &Reasoning<'_>,
    mut input: Params,
    policy: &ParameterPolicy,
) -> Result<Object, OperationError> {
    let mut mapped = Params::new();
    let drop_params = DropParams {
        global: false,
        request: policy.drop_params,
    };
    let model = config.model;
    let use_o_series = is_o_series_model(model);
    let result = if use_o_series {
        block_on(config.map_o_series(&mut input, &mut mapped, drop_params))
            .map_err(ChatParamsError::from)
    } else {
        let mut flags = config.flags;
        let mut mapping = gpt_5::Mapping {
            model,
            catalog: &config.catalog,
            drop_params,
            non_default_params: &mut input,
            optional_params: &mut mapped,
        };
        block_on(gpt5::map_params(&mut flags, &mut mapping))
    };
    result.map_err(|error| OperationError::Parameters {
        source: ParameterError::Unsupported {
            model: model.to_owned(),
            names: vec![error.to_string()],
        },
    })?;
    // Azure's o-series list already validated the remaining inputs, including tools the OpenAI mapper skips.
    for (name, value) in input {
        if use_o_series || policy.allowed_openai_params.contains(&name) {
            mapped.entry(name).or_insert(value);
        }
    }
    body::convert(mapped)
}

fn chat_call(
    chat: &ChatOperation,
    deployment: &Deployment,
    stream: bool,
) -> Result<call::Request, OperationError> {
    let mut fields = body::chat_request_fields(&chat.request)?;
    let (optional, credentials) = chat_options(&mut fields, deployment, &chat.model)?;
    Ok(call::Request::Chat(Box::new(call::ChatCall {
        model: chat.model.clone(),
        client_model: chat.request.model.clone(),
        messages: resolve::convert(&fields.messages)?,
        optional,
        credentials,
        stream: Some(stream),
        supplied: None,
        openai_system_messages_first: deployment.openai_system_messages_first,
    })))
}
fn chat_options(
    fields: &mut body::ChatRequestFields,
    deployment: &Deployment,
    target: &str,
) -> Result<(Object, call::Credentials), OperationError> {
    let hint: Option<String> = body::convert(fields.params.shift_remove("base_model"))?;
    let base = hint.filter(|name| !name.is_empty());
    let mut optional: Object = resolve::convert(&fields.params)?;
    // Text logprobs carries a depth on the wire, but the shared chat validator reads a flag.
    if let Some(depth @ JsonValue::Number(_)) = fields.params.get_mut("logprobs") {
        *depth = JsonValue::Bool(true);
    }
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let model = base.as_deref().unwrap_or(target);
    let reasoning = deployment
        .anthropic
        .as_ref()
        .and_then(|runtime| Reasoning::azure(model, &runtime.catalog));
    let names = reasoning.as_ref().map_or_else(
        || SUPPORTED_OPENAI_PARAMS.to_vec(),
        |config| supported(config, target),
    );
    fields.params.shift_remove("extra_body");
    let mapping = body::listed_parameters(&fields.params, &names, target, deployment)?;
    optional.retain(|name, _| name != "metadata" && !mapping.dropped_fields.contains(name));
    if let Some(config) = &reasoning {
        let standard: Object = optional
            .extract_if(.., |name, _| mapping.standard.contains_key(name))
            .collect();
        optional.extend(map_reasoning(config, body::convert(standard)?, &policy)?);
    }
    merge_extras(&mut optional, &policy.additional_drop_params);
    body::drop_nested_paths(&mut optional, &policy.additional_drop_params)?;
    let mut credentials = credentials(&mut optional, deployment)?;
    credentials.base_model = base;
    Ok((optional, credentials))
}
fn merge_extras(optional: &mut Object, drops: &[String]) {
    let text = ["best_of", "echo"].map(|name| optional.shift_remove_entry(name));
    if drops.iter().any(|name| name == "extra_body") {
        optional.shift_remove("extra_body");
        return;
    }
    let body = optional
        .entry("extra_body".to_owned())
        .or_insert_with(|| Json::Object(Object::new()));
    if let Json::Object(extra) = body {
        extra.extend(text.into_iter().flatten());
        let controls = owned_names();
        extra.retain(|name, _| {
            !classification::RESERVED_PARAMETER_NAMES.contains(&name.as_str())
                && (name == "metadata" || !controls.contains(name))
                && !drops.contains(name)
        });
    }
}
fn embedding_call(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<call::EmbeddingCall, OperationError> {
    let mut request: EmbeddingRequest = embedding.request.clone();
    let mut passthrough = Object::new();
    for name in EMBEDDING_KEYS.split(' ') {
        if let Some(value) = request.passthrough.shift_remove(name) {
            let parsed: Json = serde_json::from_value(value)
                .map_err(|source| OperationError::Encode { source })?;
            passthrough.insert(name.to_owned(), parsed);
        }
    }
    let credentials = credentials(&mut passthrough, deployment)?;
    Ok(call::EmbeddingCall {
        model: embedding.model.clone(),
        request,
        credentials,
    })
}
fn options(optional: &mut Object) -> Result<CallOptions, OperationError> {
    let mut values = Object::new();
    for name in OPTION_KEYS.split(' ') {
        if let Some(value) = optional.shift_remove(name) {
            values.insert(name.to_owned(), value);
        }
    }
    resolve::convert(&Json::Object(values)).map_err(OperationError::from)
}
fn credentials(
    optional: &mut Object,
    deployment: &Deployment,
) -> Result<call::Credentials, OperationError> {
    for name in DISCARDED_KEYS.split(' ') {
        optional.shift_remove(name);
    }
    let options = options(optional)?;
    Ok(call::Credentials {
        // a deployment that names no base carries an empty one, so Azure's own chain picks the base
        api_base: options
            .api_base
            .or_else(|| (!deployment.api_base.is_empty()).then(|| deployment.api_base.clone())),
        api_version: options.api_version,
        api_key: options
            .api_key
            .map(SecretString::from)
            .or_else(|| deployment.api_key.clone()),
        headers: options.headers,
        extra_headers: options.extra_headers,
        max_retries: options.max_retries,
        extra_body: options.extra_body,
        azure_ad_token: options.azure_ad_token.map(SecretString::from),
        base_model: None,
        timeout: options.timeout.or(Some(deployment.timeout.as_secs_f64())),
    })
}
