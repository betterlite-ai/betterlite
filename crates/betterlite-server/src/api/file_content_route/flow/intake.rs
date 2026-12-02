use std::mem::take;

use betterlite_context::cloud_storage::is_managed_cloud_storage_uri;
use betterlite_core::api::file_content_route::{ContentLifecycleError, ErrorEnvelope};
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_core::api::file_credentials::routing::ModelGrant;
use betterlite_core::api::file_upload_options::error::ResourceKind;
use betterlite_core::api::file_upload_options::managed::{
    MANAGED_FILE_ID_PREFIX, validate_managed_id,
};
use betterlite_core::api::managed_resource_ids::is_base64_encoded_unified_id;
use betterlite_error::proxy_exception::{ProxyException, openai_error_type_for};
use betterlite_models::model_registration::JsonObject;

use super::super::key::ContentKey;
use super::super::state::{Caller, FileContentState};
use super::support::{decision_map, initial_data, pre_call_envelope};
use super::{ContentRequest, Refusal};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::PreCallInput;

// B1021's managed-id requirement runs before the pre-call step, so a rejected id never reaches the hook object
pub(super) async fn prepare<Catalog, Grants>(
    state: &FileContentState<Catalog, Grants>,
    caller: &Caller<'_>,
    request: &ContentRequest<'_>,
) -> Result<JsonObject, Refusal>
where
    Catalog: CredentialCatalog<Error = ProxyException> + Sync,
    Grants: ModelGrant<Catalog, Error = ProxyException> + Sync,
{
    let mut data = initial_data(request.file_id);
    if let Err(error) = validate_managed_id(
        state.require_managed_files,
        Some(request.file_id),
        ResourceKind::File,
        state.managed_files.as_deref(),
        caller.principal,
    )
    .await
    {
        return Err(Refusal {
            data: Box::new(decision_map(&data)),
            envelope: ErrorEnvelope::new(
                error.status(),
                error.to_string(),
                openai_error_type_for(error.status()).to_owned(),
            ),
        });
    }
    let key = ContentKey;
    let input = PreCallInput {
        data: take(&mut data),
        request: request.parts,
        key: &key,
        route_type: RouteType::FileContent,
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    match state.pre_call.pre_call(input).await {
        Ok(output) => Ok(decision_map(&output.data)),
        Err(error) => Err(Refusal {
            data: Box::new(decision_map(&error.data)),
            envelope: pre_call_envelope(&error.failure),
        }),
    }
}

// the two ids the MIT proxy refuses before routing: a unified id has no hook, a raw cloud URI no managed owner
pub(super) fn lifecycle(file_id: &str) -> Option<ContentLifecycleError> {
    if is_base64_encoded_unified_id(file_id, MANAGED_FILE_ID_PREFIX).is_some() {
        return Some(ContentLifecycleError::ManagedHookMissing);
    }
    if is_managed_cloud_storage_uri(file_id) {
        return Some(ContentLifecycleError::RawStorageUri);
    }
    None
}
