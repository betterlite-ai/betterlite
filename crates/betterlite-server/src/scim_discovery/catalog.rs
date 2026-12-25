use betterlite_server_management::scim_records::discovery::Schema;
use serde::Deserialize;

use super::error::DiscoveryError;

const CATALOG_JSON: &str = include_str!("catalog.json");

#[derive(Debug, Deserialize)]
pub(super) struct Catalog {
    pub(super) schemas: Vec<Schema>,
    pub(super) resource_types: Vec<ResourceTypeTemplate>,
}

#[derive(Debug, Deserialize)]
pub(super) struct ResourceTypeTemplate {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) description: String,
    pub(super) endpoint: String,
    pub(super) schema: String,
}

pub(super) fn load() -> Result<Catalog, DiscoveryError> {
    serde_json::from_str(CATALOG_JSON).map_err(|error| {
        tracing::error!(error = %error, "the SCIM discovery catalog is not readable");
        DiscoveryError::Catalog(error)
    })
}
