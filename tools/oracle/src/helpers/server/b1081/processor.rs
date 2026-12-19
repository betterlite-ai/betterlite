use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server::api::vector_file_routes::processing::{
    ProcessorSettings, VectorFileCall, VectorFileProcessing, VectorFileReply,
};
use betterlite_server_management::pre_call::failure::PreCallFailure;
use betterlite_server_management::pre_call::route_type::RouteType;
use serde_json::{Value, json};

use super::failure;
use super::input::Call;

#[derive(Clone)]
struct Recorded {
    data: JsonObject,
    route_type: RouteType,
    model: Option<String>,
    settings: ProcessorSettings,
}

pub(super) struct Processor {
    reply: Json,
    headers: HeaderMap,
    calls: Mutex<Vec<Recorded>>,
}

impl Processor {
    pub(super) fn new(call: &Call) -> Result<Self, Box<HelperError>> {
        let reply = match &call.reply {
            Some(value) => serde_json::from_value::<Json>(value.clone())
                .map_err(|error| failure(error.to_string()))?,
            None => Json::Object(JsonObject::new()),
        };
        let mut headers = HeaderMap::new();
        for (name, value) in &call.reply_headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| failure(error.to_string()))?;
            let header_value = HeaderValue::from_bytes(value.as_bytes())
                .map_err(|error| failure(error.to_string()))?;
            headers.insert(header_name, header_value);
        }
        Ok(Self {
            reply,
            headers,
            calls: Mutex::new(Vec::new()),
        })
    }
}

// what every processed call recorded, in the Python helper's four fields
pub(super) fn recorded_calls(processor: &Processor) -> Value {
    let entries: Vec<Value> = locked(&processor.calls)
        .iter()
        .map(recorded_value)
        .collect();
    Value::Array(entries)
}

fn recorded_value(call: &Recorded) -> Value {
    let data = serde_json::to_value(&call.data).unwrap_or(Value::Null);
    let route_type: &'static str = <&'static str>::from(call.route_type);
    json!({
        "data": data,
        "route_type": route_type,
        "model": call.model.clone(),
        "settings": settings_value(&call.settings),
    })
}

fn settings_value(settings: &ProcessorSettings) -> Value {
    json!({
        "user_model": settings.user_model.clone(),
        "user_temperature": settings.user_temperature,
        "user_request_timeout": settings.user_request_timeout,
        "user_max_tokens": settings.user_max_tokens,
        "user_api_base": settings.user_api_base.clone(),
        "version": settings.version.clone(),
    })
}

fn locked<Slot>(slot: &Mutex<Slot>) -> MutexGuard<'_, Slot> {
    match slot.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[async_trait]
impl VectorFileProcessing for Processor {
    async fn process(&self, call: VectorFileCall<'_>) -> Result<VectorFileReply, PreCallFailure> {
        locked(&self.calls).push(Recorded {
            data: call.data.clone(),
            route_type: call.route_type,
            model: call.model.map(str::to_owned),
            settings: call.settings.clone(),
        });
        Ok(VectorFileReply {
            headers: self.headers.clone(),
            body: self.reply.clone(),
        })
    }

    async fn handle_exception(
        &self,
        _failure: PreCallFailure,
        _data: &JsonObject,
        _key: &UserAPIKeyAuth,
    ) -> ProxyException {
        ProxyException::new(ProxyExceptionInit {
            message: String::from("no oracle case scripts a processor failure"),
            error_type: String::from("internal_server_error"),
            param: None,
            code: ExceptionCode::Status(500),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })
    }
}
