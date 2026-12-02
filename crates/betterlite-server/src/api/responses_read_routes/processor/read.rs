use betterlite_config::sections::settings::JsonValue;
use betterlite_context::resource_config_selection::responses::ResponsesModelFacts;
use betterlite_core::api::responses_lifecycle_call::error::LifecycleFailure;
use betterlite_core::api::responses_lifecycle_call::executor::HttpReadExecutor;
use betterlite_core::api::responses_lifecycle_call::input::{
    ReadIdentity, ResponsesInputItemsCall, ResponsesRetrieveCall,
};
use betterlite_core::api::responses_lifecycle_call::service::{LifecycleLog, ResponsesLifecycle};
use betterlite_core::api::responses_read_http::config::{
    NoWorkloadIdentity, OpenAiReadConfig, ReadEnvironment,
};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::response_resources::request::InputItemsOrder;
use betterlite_redact::secret::Redactor;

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
    pub(super) async fn read_retrieve(
        &self,
        request: ProviderRequest,
        deployment: &ChatDeployment,
    ) -> Result<ProviderOutcome, Box<ProviderFailure>> {
        let call = retrieve_call(&request.data, deployment);
        let lifecycle = self.read_lifecycle(deployment, new_redactor()?);
        let env = Self::env(&lifecycle.redactor);
        let mut logging = request.logging;
        let log = LifecycleLog {
            state: &mut logging,
            env,
        };
        let reply = lifecycle
            .aget_responses(&call, log)
            .await
            .map_err(|error| Box::new(ProviderFailure::from_lifecycle(error.as_ref())))?;
        Ok(answered(
            deployment,
            ProviderBody::Response(Box::new(reply.response)),
        ))
    }

    pub(super) async fn read_input_items(
        &self,
        request: ProviderRequest,
        deployment: &ChatDeployment,
    ) -> Result<ProviderOutcome, Box<ProviderFailure>> {
        let call = input_items_call(&request.data, deployment);
        let lifecycle = self.read_lifecycle(deployment, new_redactor()?);
        let env = Self::env(&lifecycle.redactor);
        let mut logging = request.logging;
        let log = LifecycleLog {
            state: &mut logging,
            env,
        };
        let items = lifecycle
            .alist_input_items(call, log)
            .await
            .map_err(|error| Box::new(ProviderFailure::from_lifecycle(error.as_ref())))?;
        Ok(answered(deployment, ProviderBody::InputItems(items)))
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

fn retrieve_call(data: &JsonMap, deployment: &ChatDeployment) -> ResponsesRetrieveCall {
    ResponsesRetrieveCall {
        identity: read_identity(data, deployment),
        extra_query: None,
        extra_body: None,
        aget_responses: None,
    }
}

fn input_items_call(data: &JsonMap, deployment: &ChatDeployment) -> ResponsesInputItemsCall {
    ResponsesInputItemsCall {
        identity: read_identity(data, deployment),
        after: text(data, "after"),
        before: text(data, "before"),
        include: include_field(data),
        limit: limit_field(data),
        order: order_field(data),
        alist_input_items: None,
    }
}

fn read_identity(data: &JsonMap, deployment: &ChatDeployment) -> ReadIdentity {
    ReadIdentity {
        response_id: text(data, "response_id").unwrap_or_default(),
        custom_llm_provider: Some(provider_label(deployment)),
        extra_headers: None,
        timeout: None,
        api_base: Some(deployment.api_base.clone()),
        api_key: None,
        ssl_verify: None,
        litellm_call_id: text(data, "litellm_call_id"),
        metadata: None,
        litellm_metadata: None,
    }
}

fn include_field(data: &JsonMap) -> Option<Vec<String>> {
    let Some(JsonValue::Array(items)) = data.get("include") else {
        return None;
    };
    Some(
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
    )
}

fn limit_field(data: &JsonMap) -> Option<Option<i64>> {
    match data.get("limit") {
        None => None,
        Some(JsonValue::Null) => Some(None),
        Some(JsonValue::Number(number)) => Some(number.as_i64()),
        Some(
            JsonValue::String(_) | JsonValue::Bool(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => Some(None),
    }
}

fn order_field(data: &JsonMap) -> Option<Option<InputItemsOrder>> {
    match data.get("order") {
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
    }
}
