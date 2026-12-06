use std::collections::BTreeMap;

use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_ops::custom_auth::flags::{CommonChecks, LogFlags};
use serde::{Deserialize, Serialize};

#[path = "custom_auth/fakes.rs"]
mod fakes;
#[path = "custom_auth/post.rs"]
mod post;

pub(crate) struct Op;

const VALIDATED_FIELDS: [&str; 5] = ["user_id", "team_id", "end_user_id", "project_id", "models"];
const NON_OBJECT: &str = "the custom auth hook must return a UserAPIKeyAuth object";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    function: Function,
    #[serde(default)]
    warning_calls: Vec<WarningCall>,
    #[serde(default)]
    reservation_calls: Vec<bool>,
    #[serde(default)]
    responses: Vec<JsonData>,
    #[serde(default)]
    post: Option<PostScript>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    LogFlags,
    ValidateResult,
    PostChecks,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WarningCall {
    custom_auth_configured: bool,
    run_common_checks: bool,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct PostScript {
    pub(super) post_enabled: Flag,
    pub(super) run_common_checks: Flag,
    pub(super) end_user_id: Flag,
    pub(super) end_user_row: Flag,
    pub(super) end_user_budget_exceeded: Flag,
    pub(super) access_denied: Flag,
    pub(super) expiry: Option<String>,
    pub(super) models: Vec<String>,
    pub(super) free: Flag,
    pub(super) key_model_max_budget: Flag,
    pub(super) token: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) user_budget: Option<BTreeMap<String, JsonData>>,
    pub(super) end_user_model_max_budget: Flag,
    pub(super) project_id: Option<String>,
    pub(super) project_row: Flag,
    pub(super) start_metadata: Flag,
}

// a bool in the post-check script; the newtype keeps struct_excessive_bools off the script
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(transparent)]
pub(super) struct Flag(pub(super) bool);

#[derive(Debug, Serialize)]
struct LogFlagsAnswer {
    warning_messages: Vec<Option<String>>,
    reservation_messages: Vec<Option<String>>,
}

#[derive(Debug, Serialize)]
struct ValidateAnswer {
    outcomes: Vec<OutcomeView>,
}

#[derive(Debug, Serialize)]
struct OutcomeView {
    accepted: bool,
    fields: Option<BTreeMap<String, Option<JsonData>>>,
    error_type: Option<String>,
    code: Option<String>,
    param: Option<String>,
    authentication_prefix: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct TokenView {
    pub(super) user_model_max_budget: JsonData,
    pub(super) project_metadata: JsonData,
    pub(super) project_alias: JsonData,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input.function {
            Function::LogFlags => Ok(serde_json::to_value(log_flags(input))?),
            Function::ValidateResult => Ok(serde_json::to_value(validate_result(input)?)?),
            Function::PostChecks => post::answer(input.post.as_ref()),
        }
    }
}

fn log_flags(input: &Input) -> LogFlagsAnswer {
    let flags = LogFlags::default();
    LogFlagsAnswer {
        warning_messages: input
            .warning_calls
            .iter()
            .map(|call| {
                flags
                    .warn_once_if_custom_auth_skips_common_checks(CommonChecks {
                        custom_auth_configured: call.custom_auth_configured,
                        run_common_checks: call.run_common_checks,
                    })
                    .map(str::to_owned)
            })
            .collect(),
        reservation_messages: input
            .reservation_calls
            .iter()
            .map(|disabled| {
                flags
                    .log_once_if_budget_reservation_disabled(*disabled)
                    .map(str::to_owned)
            })
            .collect(),
    }
}

fn validate_result(input: &Input) -> Result<ValidateAnswer, Box<HelperError>> {
    let outcomes = input
        .responses
        .iter()
        .map(outcome)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ValidateAnswer { outcomes })
}

fn outcome(response: &JsonData) -> Result<OutcomeView, Box<HelperError>> {
    let JsonData::Object(fields) = response else {
        return Ok(rejected(&AuthFailure::Other {
            message: NON_OBJECT.to_owned(),
            param: None,
        }));
    };
    match UserAPIKeyAuth::construct(AuthInput::Dict(fields.clone())) {
        Ok(token) => accepted(&token),
        Err(error) => Ok(rejected(&AuthFailure::Other {
            message: error.to_string(),
            param: None,
        })),
    }
}

fn accepted(token: &UserAPIKeyAuth) -> Result<OutcomeView, Box<HelperError>> {
    let serialized: JsonData = serde_json::from_value(serde_json::to_value(token)?)?;
    let fields = VALIDATED_FIELDS
        .iter()
        .map(|name| ((*name).to_owned(), optional_field(&serialized, name)))
        .collect();
    Ok(OutcomeView {
        accepted: true,
        fields: Some(fields),
        error_type: None,
        code: None,
        param: None,
        authentication_prefix: false,
    })
}

fn optional_field(serialized: &JsonData, name: &str) -> Option<JsonData> {
    match serialized {
        JsonData::Object(map) => map.get(name).cloned(),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => None,
    }
}

fn rejected(failure: &AuthFailure) -> OutcomeView {
    let exception = as_proxy_exception(failure).exception().clone();
    OutcomeView {
        accepted: false,
        fields: None,
        error_type: Some(exception.error_type),
        code: Some(exception.code),
        param: exception.param,
        authentication_prefix: exception.message.starts_with("Authentication Error, "),
    }
}
