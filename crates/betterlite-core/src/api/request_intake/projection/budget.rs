pub(super) use crate::api::request_intake::metadata_flow::write_slot;
pub(super) use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

pub(super) use crate::api::request_principal_metadata::principal::UserKeyLogMetadata;

pub(super) const TEAM_MAX_BUDGET_KEY: &str = "user_api_key_team_max_budget";
pub(super) const TEAM_SPEND_KEY: &str = "user_api_key_team_spend";
pub(super) const TEAM_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_team_model_max_budget";
pub(super) const REQUEST_ROUTE_KEY: &str = "user_api_key_request_route";
pub(super) const KEY_SPEND_KEY: &str = "user_api_key_spend";
pub(super) const KEY_MAX_BUDGET_KEY: &str = "user_api_key_max_budget";
pub(super) const KEY_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_model_max_budget";
pub(super) const END_USER_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_end_user_model_max_budget";
pub(super) const USER_SPEND_KEY: &str = "user_api_key_user_spend";
pub(super) const USER_MAX_BUDGET_KEY: &str = "user_api_key_user_max_budget";
pub(super) const USER_MODEL_MAX_BUDGET_KEY: &str = "user_api_key_user_model_max_budget";

macro_rules! project_budget_fields {
    ($budget:ident, $data:ident, $slot:ident, $principal:ident) => {
        let logged = $budget::UserKeyLogMetadata::from(&$principal.facts);
        let fields = [
            (
                $budget::TEAM_MAX_BUDGET_KEY,
                logged
                    .team_max_budget
                    .map_or($budget::Json::Null, $budget::decimal_json),
            ),
            (
                $budget::TEAM_SPEND_KEY,
                logged
                    .team_spend
                    .map_or($budget::Json::Null, $budget::decimal_json),
            ),
            (
                $budget::TEAM_MODEL_MAX_BUDGET_KEY,
                $principal
                    .team_model_max_budget
                    .clone()
                    .unwrap_or($budget::Json::Null),
            ),
            (
                $budget::REQUEST_ROUTE_KEY,
                $principal
                    .facts
                    .request_route
                    .clone()
                    .map_or($budget::Json::Null, $budget::Json::Text),
            ),
            (
                $budget::KEY_SPEND_KEY,
                $budget::decimal_json(logged.key_spend),
            ),
            (
                $budget::KEY_MAX_BUDGET_KEY,
                logged
                    .key_max_budget
                    .map_or($budget::Json::Null, $budget::decimal_json),
            ),
            (
                $budget::KEY_MODEL_MAX_BUDGET_KEY,
                $principal
                    .model_max_budget
                    .clone()
                    .unwrap_or($budget::Json::Null),
            ),
            (
                $budget::END_USER_MODEL_MAX_BUDGET_KEY,
                $principal
                    .end_user_model_max_budget
                    .clone()
                    .unwrap_or($budget::Json::Null),
            ),
            (
                $budget::USER_SPEND_KEY,
                logged
                    .user_spend
                    .map_or($budget::Json::Null, $budget::decimal_json),
            ),
            (
                $budget::USER_MAX_BUDGET_KEY,
                logged
                    .user_max_budget
                    .map_or($budget::Json::Null, $budget::decimal_json),
            ),
            (
                $budget::USER_MODEL_MAX_BUDGET_KEY,
                $principal
                    .user_model_max_budget
                    .clone()
                    .unwrap_or($budget::Json::Null),
            ),
        ];
        for (name, value) in fields {
            $budget::write_slot($data, $slot, name, value);
        }
    };
}

pub(super) use project_budget_fields;

// UserAPIKeyAuth declares spend and budgets as floats, and a float prints a whole amount as 10.0
pub(super) fn decimal_json(value: Decimal) -> Json {
    let text = value.to_string();
    let parsed = serde_json::from_str::<Json>(&text);
    parsed.unwrap_or(Json::Text(text))
}
