use std::str::FromStr as _;

use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::spend_bodies::session::SpendTimestamp;
use betterlite_logging::spend_event::restore::CallbackArgs;
use betterlite_logging::spend_event::time::EventTime;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, NaiveDateTime, Utc};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde::Serialize;
use serde_json::Number;
use thiserror::Error;

use super::response::{CallbackResponse, classify};

const NAIVE_FORMAT: &str = "%Y-%m-%dT%H:%M:%S%.f";
const SPACED_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.f";

#[derive(Debug, Error)]
pub enum CallbackEventError {
    #[error("the callback payload could not be written as JSON")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the standard logging payload is not a JSON object")]
    PayloadShape,
    #[error("the {field} field must have the declared type")]
    FieldType { field: &'static str },
    #[error("the {field} timestamp is outside the representable range")]
    Time { field: &'static str },
}

#[derive(Clone)]
pub struct SuccessCall {
    pub kwargs: JsonObject,
    pub response: CallbackResponse,
    pub start_time: SpendTimestamp,
    pub end_time: SpendTimestamp,
}

// async_log_success_event's kwargs, rebuilt from the standard logging payload the handler kept
pub fn from_logger_event(event: &LoggerEvent) -> Result<SuccessCall, CallbackEventError> {
    let payload = &event.payload;
    let standard = standard_payload(payload)?;
    let params = litellm_params(event)?;
    let kwargs = success_kwargs(event, standard, params)?;
    Ok(SuccessCall {
        response: classify(&payload.call_type, payload.response.as_ref()),
        kwargs,
        start_time: seconds(payload.start_time, "startTime")?,
        end_time: seconds(payload.end_time, "endTime")?,
    })
}

fn standard_payload(payload: &StandardLoggingPayload) -> Result<Json, CallbackEventError> {
    let standard = encode(payload)?;
    let Json::Object(_) = &standard else {
        return Err(CallbackEventError::PayloadShape);
    };
    Ok(standard)
}

fn litellm_params(event: &LoggerEvent) -> Result<JsonObject, CallbackEventError> {
    let fields = metadata_fields(event)?;
    let mut params = JsonObject::new();
    params.insert(
        "metadata".to_owned(),
        Json::Object((*event.litellm_metadata).clone()),
    );
    params.insert("litellm_metadata".to_owned(), Json::Object(fields));
    add_payload_fields(&mut params, &event.payload);
    Ok(params)
}

fn metadata_fields(event: &LoggerEvent) -> Result<JsonObject, CallbackEventError> {
    let metadata = encode(&event.payload.metadata)?;
    let Json::Object(mut fields) = metadata else {
        return Err(CallbackEventError::FieldType { field: "metadata" });
    };
    // agent attribution lives only in the request's own metadata bucket, which the typed payload drops
    for key in [
        "agent_id",
        "billing_agent_id",
        "actor_agent_id",
        "target_agent_id",
    ] {
        if let Some(value) = event.litellm_metadata.get(key)
            && !matches!(value, Json::Null)
        {
            fields.insert(key.to_owned(), value.clone());
        }
    }
    Ok(fields)
}

fn add_payload_fields(params: &mut JsonObject, payload: &StandardLoggingPayload) {
    if !payload.api_base.is_empty() {
        params.insert("api_base".to_owned(), Json::Text(payload.api_base.clone()));
    }
    for (name, value) in [
        ("custom_llm_provider", payload.custom_llm_provider.as_ref()),
        ("litellm_call_id", payload.litellm_call_id.as_ref()),
        ("user_api_key_end_user_id", payload.end_user.as_ref()),
    ] {
        if let Some(text) = value {
            params.insert(name.to_owned(), Json::Text(text.clone()));
        }
    }
}

fn success_kwargs(
    event: &LoggerEvent,
    standard: Json,
    params: JsonObject,
) -> Result<JsonObject, CallbackEventError> {
    let payload = &event.payload;
    let mut kwargs = base_kwargs(payload)?;
    kwargs.insert("litellm_params".to_owned(), Json::Object(params));
    kwargs.insert("standard_logging_object".to_owned(), standard);
    kwargs.insert(
        "standard_callback_dynamic_params".to_owned(),
        (*event.dynamic_params).clone(),
    );
    add_optional_kwargs(&mut kwargs, event, payload);
    Ok(kwargs)
}

fn base_kwargs(payload: &StandardLoggingPayload) -> Result<JsonObject, CallbackEventError> {
    let mut kwargs = JsonObject::new();
    kwargs.insert(
        "call_type".to_owned(),
        Json::Text(payload.call_type.clone()),
    );
    kwargs.insert("model".to_owned(), Json::Text(payload.model.clone()));
    kwargs.insert(
        "litellm_trace_id".to_owned(),
        Json::Text(payload.trace_id.clone()),
    );
    kwargs.insert(
        "stream".to_owned(),
        payload.stream.map_or(Json::Null, Json::Bool),
    );
    kwargs.insert(
        "cache_hit".to_owned(),
        payload.cache_hit.map_or(Json::Null, Json::Bool),
    );
    kwargs.insert(
        "response_cost".to_owned(),
        Json::Number(cost_number(payload)?),
    );
    Ok(kwargs)
}

fn cost_number(payload: &StandardLoggingPayload) -> Result<Number, CallbackEventError> {
    Number::from_str(&payload.response_cost.to_string())
        .map_err(|source| CallbackEventError::Encode { source })
}

fn add_optional_kwargs(
    kwargs: &mut JsonObject,
    event: &LoggerEvent,
    payload: &StandardLoggingPayload,
) {
    if let Some(call_id) = &payload.litellm_call_id {
        kwargs.insert("litellm_call_id".to_owned(), Json::Text(call_id.clone()));
    }
    if let Some(provider) = &payload.custom_llm_provider {
        kwargs.insert(
            "custom_llm_provider".to_owned(),
            Json::Text(provider.clone()),
        );
    }
    if event.stream {
        kwargs.insert(
            "complete_streaming_response".to_owned(),
            payload.response.clone().unwrap_or(Json::Null),
        );
    }
}

// run_spend_event's decoded args, with the compact response the event carried
pub fn from_callback_args(args: &CallbackArgs) -> Result<SuccessCall, CallbackEventError> {
    let encoded = encode(&args.kwargs)?;
    let Json::Object(kwargs) = encoded else {
        return Err(CallbackEventError::PayloadShape);
    };
    let response = encode(&args.response_obj)?;
    Ok(SuccessCall {
        kwargs,
        response: match response {
            Json::Object(body) => CallbackResponse::Mapping(body),
            Json::Null => CallbackResponse::Absent,
            Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                CallbackResponse::Other
            }
        },
        start_time: event_time(&args.start_time, "start_time")?,
        end_time: event_time(&args.end_time, "end_time")?,
    })
}

fn encode<T>(value: &T) -> Result<Json, CallbackEventError>
where
    T: Serialize,
{
    let text =
        serde_json::to_string(value).map_err(|source| CallbackEventError::Encode { source })?;
    serde_json::from_str(&text).map_err(|source| CallbackEventError::Encode { source })
}

// the standard payload writes its times as epoch seconds with a fraction
fn seconds(value: Decimal, field: &'static str) -> Result<SpendTimestamp, CallbackEventError> {
    let whole = value
        .trunc()
        .to_i64()
        .ok_or(CallbackEventError::Time { field })?;
    let fraction = value
        .fract()
        .checked_mul(Decimal::from(1_000_000_000_i64))
        .ok_or(CallbackEventError::Time { field })?
        .trunc()
        .to_i64()
        .ok_or(CallbackEventError::Time { field })?;
    let nanos =
        u32::try_from(fraction).map_err(|_out_of_range| CallbackEventError::Time { field })?;
    let moment =
        DateTime::<Utc>::from_timestamp(whole, nanos).ok_or(CallbackEventError::Time { field })?;
    Ok(SpendTimestamp::Aware(moment.fixed_offset()))
}

fn event_time(
    value: &EventTime,
    field: &'static str,
) -> Result<SpendTimestamp, CallbackEventError> {
    let encoded =
        serde_json::to_string(value).map_err(|source| CallbackEventError::Encode { source })?;
    let text: String =
        serde_json::from_str(&encoded).map_err(|source| CallbackEventError::Encode { source })?;
    if let Ok(aware) = DateTime::parse_from_rfc3339(&text) {
        return Ok(SpendTimestamp::Aware(aware));
    }
    NaiveDateTime::parse_from_str(&text, NAIVE_FORMAT)
        .or_else(|_parse| NaiveDateTime::parse_from_str(&text, SPACED_FORMAT))
        .map(SpendTimestamp::Naive)
        .map_err(|_parse| CallbackEventError::Time { field })
}
