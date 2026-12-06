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
const LIST_RESPONSE_SCHEMA: &str = "urn:ietf:params:scim:api:messages:2.0:ListResponse";

#[derive(Serialize)]
struct ListBody<'body, T> {
    schemas: [&'static str; 1],
    #[serde(rename = "totalResults")]
    total_results: usize,
    #[serde(rename = "Resources")]
    resources: &'body [T],
}

pub(super) async fn resource_types(request: Request) -> Result<Response, DiscoveryError> {
    let data = catalog::load()?;
    let base = scim_base_url(&request);
    let records = resource_type_records(&data, &base)?;
    Ok(scim_json(list_body(&records)))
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

pub(super) async fn schemas() -> Result<Response, DiscoveryError> {
    let data = catalog::load()?;
    Ok(scim_json(list_body(&data.schemas)))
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
    let meta = meta_object(&location, "ServiceProviderConfig").map_err(DiscoveryError::Encode)?;
    let config = ServiceProviderConfig {
        schemas: ProviderSchemas::default(),
        patch: Feature {
            supported: true,
            max_operations: None,
            max_payload_size: None,
            max_results: None,
        },
        bulk: Feature::default(),
        filter: Feature::default(),
        change_password: Feature::default(),
        sort: Feature::default(),
        etag: Feature::default(),
        authentication_schemes: None,
        meta: Some(meta),
    };
    Ok(scim_json(config))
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

const fn list_body<T>(resources: &[T]) -> ListBody<'_, T> {
    ListBody {
        schemas: [LIST_RESPONSE_SCHEMA],
        total_results: resources.len(),
        resources,
    }
}

fn scim_json<T>(body: T) -> Response
where
    T: Serialize,
{
    let mut response = Json(body).into_response();
    set_scim_content_type(&mut response);
    response
}
