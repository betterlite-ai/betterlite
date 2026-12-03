use betterlite_config::sections::settings::JsonValue;
use betterlite_context::resource_config_selection::responses::ResponsesModelFacts;
use betterlite_core::api::responses_lifecycle_call::executor::HttpReadExecutor;
use betterlite_core::api::responses_lifecycle_call::input::{
    LifecycleTimeout, ReadIdentity, ResponsesInputItemsCall, ResponsesRetrieveCall,
};
use betterlite_core::api::responses_lifecycle_call::service::{LifecycleLog, ResponsesLifecycle};
use betterlite_core::api::responses_read_http::config::{
    NoWorkloadIdentity, OpenAiReadConfig, ReadEnvironment,
};
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::response_resources::request::InputItemsOrder;
use betterlite_redact::secret::Redactor;

use super::{
    ProviderBody, ProviderFailure, ProviderOperation, ProviderOutcome, ProviderRequest,
    ProxiedSource, ServerProcessor, answered, extra_headers, new_redactor, provider_label, text,
};

type ReadLifecycle =
    ResponsesLifecycle<HttpReadExecutor<OpenAiReadConfig<NoWorkloadIdentity>, ProxiedSource>>;

enum ReadCall {
    Retrieve(ResponsesRetrieveCall),
    InputItems(ResponsesInputItemsCall),
}

pub(super) async fn read(
    processor: &ServerProcessor,
    request: ProviderRequest,
    deployment: &ChatDeployment,
) -> Result<ProviderOutcome, Box<ProviderFailure>> {
    let call = match request.operation {
        ProviderOperation::Get => ReadCall::Retrieve(ResponsesRetrieveCall {
            identity: read_identity(&request.data, deployment),
            extra_query: None,
            extra_body: None,
            aget_responses: None,
        }),
        ProviderOperation::InputItems => {
            ReadCall::InputItems(input_items_call(&request.data, deployment))
        }
        ProviderOperation::Delete | ProviderOperation::Cancel => {
            return Err(Box::new(ProviderFailure::status(
                500,
                String::from("a write operation reached the read lifecycle"),
            )));
        }
    };
    let lifecycle = read_lifecycle(processor, deployment, new_redactor()?);
    run_read_call(lifecycle, call, request.logging, deployment).await
}

async fn run_read_call(
    lifecycle: ReadLifecycle,
    call: ReadCall,
    mut logging: LoggingState,
    deployment: &ChatDeployment,
) -> Result<ProviderOutcome, Box<ProviderFailure>> {
    let env = ServerProcessor::env(&lifecycle.redactor);
    let log = LifecycleLog {
        state: &mut logging,
        env,
    };
    match call {
        ReadCall::Retrieve(retrieve_call) => {
            let reply = lifecycle
                .aget_responses(&retrieve_call, log)
                .await
                .map_err(|error| Box::new(ProviderFailure::from_lifecycle(error.as_ref())))?;
            Ok(answered(
                deployment,
                ProviderBody::Response(Box::new(reply.response)),
            ))
        }
        ReadCall::InputItems(items_call) => {
            let items = lifecycle
                .alist_input_items(items_call, log)
                .await
                .map_err(|error| Box::new(ProviderFailure::from_lifecycle(error.as_ref())))?;
            Ok(answered(deployment, ProviderBody::InputItems(items)))
        }
    }
}

fn read_lifecycle(
    processor: &ServerProcessor,
    deployment: &ChatDeployment,
    redactor: Redactor,
) -> ReadLifecycle {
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
            source: processor.proxied(),
        },
        default_timeout: processor.default_timeout,
        facts: ResponsesModelFacts::default(),
        redactor,
    }
}

fn read_identity(data: &JsonMap, deployment: &ChatDeployment) -> ReadIdentity {
    ReadIdentity {
        response_id: text(data, "response_id").unwrap_or_default(),
        custom_llm_provider: Some(provider_label(deployment)),
        extra_headers: extra_headers(data),
        timeout: timeout(data),
        api_base: Some(deployment.api_base.clone()),
        api_key: None,
        ssl_verify: None,
        litellm_call_id: text(data, "litellm_call_id"),
        metadata: None,
        litellm_metadata: None,
    }
}

fn input_items_call(data: &JsonMap, deployment: &ChatDeployment) -> ResponsesInputItemsCall {
    let limit = data.contains_key("limit").then_some(limit_value(data));
    let order = data.contains_key("order").then_some(order_value(data));
    ResponsesInputItemsCall {
        identity: read_identity(data, deployment),
        after: text(data, "after"),
        before: text(data, "before"),
        include: include_value(data),
        limit,
        order,
        alist_input_items: None,
    }
}

fn include_value(data: &JsonMap) -> Option<Vec<String>> {
    match data.get("include") {
        Some(JsonValue::Array(items)) => Some(
            items
                .iter()
                .filter_map(|item| match item {
                    JsonValue::String(text) => Some(text.clone()),
                    JsonValue::Null
                    | JsonValue::Bool(_)
                    | JsonValue::Number(_)
                    | JsonValue::Array(_)
                    | JsonValue::Object(_) => None,
                })
                .collect(),
        ),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

fn limit_value(data: &JsonMap) -> Option<i64> {
    match data.get("limit") {
        Some(JsonValue::Number(number)) => number.as_i64(),
        Some(JsonValue::Null)
        | Some(
            JsonValue::String(_) | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_),
        )
        | None => None,
    }
}

fn order_value(data: &JsonMap) -> Option<InputItemsOrder> {
    match data.get("order") {
        Some(JsonValue::String(text)) => match text.as_str() {
            "asc" => Some(InputItemsOrder::Asc),
            "desc" => Some(InputItemsOrder::Desc),
            _other => None,
        },
        Some(JsonValue::Null)
        | Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        )
        | None => None,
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
