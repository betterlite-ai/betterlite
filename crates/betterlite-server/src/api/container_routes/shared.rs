use axum::Json;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};

use super::ContainerRoutes;
use super::error::ContainerRouteError;
use crate::api::container_file_requests::{
    ContainerProcessingBody, ContainerProcessingReply, ContainerRequestData, RequestFailure,
};
use crate::auth::auth_identity::AuthContext;

// one call into the common processing: the request, the caller and the data the route built
#[derive(Clone, Copy)]
pub(super) struct Guarded<'call> {
    pub(super) routes: &'call ContainerRoutes,
    pub(super) request: &'call Parts,
    pub(super) caller: &'call AuthContext,
    pub(super) data: &'call ContainerRequestData,
}

impl Guarded<'_> {
    // the try block around base_process_llm_request: any failure reaches _handle_llm_api_exception once
    pub(super) async fn process(
        self,
        route_type: &str,
    ) -> Result<ContainerProcessingReply, ContainerRouteError> {
        let processing = &self.routes.processing;
        let failure = match processing
            .process(self.request, self.data, route_type, self.caller)
            .await
        {
            Ok(reply) => return Ok(reply),
            Err(failure) => RequestFailure::from(failure),
        };
        Err(self.raise(failure).await)
    }

    pub(super) async fn raise(self, failure: RequestFailure) -> ContainerRouteError {
        let mapped = self
            .routes
            .processing
            .handle_exception(self.request, failure, self.caller, self.data)
            .await;
        ContainerRouteError::Processing(Box::new(mapped))
    }
}

// HTTP 200 with the reply as it came back and the headers the common processing set
pub(super) fn success(headers: HeaderMap, body: ContainerProcessingBody) -> Response {
    let mut response = match body {
        ContainerProcessingBody::Json(object) => Json(object).into_response(),
        ContainerProcessingBody::Bytes(bytes) => bytes.into_response(),
    };
    response.headers_mut().extend(headers);
    response
}
