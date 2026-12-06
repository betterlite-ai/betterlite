use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::python_hooks::deadline::HOOK_DEADLINE;
use secrecy::{ExposeSecret as _, SecretString};

const TIMEOUT_TYPE: &str = "timeout_error";
const TIMEOUT_STATUS: i64 = 504;
const UNAUTHORIZED_STATUS: u16 = 401;
const NOT_AN_OBJECT: &str = "the custom auth hook must return a UserAPIKeyAuth object";

pub type HookArguments = BTreeMap<String, JsonData>;

// the hook crosses B165's JSON boundary, so a callable receives the request parts as one JSON object
pub struct HookRequest<'request> {
    pub headers: &'request BTreeMap<String, String>,
    pub route: &'request str,
    pub body: &'request JsonObject,
    pub api_key: Option<&'request SecretString>,
}

// a raise from the callable, already read off the Python exception the way the auth handler reads it
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Raised {
    Proxy {
        message: String,
        error_type: String,
        param: Option<String>,
        code: Option<String>,
        headers: BTreeMap<String, String>,
        openai_code: Option<String>,
    },
    Budget {
        message: String,
        status_code: Option<u16>,
    },
    Http {
        detail: String,
        param: Option<String>,
        status_code: Option<u16>,
    },
    Other {
        message: String,
        param: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookFailure {
    TimedOut,
    Raised(Raised),
    Transport { message: String },
}

#[async_trait]
pub trait HookCaller: Send + Sync {
    // the caller bounds the wait itself, so a Python call and a scripted failure share one path here
    async fn call(
        &self,
        deadline: Duration,
        kwargs: HookArguments,
    ) -> Result<JsonData, HookFailure>;
}

// user_custom_auth(request=request, api_key=api_key), then UserAPIKeyAuth.model_validate(response)
pub async fn authenticate(
    caller: &dyn HookCaller,
    request: &HookRequest<'_>,
) -> Result<JsonData, AuthFailure> {
    let answer = caller
        .call(HOOK_DEADLINE, call_arguments(request)?)
        .await
        .map_err(auth_failure)?;
    let JsonData::Object(fields) = answer else {
        return Err(AuthFailure::Other {
            message: NOT_AN_OBJECT.to_owned(),
            param: None,
        });
    };
    Ok(JsonData::Object(fields))
}

fn call_arguments(request: &HookRequest<'_>) -> Result<HookArguments, AuthFailure> {
    let encoded = serde_json::to_value(request.body).map_err(encode_failure)?;
    let body: JsonData = serde_json::from_value(encoded).map_err(encode_failure)?;
    let mut headers: HookArguments = BTreeMap::new();
    for (name, value) in request.headers {
        headers.insert(name.clone(), JsonData::String(value.clone()));
    }
    let mut parts: HookArguments = BTreeMap::new();
    parts.insert("headers".to_owned(), JsonData::Object(headers));
    parts.insert(
        "route".to_owned(),
        JsonData::String(request.route.to_owned()),
    );
    parts.insert("body".to_owned(), body);
    let mut kwargs: HookArguments = BTreeMap::new();
    kwargs.insert("request".to_owned(), JsonData::Object(parts));
    let api_key = request.api_key.map_or(JsonData::Null, |key| {
        JsonData::String(key.expose_secret().to_owned())
    });
    kwargs.insert("api_key".to_owned(), api_key);
    Ok(kwargs)
}

fn auth_failure(failure: HookFailure) -> AuthFailure {
    match failure {
        HookFailure::TimedOut => AuthFailure::Proxy {
            exception: timeout_exception(),
            invalid_virtual_key: false,
        },
        HookFailure::Raised(raised) => raised_failure(raised),
        HookFailure::Transport { message } => AuthFailure::Other {
            message,
            param: None,
        },
    }
}

// _handle_authentication_error: a ProxyException passes through, a budget keeps its type, an HTTPException its status
fn raised_failure(raised: Raised) -> AuthFailure {
    match raised {
        Raised::Proxy {
            message,
            error_type,
            param,
            code,
            headers,
            openai_code,
        } => AuthFailure::Proxy {
            exception: ProxyException::new(ProxyExceptionInit {
                message,
                error_type,
                param,
                code: code.map_or(ExceptionCode::Absent, ExceptionCode::Text),
                headers,
                openai_code,
                provider_specific_fields: BTreeMap::new(),
            }),
            invalid_virtual_key: false,
        },
        Raised::Budget {
            message,
            status_code,
        } => AuthFailure::BudgetExceeded {
            message,
            status_code,
            llm_provider: String::new(),
        },
        Raised::Http {
            detail,
            param,
            status_code,
        } => AuthFailure::Http {
            detail,
            param,
            status_code: status_code.unwrap_or(UNAUTHORIZED_STATUS),
            invalid_virtual_key: false,
        },
        Raised::Other { message, param } => AuthFailure::Other { message, param },
    }
}

// the hook is bounded by B165's deadline, and the proxy answers a wait past it with 504 timeout_error
fn timeout_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: format!(
            "the custom auth hook did not finish within {} seconds",
            HOOK_DEADLINE.as_secs()
        ),
        error_type: TIMEOUT_TYPE.to_owned(),
        param: None,
        code: ExceptionCode::Status(TIMEOUT_STATUS),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn encode_failure(source: serde_json::Error) -> AuthFailure {
    AuthFailure::Other {
        message: source.to_string(),
        param: None,
    }
}
