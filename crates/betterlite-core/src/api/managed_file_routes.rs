use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_context::cloud_storage::is_managed_cloud_storage_uri;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_models::model_registration::JsonObject;
use futures_util::{Future, FutureExt as _};

use super::batch_create_route::text_of;
use super::file_content_route::{ContentLifecycleError, ErrorEnvelope};
use super::file_credentials::routing::RoutingOutcome;
use super::file_upload_options::error::ResourceKind;
use super::file_upload_options::managed::{MANAGED_FILE_ID_PREFIX, validate_managed_id};
use super::managed_resource_ids::is_base64_encoded_unified_id;
use super::model_credentials::prepare_data_with_credentials;

pub mod provider;
mod tests;

pub fn admit(
    file_id: &str,
    principal: &Principal,
    required: bool,
) -> impl Future<Output = Result<(), ErrorEnvelope>> + Send {
    let validation =
        validate_managed_id(required, Some(file_id), ResourceKind::File, None, principal);
    validation.map(move |result| {
        result.map_err(|error| ErrorEnvelope::new(error.status(), error.to_string()))?;
        let key = principal.source_key.0.as_ref();
        if is_managed_cloud_storage_uri(file_id) && !key.is_some_and(auth_is_proxy_admin) {
            return Err(ErrorEnvelope::new(403, "Raw cloud storage file ids can only be deleted by a proxy admin key. Use the LiteLLM managed file id returned when the file was created.".to_owned()));
        }
        Ok(())
    })
}

#[derive(Debug)]
pub struct Target {
    pub provider: String,
    pub file_id: String,
    pub trusted: Option<TrustedCredentials>,
}

pub fn target(
    data: &mut JsonObject,
    file_id: &str,
    provider: &str,
    routing: &RoutingOutcome,
) -> Result<Target, ErrorEnvelope> {
    if let Some(fields) = &routing.credentials {
        let selected = text_of(fields, "custom_llm_provider").ok_or_else(|| {
            ErrorEnvelope::new(500, "Missing provider in model credentials".to_owned())
        })?;
        let original = routing.original_file_id.as_deref();
        let trusted = prepare_data_with_credentials(data, fields, original, true);
        return Ok(Target {
            provider: selected,
            file_id: text_of(data, "file_id").unwrap_or_else(|| file_id.to_owned()),
            trusted,
        });
    }
    if is_base64_encoded_unified_id(file_id, MANAGED_FILE_ID_PREFIX).is_some() {
        return Err(ContentLifecycleError::ManagedHookMissing.envelope());
    }
    data.shift_remove("file_id");
    Ok(Target {
        provider: provider.to_owned(),
        file_id: file_id.to_owned(),
        trusted: None,
    })
}
