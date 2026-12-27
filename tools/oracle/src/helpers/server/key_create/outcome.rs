use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_server_ops::key_create::error::KeyCreateError;
use betterlite_server_ops::key_create::service::CreatedKey;
use betterlite_server_ops::key_persistence::Row;
use betterlite_server_ops::key_persistence::input::GenerateKeyInput;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use serde_json::Number;

use super::harness::Fixture;

#[derive(Serialize)]
pub(super) struct StepOut {
    pub(super) outcome: &'static str,
    pub(super) status: Option<u16>,
    pub(super) detail: JsonData,
    pub(super) effects: Vec<EffectOut>,
    pub(super) insert: Option<InsertOut>,
    pub(super) response: Option<ResponseOut>,
}

#[derive(Clone, Serialize)]
pub(super) struct EffectOut {
    pub(super) kind: String,
    pub(super) fields: JsonData,
}

#[derive(Clone, Serialize)]
pub(super) struct InsertOut {
    pub(super) models: Vec<String>,
    pub(super) key_alias: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) organization_id: Option<String>,
    pub(super) project_id: Option<String>,
    pub(super) agent_id: Option<String>,
    pub(super) max_budget: JsonData,
    pub(super) budget_id: Option<String>,
    pub(super) budget_duration: Option<String>,
    pub(super) metadata: BTreeMap<String, JsonData>,
    pub(super) tpm_limit: Option<i64>,
    pub(super) rpm_limit: Option<i64>,
    pub(super) max_parallel_requests: Option<i64>,
    pub(super) tpd_limit: Option<i64>,
    pub(super) allowed_routes: Vec<String>,
    pub(super) key_type: Option<String>,
    pub(super) created_by: Option<String>,
    pub(super) updated_by: Option<String>,
    pub(super) object_permission_id: Option<String>,
    pub(super) spend: JsonData,
}

#[derive(Serialize)]
pub(super) struct ResponseOut {
    pub(super) key: Option<String>,
    pub(super) token: Option<String>,
    pub(super) token_id: Option<String>,
    pub(super) max_budget: JsonData,
    pub(super) budget_id: Option<String>,
}

pub(super) fn step_out(
    result: Result<CreatedKey, KeyCreateError>,
    fixture: &Fixture,
) -> Result<StepOut, Box<HelperError>> {
    match result {
        Ok(created) => Ok(StepOut {
            outcome: "ok",
            status: None,
            detail: JsonData::Null,
            effects: fixture.effects(),
            insert: fixture.insert(),
            response: Some(response_of(&created)),
        }),
        Err(error) => {
            let Some((status, detail)) = error.failure() else {
                return Err(Box::new(HelperError {
                    class: "KeyCreateError".to_owned(),
                    status: None,
                    error_type: None,
                    param: None,
                    code: None,
                    message: error.to_string(),
                }));
            };
            Ok(StepOut {
                outcome: "error",
                status: Some(status),
                detail,
                effects: fixture.effects(),
                insert: fixture.insert(),
                response: None,
            })
        }
    }
}

fn response_of(created: &CreatedKey) -> ResponseOut {
    let response = &created.response;
    ResponseOut {
        key: secret_text(response.response.key.as_ref()),
        token: secret_text(response.response.token.as_ref()),
        token_id: response.response.token_id.clone().flatten(),
        max_budget: amount_json(
            response
                .base
                .base
                .max_budget
                .as_ref()
                .and_then(Option::as_ref)
                .map(|amount| amount.0),
        ),
        budget_id: response.base.key_fields.budget_id.clone().flatten(),
    }
}

fn secret_text(value: Option<&Option<SecretString>>) -> Option<String> {
    value
        .and_then(Option::as_ref)
        .map(|secret| secret.expose_secret().to_owned())
}

pub(super) fn insert_of(input: &GenerateKeyInput) -> InsertOut {
    InsertOut {
        models: input.models.clone(),
        key_alias: input.key_alias.clone(),
        user_id: input.user_id.clone(),
        team_id: input.team_id.clone(),
        organization_id: input.organization_id.clone(),
        project_id: input.project_id.clone(),
        agent_id: input.agent_id.clone(),
        max_budget: amount_json(input.key_max_budget),
        budget_id: input.budget_id.clone(),
        budget_duration: input.key_budget_duration.clone(),
        metadata: input.metadata.0.clone().unwrap_or_default(),
        tpm_limit: input.tpm_limit,
        rpm_limit: input.rpm_limit,
        max_parallel_requests: input.max_parallel_requests,
        tpd_limit: input.tpd_limit,
        allowed_routes: input.allowed_routes.clone(),
        key_type: input.key_type.clone(),
        created_by: input.created_by.clone(),
        updated_by: input.updated_by.clone(),
        object_permission_id: input.object_permission_id.clone(),
        spend: amount_json(Some(input.spend)),
    }
}

pub(super) fn row_of(input: &GenerateKeyInput) -> Row {
    let mut row = Row::new();
    let key = input
        .key
        .clone()
        .unwrap_or_else(|| "sk-oracle-generated".to_owned());
    row.insert("token".to_owned(), JsonData::String(key));
    row.insert(
        "token_id".to_owned(),
        JsonData::String("hash-oracle-1".to_owned()),
    );
    if let Some(budget) = input.key_max_budget {
        row.insert("max_budget".to_owned(), amount_json(Some(budget)));
    }
    if let Some(id) = &input.budget_id {
        row.insert("budget_id".to_owned(), JsonData::String(id.clone()));
    }
    row
}

pub(super) fn amount_json(value: Option<Decimal>) -> JsonData {
    let Some(amount) = value else {
        return JsonData::Null;
    };
    amount
        .to_f64()
        .and_then(Number::from_f64)
        .map_or(JsonData::Null, JsonData::Number)
}
