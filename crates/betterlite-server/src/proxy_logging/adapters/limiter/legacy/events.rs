use std::collections::BTreeMap;

use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_principal_metadata::principal::logged_api_key;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::event::SuccessCall;
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::legacy_completion_accounting::response_tokens::{
    CompletionResponse, ResponseUsage,
};
use betterlite_rate_limit::legacy_completion_accounting::success_event::{
    SuccessMetadata, UserApiKeyField,
};
use betterlite_router::model_recognition::kwargs::{CallbackKwargs, model_group_from_kwargs};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::Number;

use crate::pass_through_logging::provider_dispatch::shaping::body::object_from_map;
use crate::spend::log_payload::metadata::row_json;

#[must_use]
pub(super) fn whole_i64(number: &Number) -> Option<i64> {
    if let Some(value) = number.as_i64() {
        return Some(value);
    }
    if let Some(value) = number.as_u64() {
        return i64::try_from(value).ok();
    }
    let float = number.as_f64()?;
    let decimal = Decimal::from_f64_retain(float)?;
    if decimal.fract().is_zero() {
        decimal.to_i64()
    } else {
        None
    }
}

#[must_use]
pub(super) fn principal_facts(auth: &UserAPIKeyAuth) -> PrincipalFacts {
    let account = account_limits(auth);
    let record = SessionRecord::from_auth(auth);
    PrincipalFacts {
        api_key_hash: account.hashed_api_key.map(str::to_owned),
        is_session_token: record.is_session_token,
        key_alias: record.key_alias,
        spend: Decimal::ZERO,
        max_budget: record.max_budget,
        user_spend: None,
        user_max_budget: None,
        team_spend: None,
        team_max_budget: None,
        end_user_max_budget: None,
        budget_reset_at: None,
        team_id: account.team_id.map(str::to_owned),
        team_alias: record.team_alias,
        project_id: account.project_id.map(str::to_owned),
        project_alias: None,
        org_id: account.org_id.map(str::to_owned),
        organization_alias: None,
        user_id: record.user_id,
        user_email: None,
        end_user_id: None,
        request_route: None,
        agent_id: None,
        invoked_agent_id: None,
        managed_agent_context: None,
        budget_reservation: None,
        matched_model_access_groups: Vec::new(),
        metadata: IndexMap::new(),
        team_metadata: None,
        project_metadata: None,
        organization_metadata: None,
    }
}

#[must_use]
pub(super) fn success_metadata(metadata: &IndexMap<String, Json>) -> SuccessMetadata {
    let global_cap = optional_count(metadata.get("global_max_parallel_requests"));
    let key_field = user_api_key_field(metadata.get("user_api_key"));
    let user_id = text_field(metadata.get("user_api_key_user_id"));
    let team_id = text_field(metadata.get("user_api_key_team_id"));
    let model_budget = metadata_map(metadata.get("user_api_key_model_max_budget"));
    let key_metadata = metadata_map(metadata.get("user_api_key_metadata")).unwrap_or_default();
    let team_metadata = metadata_map(metadata.get("user_api_key_team_metadata"));
    SuccessMetadata {
        global_max_parallel_requests: global_cap,
        user_api_key: key_field,
        user_api_key_user_id: user_id,
        user_api_key_team_id: team_id,
        user_api_key_model_max_budget: model_budget,
        user_api_key_metadata: key_metadata,
        user_api_key_team_metadata: team_metadata,
    }
}

#[must_use]
pub(super) fn failure_metadata(metadata: &IndexMap<String, Json>) -> (Option<&str>, Option<i64>) {
    let user_api_key = match metadata.get("user_api_key") {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    (
        user_api_key,
        optional_count(metadata.get("global_max_parallel_requests")),
    )
}

#[must_use]
pub(super) fn request_failure_metadata(data: &JsonMap) -> (Option<String>, Option<i64>) {
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        return (None, None);
    };
    let user_api_key = match metadata.get("user_api_key") {
        Some(JsonValue::String(key)) => Some(key.clone()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    };
    let global_cap = match metadata.get("global_max_parallel_requests") {
        Some(JsonValue::Number(number)) => whole_i64(number),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::String(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    };
    (user_api_key, global_cap)
}

#[must_use]
pub(super) fn authenticated_user_key(auth: &UserAPIKeyAuth) -> Option<String> {
    let facts = principal_facts(auth);
    logged_api_key(&facts).map(str::to_owned)
}

#[must_use]
pub(super) fn model_group(call: &SuccessCall) -> Option<String> {
    let encoded = serde_json::to_value(&call.call_details).ok()?;
    let kwargs: CallbackKwargs = serde_json::from_value(encoded).ok()?;
    model_group_from_kwargs(&kwargs).map(str::to_owned)
}

#[must_use]
pub(super) fn completion_response(response: &Json) -> CompletionResponse {
    let Json::Object(fields) = response else {
        return CompletionResponse::Other;
    };
    let Some(Json::Text(kind)) = fields.get("object") else {
        return CompletionResponse::Other;
    };
    let usage = response_usage(fields);
    match kind.as_str() {
        "chat.completion" => CompletionResponse::Chat(usage),
        "text_completion" => CompletionResponse::TextCompletion(usage),
        "list" => CompletionResponse::Embedding(usage),
        _ => CompletionResponse::Other,
    }
}

#[must_use]
pub(super) fn hidden_headers(response: &JsonValue) -> Option<AdditionalHeaders> {
    let JsonValue::Object(fields) = response else {
        return None;
    };
    let Some(JsonValue::Object(hidden)) = fields.get("_hidden_params") else {
        return None;
    };
    match hidden.get("additional_headers") {
        Some(JsonValue::Object(existing)) => Some(object_from_map(existing).unwrap_or_default()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => Some(AdditionalHeaders::new()),
    }
}

fn response_usage(fields: &IndexMap<String, Json>) -> Option<ResponseUsage> {
    let Some(Json::Object(usage)) = fields.get("usage") else {
        return None;
    };
    match usage.get("total_tokens") {
        Some(Json::Number(number)) => {
            whole_i64(number).map(|total_tokens| ResponseUsage { total_tokens })
        }
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn optional_count(value: Option<&Json>) -> Option<i64> {
    match value {
        Some(Json::Number(number)) => whole_i64(number),
        Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn user_api_key_field(value: Option<&Json>) -> UserApiKeyField {
    match value {
        Some(Json::Null) => UserApiKeyField::Null,
        Some(Json::Text(key)) => UserApiKeyField::Key(key.clone()),
        None | Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            UserApiKeyField::Missing
        }
    }
}

#[must_use]
pub(super) fn text_field(value: Option<&Json>) -> Option<String> {
    match value {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn metadata_map(value: Option<&Json>) -> Option<BTreeMap<String, JsonData>> {
    let Some(Json::Object(fields)) = value else {
        return None;
    };
    Some(
        fields
            .iter()
            .map(|(name, item)| (name.clone(), row_json(item.clone())))
            .collect(),
    )
}
