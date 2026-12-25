use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::HelperError;
use serde::Serialize;
use serde_json::Value;

// the sentence LiteLLM appends to a malformed key only when JWT auth is disabled and the key is a JWT
const JWT_HINT: &str = "This key has the structure of a JWT";

// the case contract: the authenticated identity, the wire failure, and the master cache entry the stage scheduled
#[derive(Serialize)]
pub(crate) struct Report {
    outcome: &'static str,
    token: Option<TokenOut>,
    failure: Option<FailureOut>,
    cache: Option<CacheOut>,
}

#[derive(Serialize)]
struct TokenOut {
    api_key: Option<String>,
    user_id: Option<String>,
    user_role: Option<String>,
    end_user_id: Option<String>,
    end_user_tpm_limit: Option<i64>,
    end_user_rpm_limit: Option<i64>,
    end_user_tpd_limit: Option<i64>,
}

#[derive(Serialize)]
struct CacheOut {
    hashed_token: String,
    api_key: Option<String>,
    user_id: Option<String>,
    user_role: Option<String>,
}

#[derive(Serialize)]
struct FailureOut {
    #[serde(rename = "type")]
    error_type: String,
    param: Option<String>,
    code: String,
    status: Option<u16>,
    hint: bool,
}

pub(crate) fn success_report(
    token: &UserAPIKeyAuth,
    cache: Option<(&str, &UserAPIKeyAuth)>,
) -> Result<Report, Box<HelperError>> {
    Ok(Report {
        outcome: "success",
        token: Some(token_out(token)?),
        failure: None,
        cache: cache.map(cache_out).transpose()?,
    })
}

pub(crate) fn failure_report(failure: &AuthFailure) -> Report {
    Report {
        outcome: "failure",
        token: None,
        failure: Some(failure_out(as_proxy_exception(failure).exception())),
        cache: None,
    }
}

fn token_out(token: &UserAPIKeyAuth) -> Result<TokenOut, Box<HelperError>> {
    let fields = serde_json::to_value(token)?;
    Ok(TokenOut {
        api_key: fields
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::to_owned),
        user_id: fields
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        user_role: fields
            .get("user_role")
            .and_then(Value::as_str)
            .map(str::to_owned),
        end_user_id: fields
            .get("end_user_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
        end_user_tpm_limit: fields.get("end_user_tpm_limit").and_then(Value::as_i64),
        end_user_rpm_limit: fields.get("end_user_rpm_limit").and_then(Value::as_i64),
        end_user_tpd_limit: fields.get("end_user_tpd_limit").and_then(Value::as_i64),
    })
}

fn cache_out(entry: (&str, &UserAPIKeyAuth)) -> Result<CacheOut, Box<HelperError>> {
    let (hashed_token, token) = entry;
    let fields = token_out(token)?;
    Ok(CacheOut {
        hashed_token: hashed_token.to_owned(),
        api_key: fields.api_key,
        user_id: fields.user_id,
        user_role: fields.user_role,
    })
}

fn failure_out(exception: &ProxyException) -> FailureOut {
    FailureOut {
        error_type: exception.error_type.clone(),
        param: exception.param.clone(),
        code: exception.code.clone(),
        status: exception.code.parse::<u16>().ok(),
        hint: exception.message.contains(JWT_HINT),
    }
}
