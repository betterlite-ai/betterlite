use std::collections::BTreeMap;

use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use rust_decimal::Decimal;
use serde::Deserialize;

// get_new_internal_user_defaults' inputs: the three litellm globals plus the supplied identity
#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    user_id: String,
    #[serde(default)]
    user_email: Option<String>,
    #[serde(default)]
    default_internal_user_params: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    max_internal_user_budget: Option<JsonData>,
    #[serde(default)]
    internal_user_budget_duration: Option<String>,
}

pub(crate) struct Op;

fn invalid(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "InvalidInput".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}

// litellm.max_internal_user_budget is a float or None; the production loader resolves os.environ references first
fn amount(value: Option<&JsonData>) -> Result<Option<Decimal>, Box<HelperError>> {
    match value {
        None | Some(JsonData::Null) => Ok(None),
        Some(JsonData::Number(number)) => decimal(&number.to_string()),
        Some(JsonData::String(text)) => decimal(text),
        Some(JsonData::Bool(_) | JsonData::Array(_) | JsonData::Object(_)) => Err(invalid(
            "max_internal_user_budget must be a number".to_owned(),
        )),
    }
}

fn decimal(text: &str) -> Result<Option<Decimal>, Box<HelperError>> {
    text.parse::<Decimal>()
        .ok()
        .or_else(|| Decimal::from_scientific(text).ok())
        .map(Some)
        .ok_or_else(|| invalid(format!("{text} is not a decimal amount")))
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let settings = Settings {
            max_internal_user_budget: amount(input.max_internal_user_budget.as_ref())?,
            internal_user_budget_duration: input.internal_user_budget_duration.clone(),
        };
        let params = input
            .default_internal_user_params
            .as_ref()
            .map(|values| DefaultUserParams {
                values: values
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            });
        let defaults = settings
            .internal_user_defaults(params.as_ref(), &input.user_id, input.user_email.as_deref())
            .map_err(|error| invalid(error.to_string()))?;
        let value = JsonData::Object(
            defaults
                .fields()
                .map_err(|error| invalid(error.to_string()))?,
        );
        serde_json::to_value(value).map_err(|error| invalid(error.to_string()))
    }
}
