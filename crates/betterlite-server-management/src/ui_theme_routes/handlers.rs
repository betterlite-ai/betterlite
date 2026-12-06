use std::collections::BTreeMap;

use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::ui_theme::UIThemeConfig;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::{PROXY_ADMIN_ROLE, caller_identity};
use serde::Serialize;

use super::HttpState;
use super::error::ThemeError;
use super::logo::{
    ALLOWED_EXTENSIONS, MAX_LOGO_BYTES, MAX_REQUEST_BYTES, UPLOAD_MESSAGE, UPLOAD_STATUS,
    decode_logo_upload, lowercase_extension, store_logo,
};
use super::model::{self, ThemeUpdateResponse};
use super::ports::{ReloadedConfig, ThemeAuditEntry};
use crate::config_override_support::environment::EnvironmentBatch;

#[derive(Debug, Serialize)]
pub(crate) struct LogoUploadResponse {
    pub(crate) message: &'static str,
    pub(crate) status: &'static str,
    pub(crate) file_path: String,
    pub(crate) filename: String,
    pub(crate) file_size: usize,
}

// the reloaded config with the theme block replaced and everything PATCH must publish or save
struct PreparedUpdate {
    values: BTreeMap<String, JsonValue>,
    baseline: Option<BTreeMap<String, JsonValue>>,
    before: Option<JsonValue>,
    theme_data: BTreeMap<String, JsonValue>,
    changes: BTreeMap<String, Option<String>>,
}

// The public branding read: reload the config, then resolve each stored field over the live environment
pub(crate) async fn get_ui_theme_settings(
    State(state): State<HttpState>,
) -> Result<Json<model::UiThemeResponse>, ThemeError> {
    let reloaded = state.overlay.reload_config().await?;
    let stored = model::stored_theme(&reloaded.values)?;
    let environment = state.theme.environment.lock().await.snapshot();
    let values = model::ui_theme_values(&stored, &environment)?;
    Ok(Json(model::UiThemeResponse {
        values,
        field_schema: model::theme_field_schema(),
    }))
}

// The admin update: validation, the storage guard, one reload before any write, then config, environment and audit
pub(crate) async fn update_ui_theme_settings(
    State(state): State<HttpState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<ThemeUpdateResponse>, ThemeError> {
    let caller = ThemeCaller::require(caller)?;
    let theme = model::decode_ui_theme_request(&body)?;
    model::validate_ui_theme_urls(&theme)?;
    if !state.theme.storage.store_model_in_db() {
        return Err(ThemeError::StorageDisabled);
    }
    let update = prepare_update(&state, &theme).await?;
    let theme_config = update.theme_data.clone();
    apply_theme_update(&state, update, caller.audit_identity()).await?;
    Ok(Json(ThemeUpdateResponse {
        message: model::UPDATE_MESSAGE,
        status: model::UPDATE_STATUS,
        theme_config,
    }))
}

async fn prepare_update(
    state: &HttpState,
    theme: &UIThemeConfig,
) -> Result<PreparedUpdate, ThemeError> {
    let mut reloaded = state.overlay.reload_config().await?;
    let before = model::capture_stored_theme(&reloaded.values)?;
    model::normalize_baseline(&mut reloaded.baseline);
    let theme_data = theme.set_values();
    let values = model::replace_theme_block(reloaded.values, theme_data.clone())?;
    let changes = model::theme_environment_changes(theme);
    Ok(PreparedUpdate {
        values,
        baseline: reloaded.baseline,
        before,
        theme_data,
        changes,
    })
}

// apply publishes first and the config save follows, so either save failure keeps what already ran
async fn apply_theme_update(
    state: &HttpState,
    update: PreparedUpdate,
    caller: CallerIdentity,
) -> Result<(), ThemeError> {
    state
        .theme
        .environment
        .lock()
        .await
        .apply(&EnvironmentBatch {
            changes: update.changes.clone(),
        });
    state
        .theme
        .storage
        .save_config(ReloadedConfig {
            values: update.values,
            baseline: update.baseline,
        })
        .await?;
    state
        .theme
        .storage
        .save_environment_variables(update.changes)
        .await?;
    state
        .theme
        .audit
        .record_theme_update(ThemeAuditEntry {
            before: update.before,
            after: JsonValue::Object(update.theme_data.into_iter().collect()),
            caller,
        })
        .await;
    Ok(())
}

// The admin logo upload: the exact proxy_admin role, the suffix allowlist, the bounded read, then a generated name
pub(crate) async fn upload_logo(
    State(state): State<HttpState>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    request: Request,
) -> Result<Json<LogoUploadResponse>, ThemeError> {
    let caller = ThemeCaller::require(caller)?;
    if caller.user_role.as_deref() != Some(PROXY_ADMIN_ROLE) {
        return Err(ThemeError::UploadForbidden);
    }
    let body = axum::body::to_bytes(request.into_body(), MAX_REQUEST_BYTES)
        .await
        .map_err(|_error| ThemeError::FileTooLarge)?;
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    let upload = decode_logo_upload(content_type, &body)?;
    let extension = lowercase_extension(upload.filename.unwrap_or(""));
    if !ALLOWED_EXTENSIONS.contains(&extension.as_str()) {
        return Err(ThemeError::InvalidFileType);
    }
    if upload.content.len() > MAX_LOGO_BYTES {
        return Err(ThemeError::FileTooLarge);
    }
    let stored = store_logo(&state.theme.uploads, &extension, upload.content).await?;
    let file_path = stored.path_text()?;
    Ok(Json(LogoUploadResponse {
        message: UPLOAD_MESSAGE,
        status: UPLOAD_STATUS,
        file_path,
        filename: stored.filename,
        file_size: upload.content.len(),
    }))
}

#[derive(Debug, Default)]
struct ThemeCaller {
    user_id: Option<String>,
    user_role: Option<String>,
}

impl ThemeCaller {
    fn require(caller: Option<Extension<AuthContext>>) -> Result<Self, ThemeError> {
        let Some(Extension(context)) = caller else {
            return Err(ThemeError::Unauthorized);
        };
        Self::from_principal(&context.principal)
            .map_err(|error| ThemeError::Internal(error.to_string()))
    }

    fn from_principal(principal: &Principal) -> Result<Self, serde_json::Error> {
        let identity = caller_identity(principal)?;
        Ok(Self {
            user_id: identity.user_id,
            user_role: identity.user_role,
        })
    }

    fn audit_identity(&self) -> CallerIdentity {
        CallerIdentity {
            user_id: self.user_id.clone(),
            api_key: None,
            metadata: None,
            team_metadata: None,
        }
    }
}
