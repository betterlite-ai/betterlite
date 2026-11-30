use std::future::{Ready, ready};
use std::io;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header::CONTENT_TYPE};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use betterlite_http::error::HttpError;
use futures_core::Stream;
use futures_util::StreamExt as _;
use futures_util::future::{Either, select};
use serde::Serialize;
use tokio::sync::watch;

use crate::endpoint::ModelEndpoint;
use crate::endpoint::errors::Failure;
use crate::endpoint::route::{POST_ROUTES, ROUTE_PREFIXES, Route, route_of};
use crate::relay::gateway::{GatewaySend, forward};
use crate::relay::sdk::{SdkCalls, call_sdk};
use crate::relay::{RelayReply, ReplyBody, ReplyStream};
use crate::serve::body::{parse_request_body, read_request_body};
use crate::types::JsonObject;

#[derive(Clone)]
pub(crate) enum Dispatch {
    Gateway(Arc<dyn GatewaySend>),
    Sdk(Arc<dyn SdkCalls>),
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) endpoint: Arc<ModelEndpoint>,
    pub(crate) dispatch: Dispatch,
    pub(crate) hard_stop: watch::Receiver<bool>,
}

struct JsonReply<T>(u16, T);

impl<T: Serialize> IntoResponse for JsonReply<T> {
    fn into_response(self) -> Response {
        let code = StatusCode::from_u16(self.0).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (code, Json(self.1)).into_response()
    }
}

#[derive(Serialize)]
struct ModelsReply {
    object: &'static str,
    data: Vec<ModelEntry>,
}

#[derive(Serialize)]
struct ModelEntry {
    id: String,
    object: &'static str,
    created: u64,
    owned_by: &'static str,
}

enum StreamStep {
    Body(Option<Result<Bytes, HttpError>>),
    Stopped,
}

pub(crate) fn build_app(state: AppState) -> Router {
    let mut app = Router::new();
    for prefix in ROUTE_PREFIXES {
        for route in POST_ROUTES {
            let path = format!("{prefix}/{}", route.path());
            app = app.route(&path, post(handle));
        }
        let path = format!("{prefix}/models");
        app = app.route(&path, get(models));
    }
    app.layer(from_fn_with_state(state.clone(), stop_requests))
        .with_state(state)
}

async fn stop_requests(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let mut stopped = state.hard_stop.clone();
    let response = next.run(request);
    let stop = stopped.wait_for(|value| *value);
    tokio::pin!(response, stop);
    match select(response, stop).await {
        Either::Left((answer, _other)) => answer,
        Either::Right((_other, _pending)) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn handle(State(state): State<AppState>, request: Request) -> Response {
    let (parts, incoming) = request.into_parts();
    if !state.endpoint.authorized(&parts.headers) {
        let unauthorized = ModelEndpoint::unauthorized();
        return JsonReply(unauthorized.status, ReplyBody::Error(unauthorized.body)).into_response();
    }
    let body = match request_body(&state.endpoint, incoming).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let Some(route) = route_of(parts.uri.path()) else {
        return missing_route(&state.endpoint);
    };
    dispatch(&state, route, &parts.headers, body).await
}

fn models(State(state): State<AppState>, request: Request) -> Ready<Response> {
    let (parts, _incoming) = request.into_parts();
    let reply = if state.endpoint.authorized(&parts.headers) {
        models_reply(&state)
    } else {
        let unauthorized = ModelEndpoint::unauthorized();
        JsonReply(unauthorized.status, ReplyBody::Error(unauthorized.body)).into_response()
    };
    ready(reply)
}

fn models_reply(state: &AppState) -> Response {
    let mut data = Vec::new();
    if let Some(model) = &state.endpoint.model {
        data.push(ModelEntry {
            id: model.clone(),
            object: "model",
            created: 0,
            owned_by: "litellm",
        });
    }
    JsonReply(
        200,
        ModelsReply {
            object: "list",
            data,
        },
    )
    .into_response()
}

async fn dispatch(
    state: &AppState,
    route: Route,
    headers: &HeaderMap,
    body: JsonObject,
) -> Response {
    let reply = match &state.dispatch {
        Dispatch::Gateway(sender) => {
            forward(
                Arc::clone(&state.endpoint),
                sender.as_ref(),
                route,
                headers,
                body,
            )
            .await
        }
        Dispatch::Sdk(calls) => {
            call_sdk(Arc::clone(&state.endpoint), calls.as_ref(), route, body).await
        }
    };
    match reply {
        RelayReply::Json {
            status,
            body: json_body,
        } => JsonReply(status, json_body).into_response(),
        RelayReply::Stream {
            status,
            headers: reply_headers,
            media_type,
            body: reply_body,
        } => stream_response(
            status,
            &reply_headers,
            media_type,
            reply_body,
            state.hard_stop.clone(),
        ),
    }
}

async fn request_body(
    endpoint: &ModelEndpoint,
    incoming: Body,
) -> Result<JsonObject, Box<Response>> {
    let bytes = match read_request_body(incoming).await {
        Ok(bytes) => bytes,
        Err(read_error) => {
            let status = read_error.status();
            let failure = Failure {
                error_type: read_error.error_type().to_owned(),
                message: read_error.to_string(),
                status: Some(status),
            };
            let reply = endpoint.error(&failure, Some(status));
            let response = JsonReply(reply.status, ReplyBody::Error(reply.body)).into_response();
            return Err(Box::new(response));
        }
    };
    match parse_request_body(&bytes) {
        Ok(body) => Ok(body),
        Err(parse_error) => {
            let failure = Failure {
                error_type: parse_error.error_type().to_owned(),
                message: parse_error.to_string(),
                status: None,
            };
            let reply = endpoint.error(&failure, Some(400));
            let response = JsonReply(reply.status, ReplyBody::Error(reply.body)).into_response();
            Err(Box::new(response))
        }
    }
}

fn missing_route(endpoint: &ModelEndpoint) -> Response {
    let failure = Failure {
        error_type: String::from("HarnessError"),
        message: String::from("the request path matches no harness route"),
        status: Some(404),
    };
    let reply = endpoint.error(&failure, Some(404));
    JsonReply(reply.status, ReplyBody::Error(reply.body)).into_response()
}

fn stream_response(
    status: u16,
    headers: &HeaderMap,
    media_type: Option<&'static str>,
    body: ReplyStream,
    hard_stop: watch::Receiver<bool>,
) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::new(Body::from_stream(stopping_stream(body, hard_stop)));
    *response.status_mut() = code;
    let target = response.headers_mut();
    for (name, value) in headers {
        target.append(name.clone(), value.clone());
    }
    if let Some(kind) = media_type {
        target.insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    }
    response
}

fn stopping_stream(
    body: ReplyStream,
    hard_stop: watch::Receiver<bool>,
) -> impl Stream<Item = Result<Bytes, io::Error>> + Send + 'static {
    async_stream::stream! {
        let mut source = body;
        let mut stopped = hard_stop;
        loop {
            let next = source.next();
            let stop = stopped.wait_for(|value| *value);
            tokio::pin!(next, stop);
            let outcome = match select(next, stop).await {
                Either::Left((chunk, _other)) => StreamStep::Body(chunk),
                Either::Right((_other, _pending)) => StreamStep::Stopped,
            };
            match outcome {
                StreamStep::Body(Some(Ok(bytes))) => yield Ok(bytes),
                StreamStep::Body(Some(Err(error))) => {
                    yield Err(io::Error::other(error));
                    break;
                }
                StreamStep::Body(None) => break,
                StreamStep::Stopped => {
                    yield Err(io::Error::other("the harness endpoint stopped"));
                    break;
                }
            }
        }
    }
}

mod tests;
