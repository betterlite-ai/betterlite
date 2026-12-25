mod create;
pub mod error;
mod item;
mod list;
mod owners;
pub mod ports;
mod shared;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::routing::{get, post};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::container_router_calls::types::ContainerRouteType;

use self::ports::ContainerOwners;
use super::container_file_requests::ports::{ContainerAccess, RequestProcessing};
use super::vector_file_routes::failure::detail_response;

pub const CONTAINERS_PATH: &str = "/containers";
pub const V1_CONTAINERS_PATH: &str = "/v1/containers";
pub const CONTAINER_PATH: &str = "/containers/{container_id}";
pub const V1_CONTAINER_PATH: &str = "/v1/containers/{container_id}";

const CREATE_ROUTE: &str = ContainerRouteType::Create.name();
const LIST_ROUTE: &str = ContainerRouteType::List.name();
const RETRIEVE_ROUTE: &str = ContainerRouteType::Retrieve.name();
const DELETE_ROUTE: &str = ContainerRouteType::Delete.name();

// B3362's ownership behind two ports and B004's common processing; the routes keep no state of their own
pub struct ContainerRoutes {
    pub access: Arc<dyn ContainerAccess>,
    pub owners: Arc<dyn ContainerOwners>,
    pub processing: Arc<dyn RequestProcessing>,
    pub limits: ApiLimits,
}

// endpoints.py registers each handler at /v1 and at the bare path; axum would hand HEAD to the GET handler, so it answers 405 too
#[must_use]
pub fn router(routes: ContainerRoutes) -> Router {
    // Starlette's 405 names the methods of the first route on the path: create's on the collection, retrieve's on one container
    let collection_only = || async { wrong_method("POST") };
    let one_only = || async { wrong_method("GET") };
    let collection = post(create::create)
        .get(list::list)
        .head(collection_only)
        .fallback(collection_only);
    let one = get(item::item)
        .delete(item::item)
        .head(one_only)
        .fallback(one_only);
    Router::new()
        .route(V1_CONTAINERS_PATH, collection.clone())
        .route(CONTAINERS_PATH, collection)
        .route(V1_CONTAINER_PATH, one.clone())
        .route(CONTAINER_PATH, one)
        .with_state(Arc::new(routes))
}

fn wrong_method(allow: &'static str) -> Response {
    let mut response = detail_response(405, "Method Not Allowed");
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(allow));
    response
}
