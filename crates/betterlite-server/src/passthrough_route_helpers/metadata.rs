use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_metadata_safety::metadata::MetadataField;
use betterlite_core::api::request_principal_metadata::error::RequestPrincipalMetadataError;
use betterlite_core::api::request_principal_metadata::principal::add_principal_metadata;
use betterlite_core::api::request_principal_metadata::{Metadata, PrincipalFacts};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

#[derive(Debug, thiserror::Error)]
pub enum MetadataError {
    #[error("the authenticated key could not be read as principal facts")]
    Principal(#[source] serde_json::Error),
    #[error(transparent)]
    Write(#[from] RequestPrincipalMetadataError),
    #[error("the litellm_metadata bucket did not survive the write")]
    MissingBucket,
}

// get_passthrough_router_request_metadata: an empty bucket, B1106's key-level facts, and the budget reservation
pub fn router_request_metadata(auth: &UserAPIKeyAuth) -> Result<Metadata, MetadataError> {
    let principal: PrincipalFacts = serde_json::to_value(auth)
        .and_then(serde_json::from_value)
        .map_err(MetadataError::Principal)?;
    let mut data = RequestData::new();
    data.insert(
        MetadataField::LitellmMetadata.as_str().to_owned(),
        Json::Object(IndexMap::new()),
    );
    add_principal_metadata(&mut data, MetadataField::LitellmMetadata, &principal)?;
    match data.shift_remove(MetadataField::LitellmMetadata.as_str()) {
        Some(Json::Object(bucket)) => Ok(bucket),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => Err(MetadataError::MissingBucket),
    }
}
