use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use rust_decimal::Decimal;

// a stored user row a test seeds before add_new_member reads or upserts it
#[must_use]
pub fn stored_user(
    user_id: &str,
    user_email: Option<&str>,
    teams: Vec<String>,
) -> LiteLLMUserTable {
    let mut row = blank_user(user_id);
    row.user_email = user_email.map(str::to_owned);
    row.teams = teams;
    row
}

// the row Prisma's insert leaves behind: the create map's columns plus every table default
pub(super) fn row_from(create: &BTreeMap<String, JsonData>, user_id: &str) -> LiteLLMUserTable {
    let mut row = blank_user(user_id);
    row.teams = words(create.get("teams"));
    row.user_role = text(create.get("user_role"));
    row.max_budget = amount(create.get("max_budget"));
    row.user_email = text(create.get("user_email"));
    row.models = words(create.get("models"))
        .into_iter()
        .map(JsonData::String)
        .collect();
    row.budget_duration = text(create.get("budget_duration"));
    row
}

fn blank_user(user_id: &str) -> LiteLLMUserTable {
    LiteLLMUserTable {
        user_id: user_id.to_owned(),
        user_alias: None,
        team_id: None,
        sso_user_id: None,
        organization_id: None,
        object_permission_id: None,
        password: None,
        password_reset_required: None,
        last_breach_check_at: None,
        teams: Vec::new(),
        user_role: None,
        max_budget: None,
        spend: Decimal::ZERO,
        user_email: None,
        models: Vec::new(),
        metadata: None,
        max_parallel_requests: None,
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        budget_reset_at: None,
        allowed_cache_controls: Vec::new(),
        policies: Vec::new(),
        model_spend: OptionalPayload::default(),
        model_max_budget: OptionalPayload::default(),
        created_at: None,
        updated_at: None,
        organization_memberships: None,
        object_permission: None,
    }
}

pub(super) fn text(value: Option<&JsonData>) -> Option<String> {
    match value {
        Some(JsonData::String(text)) => Some(text.clone()),
        None
        | Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        ) => None,
    }
}

fn words(value: Option<&JsonData>) -> Vec<String> {
    let Some(JsonData::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            JsonData::String(text) => Some(text.clone()),
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_) => None,
        })
        .collect()
}

fn amount(value: Option<&JsonData>) -> Option<Decimal> {
    let JsonData::Number(number) = value? else {
        return None;
    };
    number.to_string().parse::<Decimal>().ok()
}
