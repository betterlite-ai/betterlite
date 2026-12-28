use axum::Json;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};

use crate::api::container_file_requests::{
    ContainerFileDownload, ContainerFileRequestError, ContainerProcessingBody,
    ContainerProcessingReply,
};
use crate::api::vector_file_routes::failure::{detail_response, exception_response};

impl IntoResponse for ContainerFileRequestError {
    fn into_response(self) -> Response {
        match self {
            Self::AccessDenied(_) => detail_response(403, "Forbidden"),
            Self::Form(error) => detail_response(400, &error.to_string()),
            Self::MissingFileField => detail_response(400, &self.to_string()),
            Self::Processing(exception) => exception_response(&exception),
        }
    }
}

impl IntoResponse for ContainerFileDownload {
    fn into_response(self) -> Response {
        let media = if self.content_type.starts_with("text/") {
            format!("{}; charset=utf-8", self.content_type)
        } else {
            self.content_type.to_owned()
        };
        (self.headers, [(CONTENT_TYPE, media)], self.bytes).into_response()
    }
}

impl IntoResponse for ContainerProcessingReply {
    fn into_response(self) -> Response {
        match self.body {
            ContainerProcessingBody::Json(object) => (self.headers, Json(object)).into_response(),
            ContainerProcessingBody::Bytes(bytes) => (self.headers, bytes).into_response(),
        }
    }
}
