use crate::routes::key_regenerate::fastapi_envelope::{detail, render_lookup};
use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse as _, Response},
};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::error_body::denial_response;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::{
    key_bulk_update::error::BulkError, key_update_write::error::UpdateError,
};
use serde::Serialize;
use std::collections::BTreeMap;

#[cfg_attr(test, mutants::skip)]
pub(super) fn response(error: &BulkError) -> Response {
    match error {
        BulkError::Http { status, message } => detail(Some(*status), true, (*message).to_owned()),
        BulkError::Guard(guard) => detail(
            guard.status_code().map(|status| status.as_u16()),
            true,
            guard.to_string(),
        ),
        BulkError::Decode(source) => validation(source, None),
        BulkError::Update(source) => {
            if let UpdateError::TeamAccess(access) = source.as_ref() {
                if let Some(proxy) = access.proxy_exception() {
                    return denial_response(&proxy);
                }
                if let TeamAccessError::TeamLookup(lookup) = access {
                    return render_lookup(lookup);
                }
                return detail(access.status(), false, access.to_string());
            }
            detail(None, false, String::new())
        }
        BulkError::Timeout(_) => detail(Some(500), true, error.to_string()),
        BulkError::Row(_) | BulkError::Database(_) | BulkError::Count(_) => {
            detail(None, false, String::new())
        }
    }
}

#[derive(Serialize)]
struct Validation {
    detail: Vec<Issue>,
}
#[derive(Serialize)]
struct Issue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<String>,
    msg: String,
    input: JsonData,
    ctx: Context,
}

#[derive(Serialize)]
struct Context {
    error: BTreeMap<String, String>,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn validation(error: &DecodeError, input: Option<&JsonData>) -> Response {
    let mut loc = vec![String::from("body")];
    if let DecodeError::Fields(fields) = error {
        loc.extend(fields.path().to_string().split('.').map(str::to_owned));
    }
    let issue = Issue {
        kind: "value_error",
        loc,
        msg: error.to_string(),
        input: input.cloned().unwrap_or(JsonData::Null),
        ctx: Context {
            error: BTreeMap::new(),
        },
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(Validation {
            detail: vec![issue],
        }),
    )
        .into_response()
}
