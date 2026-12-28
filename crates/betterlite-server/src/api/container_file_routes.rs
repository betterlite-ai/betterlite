mod json;
mod response;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::header::ALLOW;
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::{MethodFilter, head, on};
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::api::container_contracts::catalog::{
    ContainerEndpoint, container_endpoints,
};
use betterlite_openai::containers::container_file_http::ContainerFileHttpError;
use betterlite_openai::containers::container_file_http::request::parse_method;
use betterlite_openai::containers::container_file_http::transport::ContainerMethod;
use betterlite_openai::openai_base_config::Object;
use indexmap::IndexMap;

use super::container_file_requests::requests::{ContainerFileRequests, UploadRequest};
use super::fine_tuning_reply::unauthenticated;
use super::vector_file_routes::failure::detail_response;
use super::vector_store_routes::validate_destination;
use crate::auth::auth_identity::AuthContext;
use crate::request_form::{FORM_CONTENT_TYPES, read_form};

pub(crate) struct ContainerFileRoutes {
    pub(crate) catalog: Vec<ContainerEndpoint>,
    pub(crate) requests: ContainerFileRequests,
}

struct Endpoint {
    requests: ContainerFileRequests,
    route_type: String,
    query_names: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum HandlerKind {
    Binary,
    Multipart,
    ContainerId,
    ContainerFile,
    NoParams,
}

fn handler_kind(entry: &ContainerEndpoint) -> HandlerKind {
    let file = entry.path_params == ["container_id", "file_id"];
    if entry.returns_binary && file {
        HandlerKind::Binary
    } else if entry.is_multipart {
        HandlerKind::Multipart
    } else if entry.path_params == ["container_id"] {
        HandlerKind::ContainerId
    } else if file {
        HandlerKind::ContainerFile
    } else {
        HandlerKind::NoParams
    }
}

impl ContainerFileRoutes {
    pub(crate) fn router(self) -> Result<Router, ContainerFileHttpError> {
        let mut router = Router::new();
        for entry in self.catalog {
            let method = match parse_method(&entry.method)? {
                ContainerMethod::Get => MethodFilter::GET,
                ContainerMethod::Delete => MethodFilter::DELETE,
                ContainerMethod::Post => MethodFilter::POST,
            };
            let handlers = match handler_kind(&entry) {
                HandlerKind::Binary => on(method, download),
                HandlerKind::Multipart => on(method, upload),
                HandlerKind::ContainerId | HandlerKind::ContainerFile => on(method, json::handle),
                HandlerKind::NoParams => on(method, |state, parts| {
                    json::handle(state, Path(IndexMap::new()), parts)
                }),
            };
            let endpoint = Arc::new(Endpoint {
                requests: self.requests.clone(),
                route_type: entry.async_name,
                query_names: entry.query_params,
            });
            let routes = handlers.with_state(endpoint);
            router = router
                .route(&format!("/v1{}", entry.path), routes.clone())
                .route(&entry.path, routes);
        }
        Ok(router)
    }

    // Merge only the 405 handlers after key authentication has wrapped the supported methods.
    pub(crate) fn reject_methods(mut router: Router) -> Router {
        let Ok(entries) = container_endpoints() else {
            // The authenticated mount already logged the invalid catalog.
            return router;
        };
        let reject = || async { ([(ALLOW, "GET")], detail_response(405, "Method Not Allowed")) };
        for entry in entries {
            if entry.method.eq_ignore_ascii_case("GET") {
                let methods = head(reject).fallback(reject);
                router = router
                    .route(&format!("/v1{}", entry.path), methods.clone())
                    .route(&entry.path, methods);
            }
        }
        router
    }
}

async fn download(
    State(endpoint): State<Arc<Endpoint>>,
    Path((container, file)): Path<(String, String)>,
    parts: Parts,
) -> Response {
    let Some(caller) = parts.extensions.get::<AuthContext>() else {
        return unauthenticated();
    };
    let result = endpoint
        .requests
        .process_file_content_request(&parts, &container, &file, caller)
        .await;
    response::render(&parts, result)
}

async fn upload(
    State(endpoint): State<Arc<Endpoint>>,
    Path(container): Path<String>,
    parts: Parts,
    request: Request,
) -> Response {
    let Some(caller) = parts.extensions.get::<AuthContext>() else {
        return unauthenticated();
    };
    let form = match read_form(request, FORM_CONTENT_TYPES).await {
        Ok(form) => form,
        Err(error) => return detail_response(400, error.detail()),
    };
    // Only the names are needed to prevent client overrides of the configured provider destination.
    let fields: Object = form
        .items
        .iter()
        .map(|part| {
            let name = part.name.strip_suffix("[]").unwrap_or(&part.name);
            (name.to_owned(), JsonValue::Null)
        })
        .collect();
    if fields.contains_key("file")
        && let Err(response) = validate_destination(&fields)
    {
        return *response;
    }
    let input = UploadRequest {
        route_type: &endpoint.route_type,
        form,
    };
    let result = endpoint
        .requests
        .process_file_upload_request(&parts, &container, caller, &input)
        .await;
    response::render(&parts, result)
}
