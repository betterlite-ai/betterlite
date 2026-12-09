use std::collections::BTreeMap;

use betterlite_core::api::realtime_contracts::decode::{
    RealtimeContract, RealtimeContractKind, RealtimeDecodeLimits, decode_realtime_contract,
};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;

use crate::api::request_intake::IntakeFailure;

use super::errors::Raised;
use super::hooks::JsonObject;

const DECODE_LIMIT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) const DECODE_LIMITS: RealtimeDecodeLimits = RealtimeDecodeLimits {
    max_bytes: DECODE_LIMIT_BYTES,
};

pub(crate) fn encode(data: &JsonObject) -> Result<Vec<u8>, Raised> {
    serde_json::to_vec(&Json::Object(data.clone())).map_err(|error| Raised::internal(&error))
}

pub(crate) fn decoded_request(
    bytes: &[u8],
    kind: RealtimeContractKind,
) -> Result<RealtimeContract, Raised> {
    decode_realtime_contract(bytes, kind, DECODE_LIMITS).map_err(|error| Raised::internal(&error))
}

// The model the router routes by, which every handler writes as text
pub(crate) fn routing_model(data: &JsonObject) -> Result<String, Raised> {
    match data.get("model") {
        Some(Json::Text(model)) if !model.is_empty() => Ok(model.clone()),
        Some(
            Json::Text(_)
            | Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::List(_)
            | Json::Object(_),
        )
        | None => Err(Raised::Other {
            message: String::from("the enriched realtime data names no model"),
            status: None,
        }),
    }
}

// B1103's refusal is a ProxyException in LiteLLM, so it keeps its status, type, param and message
pub(crate) fn intake_raised(failure: IntakeFailure) -> Raised {
    Raised::proxy(ProxyException::new(ProxyExceptionInit {
        message: failure.message,
        error_type: failure.error_type.to_owned(),
        param: failure.param,
        code: ExceptionCode::Status(i64::from(failure.status.as_u16())),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}
