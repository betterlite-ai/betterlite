mod plain;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::api::messages_native_transform::capabilities::ThinkingCapabilities;
use betterlite_core::messages_host_binding::live::{CallSources, SourcesRequest, read_sources};
use betterlite_core::messages_host_binding::{MessagesHostConfig, NativeHost};
use betterlite_core::native_messages_hosts::deepseek;
use betterlite_core::native_messages_hosts::error::HostError;
use betterlite_core::native_messages_hosts::keys::BaseSources;
use betterlite_core::native_messages_hosts::minimax;
use betterlite_core::native_messages_hosts::request::{
    EnvironmentRequest, HostRequest, validate_inherited_environment,
};
use betterlite_core::native_messages_hosts::tencent;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Number, json};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::Mutex as AsyncMutex;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Step>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Url(UrlCall),
    Environment(EnvironmentCall),
    Transform(TransformCall),
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Host {
    Deepseek,
    Tencent,
    Minimax,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct UrlCall {
    host: Host,
    api_bases: Vec<Option<String>>,
    environment: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentCall {
    host: Host,
    api_base: Option<String>,
    headers: IndexMap<String, String>,
    optional_params: IndexMap<String, Json>,
    messages: Vec<Json>,
    explicit_api_key: Option<String>,
    global_api_key: Option<String>,
    environment: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransformCall {
    host: Host,
    model: String,
    messages: Vec<Json>,
    max_tokens: i64,
    system: Option<Json>,
    tools: Option<Json>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .build()
            .map_err(|source| invalid(source.to_string()))?;
        let mut answers = Vec::with_capacity(input.calls.len());
        for call in &input.calls {
            answers.push(answer(call, &runtime)?);
        }
        Ok(json!({ "calls": answers }))
    }
}

fn answer(step: &Step, runtime: &Runtime) -> HelperResult {
    match step {
        Step::Url(call) => url(call, runtime),
        Step::Environment(call) => environment(call, runtime),
        Step::Transform(call) => transform(call, runtime),
    }
}

const fn host_config(host: Host) -> MessagesHostConfig {
    match host {
        Host::Deepseek => MessagesHostConfig::Native(NativeHost::DeepSeek),
        Host::Tencent => MessagesHostConfig::Native(NativeHost::Tencent),
        Host::Minimax => MessagesHostConfig::Native(NativeHost::MiniMax),
    }
}

// the gateway's per-call reads over a lookup with no manager, so every name answers from the case environment; b8580 reads through it too
pub(crate) async fn case_sources(
    config: &MessagesHostConfig,
    request: &SourcesRequest<'_>,
    environment: &BTreeMap<String, String>,
) -> Result<CallSources, SecretLookupError> {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment.clone())),
    };
    read_sources(&secrets, config, request).await
}

fn url(call: &UrlCall, runtime: &Runtime) -> HelperResult {
    let headers = IndexMap::new();
    let mut urls = Vec::with_capacity(call.api_bases.len());
    for api_base in &call.api_bases {
        let request = SourcesRequest {
            api_key: None,
            api_base: api_base.as_deref(),
            headers: &headers,
            global_api_key: None,
            use_bearer_for_custom_base: false,
        };
        let host = runtime
            .block_on(case_sources(
                &host_config(call.host),
                &request,
                &call.environment,
            ))
            .map_err(|error| invalid(error.to_string()))?
            .host;
        let sources = BaseSources {
            explicit: api_base.as_deref(),
            environment: host.api_base.as_deref(),
            fallback_environment: host.fallback_api_base.as_deref(),
        };
        urls.push(match call.host {
            Host::Deepseek => deepseek::complete_url(sources),
            Host::Tencent => tencent::complete_url(sources),
            Host::Minimax => minimax::complete_url(sources),
        });
    }
    Ok(json!({ "urls": urls }))
}

fn environment(call: &EnvironmentCall, runtime: &Runtime) -> HelperResult {
    let explicit = call
        .explicit_api_key
        .as_deref()
        .map(|key| SecretString::from(key.to_owned()));
    let global = call
        .global_api_key
        .as_deref()
        .map(|key| SecretString::from(key.to_owned()));
    let sources_request = SourcesRequest {
        api_key: explicit.as_ref(),
        api_base: call.api_base.as_deref(),
        headers: &call.headers,
        global_api_key: global.as_ref(),
        use_bearer_for_custom_base: false,
    };
    let reads = runtime
        .block_on(case_sources(
            &host_config(call.host),
            &sources_request,
            &call.environment,
        ))
        .map_err(|error| invalid(error.to_string()))?;
    let mut headers = call.headers.clone();
    let request = EnvironmentRequest {
        headers: &mut headers,
        explicit_key: explicit.as_ref(),
        environment_key: reads.host.api_key.as_ref(),
        global_key: global.as_ref(),
        api_base: call.api_base.as_deref(),
        optional_params: &call.optional_params,
        messages: &call.messages,
    };
    let api_base = match call.host {
        Host::Deepseek => deepseek::validate_environment(request),
        Host::Tencent | Host::Minimax => validate_inherited_environment(request, &reads.anthropic),
    }
    .map_err(|error| host_failure(&error))?;
    Ok(json!({ "headers": headers, "api_base": api_base }))
}

fn transform(call: &TransformCall, runtime: &Runtime) -> HelperResult {
    let mut parameters = Object::new();
    parameters.insert(
        "max_tokens".to_owned(),
        Json::Number(Number::from(call.max_tokens)),
    );
    if let Some(system) = &call.system {
        parameters.insert("system".to_owned(), system.clone());
    }
    if let Some(tools) = &call.tools {
        parameters.insert("tools".to_owned(), tools.clone());
    }
    let request = HostRequest {
        model: &call.model,
        messages: call.messages.clone(),
        optional_params: parameters,
    };
    let mut capabilities = plain::Plain;
    let body = runtime
        .block_on(transform_for(call.host, &mut capabilities, request))
        .map_err(|error| host_failure(&error))?;
    Ok(json!({
        "system": body.get("system"),
        "messages": body.get("messages"),
        "tools": body.get("tools"),
    }))
}

async fn transform_for<Capabilities>(
    host: Host,
    capabilities: &mut Capabilities,
    request: HostRequest<'_>,
) -> Result<Object, HostError>
where
    Capabilities: ThinkingCapabilities + Send,
{
    match host {
        Host::Deepseek => deepseek::transform_request(capabilities, request).await,
        Host::Tencent => tencent::transform_request(capabilities, request).await,
        Host::Minimax => minimax::transform_request(capabilities, request).await,
    }
}

fn host_failure(error: &HostError) -> Box<HelperError> {
    Box::new(HelperError {
        class: error.class_name().to_owned(),
        status: error.status_code(),
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

fn invalid(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "InvalidInput".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
