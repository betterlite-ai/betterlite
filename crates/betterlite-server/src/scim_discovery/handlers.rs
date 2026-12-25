use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, Request};
use axum::response::{IntoResponse as _, Response};
use betterlite_server_management::scim_projections::content_type::set_scim_content_type;
use betterlite_server_management::scim_records::discovery::{
    Feature, ProviderSchemas, ResourceType, ResourceTypeSchemas, ServiceProviderConfig,
};
use betterlite_server_management::scim_records::raw_object::RawObject;
use serde::Serialize;
use serde_json::value::to_raw_value;

use super::catalog::{self, Catalog};
use super::error::DiscoveryError;
use crate::middleware::request_root_paths::get_request_root_path;
use crate::request_host::RequestHost;

const SCIM_BASE_PATH: &str = "/scim/v2";
pub(super) const LIST_RESPONSE_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";

#[derive(Serialize)]
pub(super) struct ListBody<'body, T> {
    pub(super) schemas: [&'static str; 1],
    #[serde(rename = "totalResults")]
    pub(super) total_results: usize,
    #[serde(rename = "Resources")]
    pub(super) resources: &'body [T],
}

pub(super) async fn resource_types(request: Request) -> Result<Response, DiscoveryError> {
    let data = catalog::load()?;
    let base = scim_base_url(&request);
    let records = resource_type_records(&data, &base)?;
    Ok(scim_json(ListBody {
        schemas: [LIST_RESPONSE_SCHEMA],
        total_results: records.len(),
        resources: &records,
    }))
}

pub(super) async fn resource_type(
    Path(resource_type_id): Path<String>,
    request: Request,
) -> Result<Response, DiscoveryError> {
    let data = catalog::load()?;
    let base = scim_base_url(&request);
    let records = resource_type_records(&data, &base)?;
    let Some(found) = records
        .into_iter()
        .find(|record| record.id == resource_type_id)
    else {
        return Err(DiscoveryError::ResourceTypeNotFound(resource_type_id));
    };
    Ok(scim_json(found))
}

pub(super) async fn schema(Path(schema_id): Path<String>) -> Result<Response, DiscoveryError> {
    let data = catalog::load()?;
    let Some(found) = data.schemas.into_iter().find(|entry| entry.id == schema_id) else {
        return Err(DiscoveryError::SchemaNotFound(schema_id));
    };
    Ok(scim_json(found))
}

pub(super) async fn service_provider_config(request: Request) -> Result<Response, DiscoveryError> {
    let location = request_url(&request);
    let config = provider_config(&location)?;
    Ok(scim_json(config))
}

fn provider_config(location: &str) -> Result<ServiceProviderConfig, DiscoveryError> {
    let meta = meta_object(location, "ServiceProviderConfig").map_err(DiscoveryError::Encode)?;
    let unsupported = Feature::default();
    Ok(ServiceProviderConfig {
        schemas: ProviderSchemas::default(),
        patch: Feature {
            supported: true,
            max_operations: None,
            max_payload_size: None,
            max_results: None,
        },
        bulk: unsupported,
        filter: unsupported,
        change_password: unsupported,
        sort: unsupported,
        etag: unsupported,
        authentication_schemes: None,
        meta: Some(meta),
    })
}

fn scim_base_url(request: &Request) -> String {
    let root_path = get_request_root_path(request.extensions(), "");
    let base_url = RequestHost::read(request.uri(), request.headers()).base_url(&root_path);
    let base = base_url.trim_end_matches('/');
    format!("{base}{SCIM_BASE_PATH}")
}

fn request_url(request: &Request) -> String {
    let root_path = get_request_root_path(request.extensions(), "");
    let base_url = RequestHost::read(request.uri(), request.headers()).base_url(&root_path);
    let path = request.uri().path().trim_start_matches('/');
    let mut url = format!("{base_url}{path}");
    if let Some(query) = request.uri().query() {
        url.push('?');
        url.push_str(query);
    }
    url
}

fn resource_type_records(
    data: &Catalog,
    scim_base: &str,
) -> Result<Vec<ResourceType>, DiscoveryError> {
    let mut records = Vec::with_capacity(data.resource_types.len());
    for template in &data.resource_types {
        let location = format!("{scim_base}/ResourceTypes/{}", template.id);
        let meta = meta_object(&location, "ResourceType").map_err(DiscoveryError::Encode)?;
        records.push(ResourceType {
            schemas: ResourceTypeSchemas::default(),
            id: template.id.clone(),
            name: template.name.clone(),
            description: Some(template.description.clone()),
            endpoint: template.endpoint.clone(),
            schema: template.schema.clone(),
            schema_extensions: None,
            meta: Some(meta),
        });
    }
    Ok(records)
}

fn meta_object(location: &str, resource_type: &str) -> Result<RawObject, serde_json::Error> {
    let location_value = to_raw_value(location)?;
    let resource_type_value = to_raw_value(resource_type)?;
    let mut fields = BTreeMap::new();
    fields.insert("location".to_owned(), location_value);
    fields.insert("resourceType".to_owned(), resource_type_value);
    Ok(RawObject(fields))
}

pub(super) fn scim_json<T>(body: T) -> Response
where
    T: Serialize,
{
    let mut response = Json(body).into_response();
    set_scim_content_type(&mut response);
    response
}
