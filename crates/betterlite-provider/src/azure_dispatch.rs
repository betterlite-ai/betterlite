use crate::operation::{
    ChatOperation, EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use crate::prepared::body::headers::{insert_sources, text_sources};
use crate::prepared::{PreparedRequest, Upstream, body, deployment::Deployment};
use crate::provider::Adapter;
use crate::transform_retry::{TransformOnUnprocessable, send_with_retry};
use betterlite_azure::azure_chat_base_policy::{SUPPORTED_OPENAI_PARAMS, mapping};
use betterlite_azure::chat_params::capabilities::model_map_lookup_name;
use betterlite_azure::chat_params::{error::ChatParamsError, gpt5, o_series};
use betterlite_context::chat_config_selection::azure::is_o_series_model;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::params::{ParameterError, ParameterPolicy};
use betterlite_openai::completion_chat_bridge::overrides;
use betterlite_openai::completion_chat_bridge::reasoning::{Capabilities, Reasoning};
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_openai::reasoning_models::DropParams;
use betterlite_openai::text_completion_execution::http::headers::TextHeaders;
use betterlite_prompts::arguments::json::{Json, Object};
use call_environment::{call_request, text_headers};
use error::AzureProviderError;
use futures_executor::block_on;
use http::HeaderName;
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
        let call = call_request(request, deployment)?;
        prepared(&self.composition.0, call, text_headers(request))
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
pub fn prepared(
    composition: &call::Composition,
    mut request: call::Request,
    text: Option<&TextHeaders>,
) -> Result<PreparedRequest, OperationError> {
    if let call::Request::Chat(chat) = &mut request
        && let Some(policy) = overrides::take_policy(&mut chat.optional)
            .map_err(|source| OperationError::Encode { source })?
    {
        let credentials = &mut chat.credentials;
        let model = credentials.base_model.as_deref().unwrap_or(&chat.model);
        let operation = call::Operation::Chat;
        let resolved = resolve::resolve(composition, credentials.clone(), operation, Some(model))?;
        let version = resolved.api_version.as_deref();
        let settings = mapping::MapPolicy {
            model,
            api_version: version.unwrap_or(&resolved.default_api_version),
            drop_params: policy.drop_params,
            global_drop_params: false,
        };
        let mapped = &mut chat.optional;
        let input = overrides::take_standard(mapped);
        mapping::map_openai_params(&input, mapped, &settings)
            .map_err(|error| unsupported(model, &ChatParamsError::from(error)))?;
        overrides::restore(mapped, input, &policy);
        if let Some(extra) = credentials.extra_body.take() {
            mapped.insert("extra_body".to_owned(), extra);
        }
        body::drop_nested_paths(mapped, &policy.additional_drop_params)?;
        credentials.extra_body = mapped.shift_remove("extra_body");
    }
    composed(composition, request, text)
}
// Azure falls back to global headers only in the absence of caller headers.
fn composed(
    composition: &call::Composition,
    request: call::Request,
    text: Option<&TextHeaders>,
) -> Result<PreparedRequest, OperationError> {
    let Some(headers) = text.filter(|headers| !headers.merged.is_empty()) else {
        let plan = compose::prepare(composition, request)?;
        return Ok(compose::prepared_request(plan));
    };
    let mut local = composition.clone();
    local.globals.headers = None;
    let mut plan = compose::prepare(&local, request)?;
    for name in headers.merged.keys() {
        HeaderName::try_from(name.as_str()).map_err(AzureProviderError::HeaderName)?;
    }
    insert_sources(&mut plan.http.headers, text_sources(headers))?;
    Ok(compose::prepared_request(plan))
}
fn supported(config: &Reasoning<'_>, model: &str) -> Vec<&'static str> {
    let mut flags = &config.flags;
    let catalog = &config.catalog;
    if is_o_series_model(config.model) {
        block_on(o_series::supported_params(&mut flags, model, catalog))
    } else {
        block_on(gpt5::supported_params(&mut flags, model, catalog))
    }
}
fn unsupported(model: &str, error: &ChatParamsError) -> OperationError {
    OperationError::Parameters {
        source: ParameterError::Unsupported {
            model: model.to_owned(),
            names: vec![error.to_string()],
        },
    }
}
pub fn chat_call(
    chat: &ChatOperation,
    deployment: &Deployment,
    stream: bool,
    flags: Option<Capabilities<'_>>,
) -> Result<call::Request, OperationError> {
    let mut fields = body::chat_request_fields(&chat.request)?;
    let (optional, credentials) = chat_options(&mut fields, deployment, &chat.model, flags)?;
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
    flags: Option<Capabilities<'_>>,
) -> Result<(Object, call::Credentials), OperationError> {
    let hint: Option<String> = body::convert(fields.params.shift_remove("base_model"))?;
    let base = hint.filter(|name| !name.is_empty());
    let mut optional: Object = resolve::convert(&fields.params)?;
    overrides::validation_fields(&mut fields.params);
    let (policy, _call_drop) = body::parameter_policy(&fields.params, deployment)?;
    let model = base.as_deref().unwrap_or(target);
    let live = deployment
        .anthropic
        .as_ref()
        .filter(|_| flags.is_none())
        .map(|runtime| (runtime.catalog_store.load(), &runtime.catalog_keys));
    let catalog = flags.or_else(|| {
        live.as_ref()
            .map(|(snapshot, keys)| Capabilities::live(snapshot, keys))
    });
    let reasoning = catalog.and_then(|capabilities| Reasoning::azure(model, capabilities));
    let names = reasoning.as_ref().map_or_else(
        || SUPPORTED_OPENAI_PARAMS.to_vec(),
        |config| supported(config, model),
    );
    let mut accepted = names.clone();
    if let Some(config) = reasoning.as_ref().filter(|_| model != target) {
        accepted.extend(supported(config, target));
    }
    let listed = body::listed_parameters(&fields.params, &accepted, target, deployment)?;
    optional.retain(|name, _| name != "metadata" && !listed.dropped_fields.contains(name));
    if let Some(config) = &reasoning {
        let input = overrides::take_standard(&mut optional);
        optional.extend(map_reasoning(config, input, &policy, &names)?);
    }
    overrides::merge_extras(&mut optional, &policy.additional_drop_params);
    if reasoning.is_some() {
        body::drop_nested_paths(&mut optional, &policy.additional_drop_params)?;
    }
    let mut credentials = credentials(&mut optional, deployment)?;
    if reasoning.is_none() {
        optional.extend(body::convert::<_, Object>(policy)?);
    }
    credentials.base_model = base;
    Ok((optional, credentials))
}
fn map_reasoning(
    config: &Reasoning<'_>,
    input: Object,
    policy: &ParameterPolicy,
    names: &[&str],
) -> Result<Object, OperationError> {
    let mut params = body::convert(input)?;
    let drops = DropParams {
        global: false,
        request: policy.drop_params,
    };
    let model = config.model;
    let result = if is_o_series_model(model) {
        block_on(config.map_o_series(&mut params, drops, names)).map_err(ChatParamsError::from)
    } else {
        let mut flags = &config.flags;
        let lookup = model_map_lookup_name(model);
        config.map_gpt(&lookup, &mut params, drops, |mapping| {
            block_on(gpt5::map_params(&mut flags, mapping))
        })
    };
    let mut mapped = body::convert(result.map_err(|error| unsupported(model, &error))?)?;
    overrides::restore(&mut mapped, body::convert(params)?, policy);
    Ok(mapped)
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
