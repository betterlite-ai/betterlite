use betterlite_config::sections::settings::JsonValue;
use betterlite_context::resource_config_selection::responses::ResponsesModelFacts;
use betterlite_core::api::responses_lifecycle_call::error::LifecycleFailure;
use betterlite_core::api::responses_lifecycle_call::executor::HttpReadExecutor;
use betterlite_core::api::responses_lifecycle_call::input::{
    LifecycleTimeout, ReadIdentity, ResponsesInputItemsCall, ResponsesRetrieveCall,
};
use betterlite_core::api::responses_lifecycle_call::service::{LifecycleLog, ResponsesLifecycle};
use betterlite_core::api::responses_read_http::config::{
    NoWorkloadIdentity, OpenAiReadConfig, ReadEnvironment,
};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::response_resources::request::InputItemsOrder;
use betterlite_redact::secret::Redactor;
use std::collections::BTreeMap;

use super::{
    ProviderBody, ProviderFailure, ProviderOutcome, ProviderRequest, ProxiedSource,
    ServerProcessor, answered, new_redactor, provider_label, text,
};

type ReadLifecycle =
    ResponsesLifecycle<HttpReadExecutor<OpenAiReadConfig<NoWorkloadIdentity>, ProxiedSource>>;

impl ProviderFailure {
    pub(super) fn from_lifecycle(failure: &LifecycleFailure) -> Self {
        Self {
            message: failure.message.clone(),
            status: failure.status,
            error_type: failure.kind.clone(),
            param: failure.param.clone(),
            code: failure.code.clone(),
        }
    }
}

impl ServerProcessor {
    pub(super) async fn read(
        &self,
        request: ProviderRequest,
        deployment: &ChatDeployment,
    ) -> Result<ProviderOutcome, Box<ProviderFailure>> {
        let call = match request.operation {
            super::ProviderOperation::Get => ReadCall::Retrieve(ResponsesRetrieveCall {
                identity: read_identity(&request.data, deployment),
                extra_query: None,
                extra_body: None,
                aget_responses: None,
            }),
            super::ProviderOperation::InputItems => {
                let fields = input_items_fields(&request.data);
                ReadCall::InputItems(ResponsesInputItemsCall {
                    identity: read_identity(&request.data, deployment),
                    after: text(&request.data, "after"),
                    before: text(&request.data, "before"),
                    include: fields.include,
                    limit: fields.limit,
                    order: fields.order,
                    alist_input_items: None,
                })
            }
            super::ProviderOperation::Delete | super::ProviderOperation::Cancel => {
                return Err(Box::new(ProviderFailure::status(
                    500,
                    String::from("a write operation reached the read lifecycle"),
                )));
            }
        };
        let lifecycle = self.read_lifecycle(deployment, new_redactor()?);
        let env = Self::env(&lifecycle.redactor);
        let mut logging = request.logging;
        let log = LifecycleLog {
            state: &mut logging,
            env,
        };
        match call {
            ReadCall::Retrieve(call) => {
                let reply = lifecycle
                    .aget_responses(&call, log)
                    .await
                    .map_err(|error| Box::new(ProviderFailure::from_lifecycle(error.as_ref())))?;
                Ok(answered(
                    deployment,
                    ProviderBody::Response(Box::new(reply.response)),
                ))
            }
            ReadCall::InputItems(call) => {
                let items = lifecycle
                    .alist_input_items(call, log)
                    .await
                    .map_err(|error| Box::new(ProviderFailure::from_lifecycle(error.as_ref())))?;
                Ok(answered(deployment, ProviderBody::InputItems(items)))
            }
        }
    }

    fn read_lifecycle(&self, deployment: &ChatDeployment, redactor: Redactor) -> ReadLifecycle {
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
                source: self.proxied(),
            },
            default_timeout: self.default_timeout,
            facts: ResponsesModelFacts::default(),
            redactor,
        }
    }
}

enum ReadCall {
    Retrieve(ResponsesRetrieveCall),
    InputItems(ResponsesInputItemsCall),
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

fn extra_headers(data: &JsonMap) -> Option<BTreeMap<String, String>> {
    let Some(Json::Object(headers)) = data.get("extra_headers") else {
        return None;
    };
    Some(
        headers
            .iter()
            .filter_map(|(name, value)| match value {
                Json::Text(text) => Some((name.clone(), text.clone())),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
    )
}

fn timeout(data: &JsonMap) -> Option<LifecycleTimeout> {
    match data.get("timeout") {
        Some(Json::Number(seconds)) => Some(LifecycleTimeout::Seconds(seconds.clone())),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

struct InputItemsFields {
    include: Option<Vec<String>>,
    limit: Option<Option<i64>>,
    order: Option<Option<InputItemsOrder>>,
}

fn input_items_fields(data: &JsonMap) -> InputItemsFields {
    let include = match data.get("include") {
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
    };
    let limit = match data.get("limit") {
        None => None,
        Some(JsonValue::Null) => Some(None),
        Some(JsonValue::Number(number)) => Some(number.as_i64()),
        Some(
            JsonValue::String(_) | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Some(None),
    };
    let order = match data.get("order") {
        None => None,
        Some(JsonValue::Null) => Some(None),
        Some(JsonValue::String(text)) => Some(match text.as_str() {
            "asc" => Some(InputItemsOrder::Asc),
            "desc" => Some(InputItemsOrder::Desc),
            _other => None,
        }),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Some(None),
    };
    InputItemsFields {
        include,
        limit,
        order,
    }
}
