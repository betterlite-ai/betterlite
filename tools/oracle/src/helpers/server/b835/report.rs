use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_patch::error::{HttpDetail, PatchFailure};
use betterlite_server_management::model_patch::ports::PatchAuditEntry;
use betterlite_server_management::model_patch::store::StoredRow;
use betterlite_server_management::model_team_assignment::json::text_field;
use serde::Serialize;

// The params the report compares: the patch's own field, the stored secret and the pricing flags it touches.
const REPORTED_PARAMS: [&str; 6] = [
    "api_base",
    "litellm_credential_name",
    "max_tokens",
    "model",
    "temperature",
    "tpm",
];

#[derive(Debug, Serialize)]
pub(super) struct CredentialReport {
    present: bool,
    unchanged: bool,
}

#[derive(Debug, Serialize)]
pub(super) struct RowReport {
    model_name: String,
    blocked: bool,
    model_info: Json,
    params: Vec<String>,
    credential: CredentialReport,
    updated_by: String,
}

#[derive(Debug, Serialize)]
pub(super) struct ErrorReport {
    kind: String,
    status: u16,
    #[serde(rename = "type")]
    error_type: Option<String>,
    param: Option<String>,
    message: String,
}

#[derive(Debug, Serialize)]
pub(super) struct AuditReport {
    called: bool,
    changed_by: Option<String>,
    before_model_name: Option<String>,
    after_model_name: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct Report {
    pub(super) row: Option<RowReport>,
    pub(super) stored: Option<RowReport>,
    pub(super) error: Option<ErrorReport>,
    pub(super) rename: Vec<(String, String, String)>,
    pub(super) audit: AuditReport,
    pub(super) reload_calls: u32,
}

pub(super) fn row_report(row: &StoredRow, stored_params: Option<&JsonObject>) -> RowReport {
    let params = &row.deployment.litellm_params;
    let credential = text_field(params, "litellm_credential_name");
    let unchanged = stored_params
        .is_some_and(|stored| text_field(stored, "litellm_credential_name") == credential);
    let mut model_info = row.deployment.model_info.clone();
    model_info.shift_remove("id");
    RowReport {
        model_name: row.deployment.model_name.clone(),
        blocked: row.deployment.blocked,
        model_info: Json::Object(model_info),
        params: REPORTED_PARAMS
            .iter()
            .copied()
            .filter(|name| params.contains_key(*name))
            .map(str::to_owned)
            .collect(),
        credential: CredentialReport {
            present: params.contains_key("litellm_credential_name"),
            unchanged,
        },
        updated_by: text_field(&row.dump, "updated_by")
            .unwrap_or_default()
            .to_owned(),
    }
}

pub(super) fn audit_report(entry: Option<&PatchAuditEntry>) -> AuditReport {
    let Some(entry) = entry else {
        return AuditReport {
            called: false,
            changed_by: None,
            before_model_name: None,
            after_model_name: None,
        };
    };
    AuditReport {
        called: true,
        changed_by: entry.litellm_changed_by.clone(),
        before_model_name: serde_json::from_str::<JsonObject>(&entry.before_value)
            .ok()
            .and_then(|parsed| text_field(&parsed, "model_name").map(str::to_owned)),
        after_model_name: serde_json::from_str::<JsonObject>(&entry.after_value)
            .ok()
            .and_then(|parsed| text_field(&parsed, "model_name").map(str::to_owned)),
    }
}

pub(super) fn error_report(failure: &PatchFailure) -> ErrorReport {
    match failure {
        PatchFailure::Http(http_failure) => {
            let message = match &http_failure.detail {
                HttpDetail::Message(message) | HttpDetail::Error(message) => message.clone(),
            };
            ErrorReport {
                kind: String::from("http"),
                status: http_failure.status.as_u16(),
                error_type: None,
                param: None,
                message,
            }
        }
        PatchFailure::Proxy(exception) => ErrorReport {
            kind: String::from("proxy"),
            status: exception.code.parse().unwrap_or(0),
            error_type: Some(exception.error_type.clone()),
            param: exception.param.clone(),
            message: exception.message.clone(),
        },
    }
}
