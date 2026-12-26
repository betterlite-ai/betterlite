use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_core::api::file_routing_ids::ManagedResourceAccessChecker;
use betterlite_core::api::fine_tuning_create::CreateFineTuningJobCall;
use betterlite_core::api::fine_tuning_read::{
    FineTuningListCall, FineTuningReadParams, FineTuningRetrieveCall, ReadProvider,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server::api::fine_tuning_routes::ports::{TuningError, TuningJob, TuningPage};
use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use betterlite_server_management::pre_call::key::PreCallKey;
use betterlite_server_management::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use betterlite_server_passthrough::pass_through_logging::vertex_batch_logging::testing::logging_state;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::input::{ErrorSpec, SdkReply};
use super::setup::{default_job, default_page};

pub(crate) type Calls = Mutex<Vec<Value>>;

pub(super) fn record(calls: &Calls, entry: Value) {
    calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry);
}

pub(super) fn raised(spec: &ErrorSpec) -> TuningError {
    TuningError::Raised {
        class: "APIError",
        message: spec.message.clone(),
        status: Some(spec.status),
    }
}

pub(super) fn helper_failure(error: HelperError) -> TuningError {
    TuningError::Raised {
        class: "Internal",
        message: error.message,
        status: None,
    }
}

pub(super) fn misuse(kind: &str, operation: &str) -> TuningError {
    TuningError::Raised {
        class: "RuntimeError",
        message: format!("a {kind} reply answers no {operation} call"),
        status: None,
    }
}

pub(super) fn job_reply(
    reply: SdkReply,
    error: &ErrorSpec,
) -> Result<Option<TuningJob>, TuningError> {
    match reply {
        SdkReply::Job => Ok(Some(
            default_job("ft_a", "m1").map_err(|failure| helper_failure(*failure))?,
        )),
        SdkReply::None => Ok(None),
        SdkReply::Error => Err(raised(error)),
        SdkReply::Page => Err(misuse("page", "job")),
    }
}

pub(super) fn page_reply(
    reply: SdkReply,
    error: &ErrorSpec,
) -> Result<Option<TuningPage>, TuningError> {
    if matches!(reply, SdkReply::Error) {
        return Err(raised(error));
    }
    if matches!(reply, SdkReply::Job) {
        return Err(misuse("job", "list"));
    }
    if matches!(reply, SdkReply::None) {
        return Ok(None);
    }
    let page = default_page().map_err(|failure| helper_failure(*failure))?;
    Ok(Some(page))
}

pub(super) fn create_record(call: &CreateFineTuningJobCall) -> Value {
    let hyperparameters = if call.hyperparameters.is_empty() {
        Value::Null
    } else {
        serde_json::to_value(&call.hyperparameters).unwrap_or(Value::Null)
    };
    json!({
        "model": call.model,
        "training_file": call.training_file,
        "hyperparameters": hyperparameters,
        "suffix": call.suffix,
        "validation_file": call.validation_file,
        "integrations": call.integrations,
        "seed": call.seed,
        "custom_llm_provider": call.custom_llm_provider,
        "api_base": call.params.api_base,
        "api_key": call.params.api_key.as_ref().map(|key| key.expose_secret().to_owned()),
    })
}

// the provider and the read params both read calls carry beside their own fields
fn read_fields(provider: Option<&ReadProvider>, params: &FineTuningReadParams) -> JsonMap {
    let mut fields = JsonMap::new();
    let provider_value = provider.map_or(Value::Null, |name| Value::String(name.0.clone()));
    fields.insert(String::from("custom_llm_provider"), provider_value);
    fields.insert(String::from("api_base"), json!(params.api_base));
    fields.insert(
        String::from("api_key"),
        params
            .api_key
            .as_ref()
            .and_then(|key| serde_json::to_value(key).ok())
            .unwrap_or(Value::Null),
    );
    fields
}

pub(super) fn retrieve_record(call: &FineTuningRetrieveCall) -> Value {
    let mut fields = read_fields(call.provider.0.as_ref(), &call.params);
    fields.insert(String::from("job_id"), json!(call.fine_tuning_job_id));
    Value::Object(fields)
}

pub(super) fn list_record(call: &FineTuningListCall) -> Value {
    let mut fields = read_fields(call.provider.0.as_ref(), &call.params);
    fields.insert(String::from("after"), json!(call.after));
    fields.insert(String::from("limit"), json!(call.limit));
    Value::Object(fields)
}

#[derive(Clone)]
pub(crate) struct TestKey;

impl PreCallKey for TestKey {
    fn team_id(&self) -> Option<&str> {
        None
    }

    fn key_aliases(&self) -> Option<&JsonMap> {
        None
    }

    fn key_router_settings(&self) -> Option<&Value> {
        None
    }
}

pub(crate) struct PreCallFake {
    pub(crate) call_id: Option<String>,
}

#[async_trait]
impl PreCall<TestKey> for PreCallFake {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, TestKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        let mut data = input.data;
        if let Some(call_id) = &self.call_id {
            data.insert(
                String::from("litellm_call_id"),
                Value::String(call_id.clone()),
            );
        }
        let Some(logging) = logging_state() else {
            return Err(PreCallError {
                failure: PreCallFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
                    message: String::from("the shared logging fixture does not build"),
                    error_type: String::from("InternalServerError"),
                    param: None,
                    code: ExceptionCode::Status(500),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                }))),
                data,
            });
        };
        Ok(PreCallOutput { data, logging })
    }
}

pub(crate) struct Checker {
    pub(crate) allow: bool,
}

#[async_trait]
impl ManagedResourceAccessChecker for Checker {
    async fn can_call_unified_file_id(
        &self,
        _unified_file_id: &str,
        _principal: &Principal,
    ) -> bool {
        self.allow
    }

    async fn can_call_unified_object_id(
        &self,
        _unified_object_id: &str,
        _principal: &Principal,
    ) -> bool {
        self.allow
    }
}
