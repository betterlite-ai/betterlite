use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_mcp::rest_access::error::RestDetail;
use betterlite_mcp::wire_compat::errors::HttpException;
use serde::Serialize;

use crate::error_body::ModelError;

use super::types::{ToolResponseObject, ToolsBody};

#[derive(Debug, Clone, PartialEq)]
pub struct ToolListReply {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

impl ToolListReply {
    #[must_use]
    pub fn json<T: Serialize>(status: u16, body: &T) -> Self {
        match serde_json::to_string(body) {
            Ok(body) => Self {
                status,
                headers: BTreeMap::new(),
                body,
            },
            Err(_error) => Self::detail(
                500,
                RestDetail::Text("response serialization failed".to_owned()),
            ),
        }
    }

    #[must_use]
    pub fn detail(status: u16, detail: RestDetail) -> Self {
        detail_body(status, &detail)
    }

    #[must_use]
    pub fn exception(exception: HttpException) -> Self {
        let mut reply = Self::detail(exception.status_code, RestDetail::Text(exception.detail));
        reply.headers = exception.headers;
        reply
    }

    // The 200 error-dict shape the multi-server aggregate keeps for internal failures.
    #[must_use]
    pub fn unexpected(message: String) -> Self {
        Self::json(
            200,
            &ToolsBody::<ToolResponseObject> {
                tools: Vec::new(),
                error: Some("unexpected_error".to_owned()),
                message,
            },
        )
    }

    #[must_use]
    pub fn model_error(error: ModelError) -> Self {
        match error {
            ModelError::InvalidFlags(names) => {
                let detail: Vec<FlagIssue> = names
                    .into_iter()
                    .map(|name| FlagIssue {
                        loc: ["query", name],
                        msg: "not a boolean",
                        issue_type: "bool_parsing",
                    })
                    .collect();
                detail_body(422, &detail)
            }
            ModelError::Detail(status, detail) => {
                Self::detail(status.as_u16(), RestDetail::Text(detail))
            }
            ModelError::Unsupported(feature) => Self::detail(
                501,
                RestDetail::Text(format!("betterlite does not support {feature} yet")),
            ),
        }
    }

    #[must_use]
    pub fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let mut builder = Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json");
        for (name, value) in &self.headers {
            let Ok(header_name) = header::HeaderName::from_bytes(name.as_bytes()) else {
                continue;
            };
            let Ok(header_value) = HeaderValue::from_str(value) else {
                continue;
            };
            builder = builder.header(header_name, header_value);
        }
        match builder.body(Body::from(self.body)) {
            Ok(response) => response,
            Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
        }
    }
}

#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}

#[derive(Serialize)]
struct FlagIssue {
    loc: [&'static str; 2],
    msg: &'static str,
    #[serde(rename = "type")]
    issue_type: &'static str,
}

fn detail_body<T: Serialize>(status: u16, detail: &T) -> ToolListReply {
    let body = match serde_json::to_string(&DetailBody { detail }) {
        Ok(body) => body,
        Err(_error) => "{\"detail\":\"response serialization failed\"}".to_owned(),
    };
    ToolListReply {
        status,
        headers: BTreeMap::new(),
        body,
    }
}
