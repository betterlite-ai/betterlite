use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server::pass_through_lifecycle::handler::{PassThroughReply, ReplyBody};
use betterlite_server::passthrough_route_factory::ports::{
    AdapterAnswer, AdapterRoute, CompletionAdapter,
};
use betterlite_server::passthrough_route_factory::state::take_passthrough_state;
use betterlite_server::passthrough_route_factory::testing::{Scripted, ScriptedState, StubAdapter};
use betterlite_server::passthrough_route_factory::{
    EndpointCall, EndpointKind, PassThroughEndpoint,
};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyException;
use indexmap::IndexMap;
use serde_json::{Value, json};

use super::fixtures::{
    build_endpoint, build_key, build_request, build_service, failure, headers_json, route_params,
    router_facts,
};
use super::{BODY, Input};

pub(super) async fn chat(input: &Input) -> HelperResult {
    let scripted = Arc::new(Scripted::default());
    {
        let mut state = scripted.state();
        state.router = Some(router_facts(input));
        state.recognized.clone_from(&input.recognized);
        state.adapter = Some(Arc::new(StubAdapter));
        state.answer = AdapterAnswer {
            body: input.answer.clone(),
            hidden_params: None,
        }
    };
    let endpoint = build_endpoint(
        &scripted,
        build_service(input, &scripted),
        route_params(input),
        None,
    );
    let key = build_key(input)?;
    let mut request = build_request(input)?;
    let result = endpoint
        .call(EndpointCall {
            request: &mut request,
            response: Response::new(Body::empty()),
            auth: &key,
            subpath: None,
        })
        .await;
    let (response, error) = match result {
        Ok(response) => (Some(body_json(response).await?), None),
        Err(error) => (None, Some(error_json(&error))),
    };
    Ok(chat_answer(
        &scripted.state(),
        response.as_ref(),
        error.as_ref(),
    ))
}

fn chat_answer(state: &ScriptedState, response: Option<&Value>, error: Option<&Value>) -> Value {
    let (route, mut data) = match state.adapter_called.first() {
        Some((route, data)) => (Some(route_name(*route)), Some(data.clone())),
        None => (None, state.failed.first().map(|(_, data)| data.clone())),
    };
    if let Some(fields) = data.as_mut() {
        fields.insert("adapter_id".to_owned(), json!("adapter-id"));
    }
    let status = state
        .statuses
        .first()
        .map(|(call_id, status)| json!([call_id, status]));
    json!({
        "route": route,
        "data": data,
        "response": response,
        "status": status,
        "error": error,
    })
}

pub(super) async fn route(input: &Input) -> HelperResult {
    let scripted = Arc::new(Scripted::default());
    prepare_route(&scripted, input);
    let ping = input.ping_seconds.map(PingSetting::Seconds);
    let endpoint = build_endpoint(
        &scripted,
        build_service(input, &scripted),
        route_params(input),
        ping,
    );
    if let EndpointKind::Adapter { .. } = &endpoint.kind {
        return Ok(adapter_answer(&scripted));
    }
    let key = build_key(input)?;
    let mut request = build_request(input)?;
    let response = call_url(&endpoint, &mut request, &key, input.subpath.as_deref()).await?;
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    let cleared = take_passthrough_state(request.extensions_mut()).is_none();
    let body = String::from_utf8_lossy(&bytes).into_owned();
    Ok(url_answer(&scripted.state(), status, &body, cleared))
}

fn prepare_route(scripted: &Arc<Scripted>, input: &Input) {
    let mut state = scripted.state();
    let adapter: Arc<dyn CompletionAdapter> = Arc::new(StubAdapter);
    state.adapter = input.adapter_resolves.0.then_some(adapter);
    state.reply = Some(PassThroughReply {
        status: 200,
        headers: IndexMap::new(),
        body: ReplyBody::Bytes(Bytes::from_static(BODY.as_bytes())),
    });
}

async fn call_url(
    endpoint: &PassThroughEndpoint,
    request: &mut Request,
    key: &UserAPIKeyAuth,
    subpath: Option<&str>,
) -> Result<Response, Box<HelperError>> {
    endpoint
        .call(EndpointCall {
            request,
            response: Response::new(Body::empty()),
            auth: key,
            subpath,
        })
        .await
        .map_err(|error| failure("ProxyException", &error.message))
}

fn adapter_answer(scripted: &Arc<Scripted>) -> Value {
    json!({
        "kind": "adapter",
        "installed": !scripted.state().installed.is_empty(),
        "relay": null,
        "ping": null,
        "state_after": null,
        "reply": null,
    })
}

fn url_answer(state: &ScriptedState, status: u16, body: &str, cleared: bool) -> Value {
    let relay = state.relayed.first().map(|(args, incoming)| {
        json!({
            "target": args.target,
            "custom_headers": headers_json(&args.custom_headers),
            "query_params": args.query_params,
            "default_query_params": args.default_query_params,
            "stream": args.stream,
            "custom_body": args.custom_body,
            "body": String::from_utf8_lossy(&incoming.body.bytes).into_owned(),
        })
    });
    let ping = state
        .pings
        .first()
        .cloned()
        .flatten()
        .and_then(|setting| match setting {
            PingSetting::Seconds(seconds) => Some(seconds),
            PingSetting::Text(_) => None,
        });
    json!({
        "kind": "url",
        "installed": false,
        "relay": relay,
        "ping": ping,
        "state_after": cleared,
        "reply": {"status": status, "body": body},
    })
}

async fn body_json(response: Response) -> Result<Value, Box<HelperError>> {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    serde_json::from_slice(&bytes).or_value_error()
}

const fn route_name(route: AdapterRoute) -> &'static str {
    match route {
        AdapterRoute::Direct => "direct",
        AdapterRoute::Router => "router",
        AdapterRoute::RouterDeployment => "router_deployment",
    }
}

fn error_json(error: &ProxyException) -> Value {
    json!({
        "message": error.message,
        "type": error.error_type,
        "param": error.param,
        "code": error.code,
        "headers": error.headers,
    })
}
