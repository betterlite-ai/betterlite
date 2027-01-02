use betterlite_config::sections::settings::JsonValue;
use betterlite_context::resource_config_selection::responses::ResponsesModelFacts;
use betterlite_core::api::response_id_codecs::response::decode_response_id;
use betterlite_core::api::responses_lifecycle_call::error::LifecycleFailure;
use betterlite_core::api::responses_lifecycle_call::executor::HttpReadExecutor;
use betterlite_core::api::responses_lifecycle_call::input::{
    LifecycleTimeout, ReadIdentity, ResponsesInputItemsCall, ResponsesRetrieveCall,
};
use betterlite_core::api::responses_lifecycle_call::service::{
    LifecycleLog, ReadLog, ResponsesLifecycle,
};
use betterlite_core::api::responses_read_http::config::{
    NoWorkloadIdentity, OpenAiReadConfig, ReadEnvironment,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::response_resources::request::InputItemsOrder;
use betterlite_redact::secret::Redactor;
use std::sync::PoisonError;

use super::calls::{ProviderCallFailure, ProviderCalls};
use super::{
    ProviderBody, ProviderFailure, ProviderOperation, ProviderReply, ProviderRequest,
    ProxiedSource, ServerProcessor, caller_metadata, extra_headers, provider_label, text,
};

type ReadLifecycle =
    ResponsesLifecycle<HttpReadExecutor<OpenAiReadConfig<NoWorkloadIdentity>, ProxiedSource>>;

enum ReadCall {
    Retrieve(ResponsesRetrieveCall),
    InputItems(ResponsesInputItemsCall),
}

pub(super) async fn read(
    calls: &ProviderCalls,
    request: ProviderRequest<'_>,
    deployment: &ChatDeployment,
) -> Result<ProviderReply, Box<ProviderCallFailure>> {
    let call = prepare(&request, deployment)?;
    // aget_responses maps its failure with the provider the response id names, else the one it was given
    let provider = text(&request.data, "response_id")
        .and_then(|id| decode_response_id(&id).custom_llm_provider.flatten())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| provider_label(deployment));
    let lifecycle = read_lifecycle(calls, deployment);
    if let Some(handle) = request.handle {
        let read = match &call {
            ReadCall::Retrieve(retrieve) => ReadLog::Retrieve(retrieve),
            ReadCall::InputItems(items) => ReadLog::InputItems(items),
        };
        // one lock for the synchronous update only, never across the provider await
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        lifecycle
            .update_logging(read, &mut state)
            .map_err(|error| {
                Box::new(ProviderCallFailure::from_lifecycle(
                    error.as_ref(),
                    &provider,
                    &lifecycle.redactor,
                ))
            })?;
    }
    run_read_call(lifecycle, call, request.logging, &provider).await
}

async fn run_read_call(
    lifecycle: ReadLifecycle,
    call: ReadCall,
    logging: &mut LoggingState,
    provider: &str,
) -> Result<ProviderReply, Box<ProviderCallFailure>> {
    let failed = |error: Box<LifecycleFailure>| {
        Box::new(ProviderCallFailure::from_lifecycle(
            error.as_ref(),
            provider,
            &lifecycle.redactor,
        ))
    };
    let env = ServerProcessor::env(&lifecycle.redactor);
    let log = LifecycleLog {
        state: logging,
        env,
    };
    match call {
        ReadCall::Retrieve(retrieve_call) => {
            let reply = lifecycle
                .aget_responses(&retrieve_call, log)
                .await
                .map_err(failed)?;
            let body = ProviderBody::Response(Box::new(reply.response));
            Ok((body, reply.additional_headers))
        }
        ReadCall::InputItems(items_call) => {
            let items = lifecycle
                .alist_input_items(items_call, log)
                .await
                .map_err(failed)?;
            Ok((ProviderBody::InputItems(items), AdditionalHeaders::new()))
        }
    }
}

fn read_lifecycle(calls: &ProviderCalls, deployment: &ChatDeployment) -> ReadLifecycle {
    let config = OpenAiReadConfig::new(
        LiteLlmGlobals::default(),
        ReadEnvironment {
            api_key: deployment.api_key.clone(),
            base_url: None,
            api_base: None,
        },
        NoWorkloadIdentity,
    );
    ResponsesLifecycle {
        executor: HttpReadExecutor {
            config,
            source: calls.proxied(),
        },
        default_timeout: calls.default_timeout,
        facts: ResponsesModelFacts::default(),
        redactor: Redactor::clone(&calls.redactor),
    }
}

fn read_identity(request: &ProviderRequest<'_>, deployment: &ChatDeployment) -> ReadIdentity {
    let data = &request.data;
    ReadIdentity {
        response_id: text(data, "response_id").unwrap_or_default(),
        custom_llm_provider: Some(provider_label(deployment)),
        extra_headers: extra_headers(data),
        timeout: timeout(data),
        api_base: Some(deployment.api_base.clone()),
        api_key: None,
        ssl_verify: None,
        litellm_call_id: text(data, "litellm_call_id"),
        metadata: caller_metadata(data),
        litellm_metadata: request.litellm_metadata.clone(),
    }
}

fn input_items_call(
    request: &ProviderRequest<'_>,
    deployment: &ChatDeployment,
) -> ResponsesInputItemsCall {
    let data = &request.data;
    let limit = data.contains_key("limit").then_some(limit_value(data));
    let order = data.contains_key("order").then_some(order_value(data));
    ResponsesInputItemsCall {
        identity: read_identity(request, deployment),
        after: text(data, "after"),
        before: text(data, "before"),
        include: include_value(data),
        limit,
        order,
        alist_input_items: None,
    }
}

fn include_value(data: &JsonMap) -> Option<Vec<String>> {
    let Some(JsonValue::Array(items)) = data.get("include") else {
        return None;
    };
    Some(
        items
            .iter()
            .filter_map(|item| super::string_value(item).map(str::to_owned))
            .collect(),
    )
}

fn limit_value(data: &JsonMap) -> Option<i64> {
    let Some(JsonValue::Number(number)) = data.get("limit") else {
        return None;
    };
    number.as_i64()
}

fn order_value(data: &JsonMap) -> Option<InputItemsOrder> {
    let text = data.get("order").and_then(super::string_value)?;
    match text {
        "asc" => Some(InputItemsOrder::Asc),
        "desc" => Some(InputItemsOrder::Desc),
        _other => None,
    }
}

fn timeout(data: &JsonMap) -> Option<LifecycleTimeout> {
    match data.get("timeout") {
        Some(JsonValue::Number(seconds)) => Some(LifecycleTimeout::Seconds(seconds.clone())),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

fn prepare(
    request: &ProviderRequest<'_>,
    deployment: &ChatDeployment,
) -> Result<ReadCall, Box<ProviderCallFailure>> {
    let call = match request.operation {
        ProviderOperation::Get => ReadCall::Retrieve(ResponsesRetrieveCall {
            identity: read_identity(request, deployment),
            extra_query: None,
            extra_body: None,
            aget_responses: None,
        }),
        ProviderOperation::InputItems => {
            ReadCall::InputItems(input_items_call(request, deployment))
        }
        ProviderOperation::Delete | ProviderOperation::Cancel => {
            let failure = ProviderFailure::status(
                500,
                String::from("a write operation reached the read lifecycle"),
            );
            return Err(Box::new(ProviderCallFailure::api(failure, None)));
        }
    };
    Ok(call)
}
