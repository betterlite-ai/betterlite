use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::{HttpBody as _, to_bytes};
use axum::extract::{MatchedPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::content_filter_records::BlockCodeExecGuardrailConfig;
use betterlite_config::sections::guardrail_identity::config_models::PresidioConfigModel;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_config::sections::guardrail_params::routes::{
    GuardrailInfoResponse, ListGuardrailsResponse,
};
use betterlite_config::sections::guardrail_translation::{
    BedrockGuardrailConfigModel, LakeraV2GuardrailConfigModel, LassoGuardrailConfigModel,
    NomaGuardrailConfigModel, PillarGuardrailConfigModel, ZscalerAIGuardConfigModel,
};
use betterlite_guardrails::tool_permission::config::ToolPermissionConfigModel;
use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, thiserror::Error)]
pub(super) enum DefaultsError {
    #[error("could not load guardrail provider defaults")]
    Model(#[from] serde_json::Error),
}

fn model_defaults<T>() -> Result<OpaqueParams, DefaultsError>
where
    T: DeserializeOwned + Serialize,
{
    let model: T = serde_json::from_str("{}")?;
    let fields = serde_json::to_value(model)?;
    serde_json::from_value(fields).map_err(DefaultsError::from)
}

// LitellmParams inherits every provider model, even when the configured provider is unrelated.
pub(super) fn provider_defaults() -> Result<OpaqueParams, DefaultsError> {
    let mut fields = BTreeMap::from([
        ("version".to_owned(), GuardrailValue::SignedInteger(2)),
        (
            "is_detector_server".to_owned(),
            GuardrailValue::Boolean(true),
        ),
        ("verify_ssl".to_owned(), GuardrailValue::Boolean(true)),
        (
            "block_on_violation".to_owned(),
            GuardrailValue::Boolean(true),
        ),
        ("ccr_retrieval".to_owned(), GuardrailValue::Boolean(true)),
    ]);
    for model in [
        model_defaults::<BlockCodeExecGuardrailConfig>()?,
        model_defaults::<ToolPermissionConfigModel>()?,
        model_defaults::<BedrockGuardrailConfigModel>()?,
        model_defaults::<PresidioConfigModel>()?,
        model_defaults::<LakeraV2GuardrailConfigModel>()?,
        model_defaults::<LassoGuardrailConfigModel>()?,
        model_defaults::<PillarGuardrailConfigModel>()?,
        model_defaults::<NomaGuardrailConfigModel>()?,
        model_defaults::<ZscalerAIGuardConfigModel>()?,
    ] {
        fields.extend(model.0);
    }
    fields.retain(|_key, value| !matches!(value, GuardrailValue::Null));
    Ok(OpaqueParams(fields))
}

pub(super) fn apply_defaults(entry: &mut GuardrailInfoResponse, defaults: &OpaqueParams) {
    // Database rows are dictionaries. Only live config records get model_dump(exclude_none=True).
    if entry.guardrail_definition_location == GuardrailDefinitionLocation::Db {
        return;
    }
    if let Some(params) = &mut entry.litellm_params {
        for (key, value) in &defaults.0 {
            params
                .extra
                .0
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
    }
}

pub(super) async fn live_params(
    State(models): State<Arc<Result<OpaqueParams, DefaultsError>>>,
    path: MatchedPath,
    response: Response,
) -> Response {
    if response.status() != StatusCode::OK {
        return response;
    }
    let list = match path.as_str() {
        "/v2/guardrails/list" => true,
        "/guardrails/{guardrail_id}" | "/guardrails/{guardrail_id}/info" => false,
        _ => return response,
    };
    let Ok(defaults) = models.as_ref() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // These handlers return buffered axum Json bodies with an exact size.
    let Some(limit) = response
        .body()
        .size_hint()
        .exact()
        .and_then(|length| usize::try_from(length).ok())
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(bytes) = to_bytes(response.into_body(), limit).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    project(&bytes, list, defaults)
}

fn project(bytes: &[u8], list: bool, defaults: &OpaqueParams) -> Response {
    if list {
        let Ok(mut body) = serde_json::from_slice::<ListGuardrailsResponse>(bytes) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        for entry in &mut body.guardrails {
            apply_defaults(entry, defaults);
        }
        Json(body).into_response()
    } else {
        let Ok(mut entry) = serde_json::from_slice::<GuardrailInfoResponse>(bytes) else {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        };
        apply_defaults(&mut entry, defaults);
        Json(entry).into_response()
    }
}
