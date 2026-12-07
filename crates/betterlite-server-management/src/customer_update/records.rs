use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::key_fields::values::{Amount, LiteLLMObjectPermissionBase};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::proxy_request_contracts::customer::AllowedModelRegion;
use crate::proxy_request_contracts::{ContractError, decode, require_object};

// _types.py UpdateCustomerRequest: every patch field defaults to None, blocked to False, user_id is required.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UpdateCustomerRequest {
    pub user_id: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub blocked: bool,
    // fields_set() holds blocked only when the caller sent it, which is what keeps an explicit false.
    #[serde(skip)]
    pub blocked_supplied: bool,
    #[serde(default)]
    pub max_budget: Option<Amount>,
    #[serde(default)]
    pub budget_id: Option<String>,
    #[serde(default)]
    pub allowed_model_region: Option<AllowedModelRegion>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub object_permission: Option<LiteLLMObjectPermissionBase>,
}

impl UpdateCustomerRequest {
    pub fn from_value(value: &JsonValue) -> Result<Self, ContractError> {
        let fields = require_object(value)?;
        let mut request: Self = decode(&fields)?;
        request.blocked_supplied = fields.contains_key("blocked");
        Ok(request)
    }

    // data.json() through LiteLLM's value filter: nulls and the empty list, map and numeric zero drop out.
    pub fn retained_fields(&self) -> Result<BTreeMap<String, JsonData>, DecodeError> {
        let mut retained = BTreeMap::new();
        retained.insert("user_id".to_owned(), JsonData::String(self.user_id.clone()));
        if let Some(alias) = &self.alias {
            retained.insert("alias".to_owned(), JsonData::String(alias.clone()));
        }
        if self.blocked_supplied {
            retained.insert("blocked".to_owned(), JsonData::Bool(self.blocked));
        }
        if let Some(max_budget) = &self.max_budget
            && max_budget.0 != Decimal::ZERO
        {
            retained.insert("max_budget".to_owned(), amount_value(max_budget)?);
        }
        if let Some(budget_id) = &self.budget_id {
            retained.insert("budget_id".to_owned(), JsonData::String(budget_id.clone()));
        }
        if let Some(region) = &self.allowed_model_region {
            let text = match region {
                AllowedModelRegion::Eu => "eu",
                AllowedModelRegion::Us => "us",
            };
            retained.insert(
                "allowed_model_region".to_owned(),
                JsonData::String(text.to_owned()),
            );
        }
        if let Some(default_model) = &self.default_model {
            retained.insert(
                "default_model".to_owned(),
                JsonData::String(default_model.clone()),
            );
        }
        if let Some(permission) = &self.object_permission {
            retained.insert("object_permission".to_owned(), permission.resolved_json()?);
        }
        Ok(retained)
    }
}

// The float the model dump carries, so Postgres receives the same number pydantic would hand Prisma.
fn amount_value(amount: &Amount) -> Result<JsonData, DecodeError> {
    let encoded = serde_json::to_value(amount).map_err(DecodeError::Document)?;
    serde_json::from_value(encoded).map_err(DecodeError::Document)
}

// _types.py DeleteCustomerRequest: user_ids is required with no default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeleteCustomerRequest {
    pub user_ids: Vec<String>,
}

impl DeleteCustomerRequest {
    pub fn from_value(value: &JsonValue) -> Result<Self, ContractError> {
        let fields = require_object(value)?;
        decode(&fields)
    }
}
