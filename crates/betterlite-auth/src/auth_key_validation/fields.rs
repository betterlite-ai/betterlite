use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use serde::Serialize;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_model_budgets::end_user::EndUserParams;

use super::errors;

// end_user_params' nonnull fields, the dict both the master identity and the end-user overlay start from
pub(crate) fn end_user_fields(
    params: &EndUserParams,
) -> Result<BTreeMap<String, JsonData>, Box<AuthFailure>> {
    let mut fields = BTreeMap::new();
    if let Some(end_user_id) = params.end_user_id.as_ref() {
        fields.insert(
            "end_user_id".to_owned(),
            JsonData::String(end_user_id.clone()),
        );
    }
    for (name, value) in [
        ("end_user_tpm_limit", params.end_user_tpm_limit),
        ("end_user_rpm_limit", params.end_user_rpm_limit),
        ("end_user_tpd_limit", params.end_user_tpd_limit),
    ] {
        if let Some(limit) = value {
            fields.insert(
                name.to_owned(),
                JsonData::Number(serde_json::Number::from(limit)),
            );
        }
    }
    if let Some(amount) = params.end_user_max_budget {
        fields.insert("end_user_max_budget".to_owned(), decimal_json(amount)?);
    }
    if let Some(budget) = params.end_user_model_max_budget.as_ref() {
        fields.insert("end_user_model_max_budget".to_owned(), json_of(budget)?);
    }
    if let Some(region) = params.allowed_model_region.as_ref() {
        fields.insert("allowed_model_region".to_owned(), json_of(region)?);
    }
    Ok(fields)
}

pub(crate) fn decimal_json(value: rust_decimal::Decimal) -> Result<JsonData, Box<AuthFailure>> {
    let text = value.to_string();
    let json =
        serde_json::from_str(&text).map_err(|error| Box::new(errors::other(error.to_string())))?;
    Ok(json)
}

pub(crate) fn json_of<T>(value: &T) -> Result<JsonData, Box<AuthFailure>>
where
    T: Serialize + ?Sized,
{
    let text =
        serde_json::to_string(value).map_err(|error| Box::new(errors::other(error.to_string())))?;
    let json =
        serde_json::from_str(&text).map_err(|error| Box::new(errors::other(error.to_string())))?;
    Ok(json)
}
