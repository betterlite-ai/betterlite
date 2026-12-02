use betterlite_auth::admitted_key::admitted_key_is_active;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::credential_scrub::{
    EgressHeaders,
    // ast-grep-ignore: no-long-names
    is_gateway_admission_credential as is_gateway,
    // ast-grep-ignore: no-long-names
    scrub_gateway_admission_credentials as scrub,
};
use betterlite_mcp::envelope::EnvelopeIdentity;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::live_admission::envelope_match::{
    AdmissionErrorCode,
    // ast-grep-ignore: no-long-names
    explicit_credential_matches_envelope as matches_envelope,
    is_auth_admission_error,
};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
mod tests;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Shape {
        value: Option<String>,
    },
    Scrub {
        admitted: bool,
        headers: EgressHeaders,
    },
    Active {
        key: KeyFields,
    },
    Envelope {
        key: KeyFields,
        presented: String,
        identity: EnvelopeIdentity,
    },
    Error {
        status: Option<u16>,
        code: Option<String>,
    },
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyFields {
    token: Option<String>,
    user_id: Option<String>,
    blocked: Option<bool>,
    expires: Option<String>,
}
pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        match input {
            Input::Shape { value } => Ok(json!(is_gateway(value.as_deref()))),
            Input::Scrub { admitted, headers } => Ok(json!(scrub(*admitted, headers.clone()))),
            Input::Active { key } => {
                let auth = auth_from(key)?;
                let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                    .or_value_error()?
                    .to_utc();
                Ok(json!(admitted_key_is_active(&auth, now)))
            }
            Input::Envelope {
                key,
                presented,
                identity,
            } => Ok(json!(matches_envelope(
                &auth_from(key)?,
                presented,
                identity
            ))),
            Input::Error { status, code } => {
                let input_code = status.map_or(
                    AdmissionErrorCode::ProxyCode(code.as_deref()),
                    AdmissionErrorCode::HttpStatus,
                );
                Ok(json!(is_auth_admission_error(input_code)))
            }
        }
    }
}
fn auth_from(key: &KeyFields) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let encoded = serde_json::to_string(key).or_value_error()?;
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(&encoded).or_value_error()?;
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}
