use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use crate::api::request_destination::RequestData;
use crate::api::request_intake::input::IntakePrincipal;
use crate::api::request_intake::metadata_flow::write_slot;
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_principal_metadata::principal::UserKeyLogMetadata;

const TEAM_MAX_BUDGET_KEY: &str = "user_api_key_team_max_budget";
const TEAM_SPEND_KEY: &str = "user_api_key_team_spend";
const TEAM_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_team_model_max_budget";
const REQUEST_ROUTE_KEY: &str = "user_api_key_request_route";
const KEY_SPEND_KEY: &str = "user_api_key_spend";
const KEY_MAX_BUDGET_KEY: &str = "user_api_key_max_budget";
const KEY_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_model_max_budget";
const END_USER_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_end_user_model_max_budget";
const USER_SPEND_KEY: &str = "user_api_key_user_spend";
const USER_MAX_BUDGET_KEY: &str = "user_api_key_user_max_budget";
const USER_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_user_model_max_budget";

pub(super) fn write_budget_fields(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
) {
    let logged = UserKeyLogMetadata::from(&principal.facts);
    write_team_budget_fields(data, slot, principal, &logged);
    write_key_budget_fields(data, slot, principal, &logged);
    write_user_budget_fields(data, slot, principal, &logged);
}

fn write_team_budget_fields(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    logged: &UserKeyLogMetadata,
) {
    let facts = &principal.facts;
    write_slot(
        data,
        slot,
        TEAM_MAX_BUDGET_KEY,
        logged.team_max_budget.map_or(Json::Null, decimal_json),
    );
    write_slot(
        data,
        slot,
        TEAM_SPEND_KEY,
        logged.team_spend.map_or(Json::Null, decimal_json),
    );
    write_slot(
        data,
        slot,
        TEAM_MODEL_MAX_BUDGET_KEY,
        principal
            .team_model_max_budget
            .clone()
            .unwrap_or(Json::Null),
    );
    write_slot(
        data,
        slot,
        REQUEST_ROUTE_KEY,
        facts.request_route.clone().map_or(Json::Null, Json::Text),
    );
}

fn write_key_budget_fields(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    logged: &UserKeyLogMetadata,
) {
    write_slot(data, slot, KEY_SPEND_KEY, decimal_json(logged.key_spend));
    write_slot(
        data,
        slot,
        KEY_MAX_BUDGET_KEY,
        logged.key_max_budget.map_or(Json::Null, decimal_json),
    );
    write_slot(
        data,
        slot,
        KEY_MODEL_MAX_BUDGET_KEY,
        principal.model_max_budget.clone().unwrap_or(Json::Null),
    );
    write_slot(
        data,
        slot,
        END_USER_MODEL_MAX_BUDGET_KEY,
        principal
            .end_user_model_max_budget
            .clone()
            .unwrap_or(Json::Null),
    );
}

fn write_user_budget_fields(
    data: &mut RequestData,
    slot: MetadataField,
    principal: &IntakePrincipal,
    logged: &UserKeyLogMetadata,
) {
    write_slot(
        data,
        slot,
        USER_SPEND_KEY,
        logged.user_spend.map_or(Json::Null, decimal_json),
    );
    write_slot(
        data,
        slot,
        USER_MAX_BUDGET_KEY,
        logged.user_max_budget.map_or(Json::Null, decimal_json),
    );
    write_slot(
        data,
        slot,
        USER_MODEL_MAX_BUDGET_KEY,
        principal
            .user_model_max_budget
            .clone()
            .unwrap_or(Json::Null),
    );
}

// UserAPIKeyAuth declares spend and budgets as floats, and a float prints a whole amount as 10.0
fn decimal_json(value: Decimal) -> Json {
    let text = value.to_string();
    let parsed = serde_json::from_str::<Json>(&text);
    parsed.unwrap_or(Json::Text(text))
}
