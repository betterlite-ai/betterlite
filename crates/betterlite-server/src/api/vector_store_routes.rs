pub(super) mod projection;
mod provider;
mod reply;
mod sdk;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use axum::http::{Method, Uri, header::ALLOW, request::Parts};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{DecodedJson, RequestBodyError};
use betterlite_core::api::vector_store_http_write::service::{ClientSource, WriteTransport};
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::request_body::decode_request_body;

use self::provider::Provider;
use self::sdk::Arguments;
use super::responses_read_routes::error::pre_call_failure;
use super::vector_file_routes::failure::detail_response;
use super::vector_management_read::query::QueryError;
use super::vector_search_routes::{Routes, registry::Stores, search_id};
use crate::mcp::oauth_routes::body_failure;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Operation<'path> {
    Retrieve(&'path str),
    List,
    Update(&'path str),
    Delete(&'path str),
}

impl<'path> Operation<'path> {
    // Match after decoding, since search shares the wildcard and accepts slashes inside its id.
    pub(crate) fn resolve(path: &'path str, method: &str) -> Option<Self> {
        let route = path.strip_prefix("/v1").unwrap_or(path);
        if route == "/vector_stores" {
            return (method == "GET").then_some(Self::List);
        }
        let id = route.strip_prefix("/vector_stores/")?;
        if id.is_empty() || id.contains('/') {
            return None;
        }
        match method {
            "GET" => Some(Self::Retrieve(id)),
            "POST" => Some(Self::Update(id)),
            "DELETE" => Some(Self::Delete(id)),
            _ => None,
        }
    }

    async fn data(
        self,
        stores: &Stores,
        key: &UserAPIKeyAuth,
        parts: &Parts,
        body: &[u8],
    ) -> Result<(RouteType, Object), Box<Response>> {
        let (id, route, mut data) = match self {
            Self::List => {
                return list(&parts.uri)
                    .map(|data| (RouteType::VectorStoreList, data))
                    .map_err(|error| Box::new(error.into_response()));
            }
            Self::Retrieve(id) => (id, RouteType::VectorStoreRetrieve, Object::new()),
            Self::Delete(id) => (id, RouteType::VectorStoreDelete, Object::new()),
            Self::Update(id) => {
                let data = update(body).map_err(|error| Box::new(body_failure(&error)))?;
                validate_destination(&data)?;
                (id, RouteType::VectorStoreUpdate, data)
            }
        };
        // A body id (even null) selects the SDK target, while the path still selects the access check.
        data.entry("vector_store_id")
            .or_insert_with(|| JsonValue::from(id));
        stores.overlay(&mut data, id, Some(key)).await?;
        Ok((route, data))
    }
}

fn update(body: &[u8]) -> Result<Object, RequestBodyError> {
    match decode_request_body(body, &ApiLimits::default())? {
        DecodedJson::Parsed { body: fields, .. } => Ok(fields.into_iter().collect()),
        DecodedJson::Unreadable(_) => Err(RequestBodyError::InvalidJson),
    }
}

fn list(uri: &Uri) -> Result<Object, QueryError> {
    let mut fields: BTreeMap<_, _> =
        form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let mut data = Object::new();
    for cursor in ["after", "before"] {
        if let Some(value) = fields.remove(cursor) {
            data.insert(cursor.to_owned(), JsonValue::String(value));
        }
    }
    let limit = fields
        .get("limit")
        .map_or(Ok(20_i64), |raw| raw.trim().parse())
        .map_err(|source| QueryError::NotAnInteger {
            name: "limit",
            source,
        })?;
    let order = fields.remove("order").unwrap_or_else(|| "desc".to_owned());
    data.insert("limit".to_owned(), JsonValue::from(limit));
    data.insert("order".to_owned(), JsonValue::String(order));
    Ok(data)
}

pub(super) struct Call<'request> {
    pub(super) state: &'request Routes,
    pub(super) stores: &'request Stores,
    pub(super) key: &'request UserAPIKeyAuth,
    pub(super) request: &'request Parts,
}

impl Call<'_> {
    pub(super) async fn run<Source>(
        &self,
        operation: Operation<'_>,
        body: &[u8],
        source: Source,
    ) -> Response
    where
        Source: ClientSource<Client: WriteTransport>,
    {
        let (route_type, data) = match operation
            .data(self.stores, self.key, self.request, body)
            .await
        {
            Ok(pair) => pair,
            Err(response) => return *response,
        };
        let input = PreCallInput {
            request: self.request,
            key: self.key,
            data,
            route_type,
            version: self.state.version.as_deref(),
            model: None,
            skip_guardrails: false,
        };
        let mut prepared = match self.state.step.pre_call(input).await {
            Ok(output) => output,
            Err(error) => return pre_call_failure(error),
        };
        let args = match Arguments::parse(self, &prepared.data) {
            Ok(args) => args,
            Err(response) => return *response,
        };
        let logging = Mutex::new(prepared.logging);
        let provider = Provider {
            server: &self.state.server,
            source,
        };
        let result = Box::pin(args.invoke(&provider, operation, &logging)).await;
        prepared.logging = logging.into_inner().unwrap_or_else(PoisonError::into_inner);
        reply::respond(self, route_type, &prepared, result)
    }
}

pub(super) fn validate_destination(data: &Object) -> Result<(), Box<Response>> {
    // The registry and deployment must control the destination and Vertex credential selection.
    if let Some(field) = [
        "api_base",
        "base_url",
        "extra_headers",
        "mock_response",
        "vertex_credentials",
        "vertex_ai_credentials",
        "vertex_project",
        "vertex_ai_project",
        "vertex_location",
        "vertex_ai_location",
    ]
    .into_iter()
    .find(|field| data.contains_key(*field))
    {
        return Err(Box::new(detail_response(
            400,
            &format!("{field} is reserved for server configuration"),
        )));
    }
    Ok(())
}

// The shared wildcard must report a method mismatch before route admission or authentication.
pub(crate) fn search_method_error(path: &str, method: &Method) -> Option<Response> {
    if method == Method::POST || search_id(path).is_none() {
        return None;
    }
    let response = detail_response(405, "Method Not Allowed");
    Some(([(ALLOW, "POST")], response).into_response())
}
