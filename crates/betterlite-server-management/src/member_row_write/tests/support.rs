use std::collections::BTreeMap;

use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::member_row_write::fixtures::budgets::{BudgetCall, FakeBudget};
use crate::member_row_write::fixtures::fakes::Call;
use crate::member_row_write::request::{MemberRowWriteRequest, NewMember};

pub(super) const COUNT_USERS: &str =
    r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_id" = $1"#;
pub(super) const COUNT_BY_EMAIL: &str =
    r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE "user_email" = $1"#;
pub(super) const COUNT_MEMBERSHIPS: &str =
    r#"SELECT count(*) FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1"#;
pub(super) const SELECT_MEMBERSHIP_BUDGET: &str =
    r#"SELECT "budget_id" FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1 AND "team_id" = $2"#;
pub(super) const SELECT_MEMBERSHIP_SPEND: &str =
    r#"SELECT "spend" FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1 AND "team_id" = $2"#;
pub(super) const SELECT_MEMBERSHIP_TOTAL_SPEND: &str =
    r#"SELECT "total_spend" FROM "LiteLLM_TeamMembership" WHERE "user_id" = $1 AND "team_id" = $2"#;
pub(super) const SELECT_PRIMARY_KEY_COLUMNS: &str = r#"SELECT k.column_name::text FROM information_schema.key_column_usage k JOIN information_schema.table_constraints c ON c.constraint_name = k.constraint_name AND c.table_schema = k.table_schema AND c.table_name = k.table_name WHERE c.table_name = 'LiteLLM_TeamMembership' AND c.constraint_type = 'PRIMARY KEY' ORDER BY k.ordinal_position"#;

pub(super) fn money(text: &str) -> Decimal {
    text.parse::<Decimal>().expect("the test amount")
}

pub(super) fn settings(max_budget: Option<&str>, duration: Option<&str>) -> Settings {
    Settings {
        max_internal_user_budget: max_budget.map(money),
        internal_user_budget_duration: duration.map(str::to_owned),
    }
}

pub(super) fn params(entries: Vec<(&str, JsonData)>) -> DefaultUserParams {
    let mut values = IndexMap::new();
    for (key, value) in entries {
        values.insert(key.to_owned(), value);
    }
    DefaultUserParams { values }
}

pub(super) fn member<'request>(
    user_id: Option<&'request str>,
    user_email: Option<&'request str>,
) -> NewMember<'request> {
    NewMember {
        user_id,
        user_email,
    }
}

pub(super) fn request<'request>(
    new_member: NewMember<'request>,
    team_id: &'request str,
) -> MemberRowWriteRequest<'request> {
    MemberRowWriteRequest {
        team_id,
        new_member,
        max_budget_in_team: None,
        allowed_models: None,
        budget_duration: None,
        default_team_budget_id: None,
        auth_user_id: None,
        proxy_admin_name: "admin",
    }
}

pub(super) fn written_user(calls: &[Call]) -> BTreeMap<String, JsonData> {
    let Some(Call::UpsertUser(create) | Call::CreateUser(create)) = calls
        .iter()
        .find(|call| matches!(call, Call::UpsertUser(_) | Call::CreateUser(_)))
    else {
        panic!("the user row is written");
    };
    create.clone()
}

pub(super) fn created_user(calls: &[Call]) -> BTreeMap<String, JsonData> {
    let Some(Call::CreateUser(create)) = calls
        .iter()
        .find(|call| matches!(call, Call::CreateUser(_)))
    else {
        panic!("the user row is created");
    };
    create.clone()
}

pub(super) fn membership_call(calls: &[Call]) -> (String, String, Option<String>) {
    let Some(Call::UpsertMembership {
        user_id,
        team_id,
        budget_id,
    }) = calls
        .iter()
        .find(|call| matches!(call, Call::UpsertMembership { .. }))
    else {
        panic!("the membership row is upserted");
    };
    (user_id.clone(), team_id.clone(), budget_id.clone())
}

pub(super) fn recent_budget_call(budget: &FakeBudget) -> BudgetCall {
    let recorded = budget.calls();
    let Some(call) = recorded.first().cloned() else {
        panic!("the budget is resolved");
    };
    call
}

pub(super) fn string(create: &BTreeMap<String, JsonData>, name: &str) -> Option<String> {
    match create.get(name) {
        Some(JsonData::String(text)) => Some(text.clone()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

pub(super) fn strings(create: &BTreeMap<String, JsonData>, name: &str) -> Option<Vec<String>> {
    match create.get(name) {
        Some(JsonData::Array(items)) => Some(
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
                .collect(),
        ),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

pub(super) fn number(create: &BTreeMap<String, JsonData>, name: &str) -> Option<f64> {
    match create.get(name) {
        Some(JsonData::Number(value)) => value.as_f64(),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::String(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

pub(super) fn email_lookups(calls: &[Call]) -> usize {
    calls
        .iter()
        .filter(|call| matches!(call, Call::FindUsersByEmail(_)))
        .count()
}
