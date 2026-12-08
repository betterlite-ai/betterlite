#![cfg(test)]

use std::net::SocketAddr;

use axum::extract::ConnectInfo;
use axum::http::header::HeaderValue;
use axum::http::{HeaderMap, Request, StatusCode, request::Parts};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_mcp::gateway_authorize::reply::{
    ConnectFlowDescription, ConnectFlowState, FlowCookie, FlowCookieDeletion, GatewayReply,
};
use betterlite_mcp::gateway_dcr::oauth_error::{OauthError, OauthErrorCode};
use serde::Deserialize;

use super::{QueryValues, gateway_response, non_empty, redirect_response, request_context};
use crate::mcp::oauth_browser::OauthBrowserError;
use crate::mcp::oauth_browser::tests::support::{
    header_text, json, response_as, response_bytes, response_json, response_text, set_cookies,
};
use crate::mcp::oauth_routes::ports::{FlowBody, FlowReply};
use crate::mcp::oauth_routes::wire::{flow_reply_response, query_parameters};

#[derive(Deserialize)]
struct Description {
    state: String,
    client_origin: String,
}

fn cookie() -> FlowCookie {
    FlowCookie {
        name: "mcp_flow".to_owned(),
        value: "v".to_owned(),
        max_age_seconds: 600,
        path: "/".to_owned(),
        secure: false,
    }
}

fn deletion() -> FlowCookieDeletion {
    FlowCookieDeletion {
        name: "mcp_old".to_owned(),
        path: "/".to_owned(),
        secure: false,
    }
}

fn settings() -> TrustedNetworkSettings {
    TrustedNetworkSettings::default()
}

fn parts(uri: &str, cookie: Option<&str>) -> Parts {
    let mut builder = Request::builder()
        .uri(uri)
        .header("host", "proxy.example.test");
    if let Some(text) = cookie {
        builder = builder.header("cookie", text);
    }
    builder
        .body(())
        .expect("the test request builds")
        .into_parts()
        .0
}

#[test]
fn a_gateway_redirect_is_303_with_its_cookies() {
    let reply = GatewayReply::Redirect {
        location: "https://client.example.test/callback?code=a b".to_owned(),
        set_cookie: Some(Box::new(cookie())),
        delete_cookie: Some(Box::new(deletion())),
    };
    let response = gateway_response(reply);
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        header_text(&response, "location"),
        "https://client.example.test/callback?code=a%20b"
    );
    assert_eq!(
        set_cookies(&response),
        vec![
            "mcp_flow=v; HttpOnly; Max-Age=600; Path=/; SameSite=lax",
            r#"mcp_old=""; expires=Thu, 01 Jan 1970 00:00:00 GMT; HttpOnly; Max-Age=0; Path=/; SameSite=lax"#,
        ]
    );
}

#[tokio::test]
async fn a_gateway_html_reply_is_200_text_html_with_headers_and_cookies() {
    let reply = GatewayReply::Html {
        body: "<p>consent</p>".to_owned(),
        headers: vec![("x-frame-options".to_owned(), "DENY".to_owned())],
        set_cookie: Some(Box::new(cookie())),
        delete_cookie: None,
    };
    let response = gateway_response(reply);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        header_text(&response, "content-type"),
        "text/html; charset=utf-8"
    );
    assert_eq!(header_text(&response, "x-frame-options"), "DENY");
    assert_eq!(
        set_cookies(&response),
        vec!["mcp_flow=v; HttpOnly; Max-Age=600; Path=/; SameSite=lax"]
    );
    assert_eq!(response_text(response).await, "<p>consent</p>");
}

#[tokio::test]
async fn a_gateway_json_reply_describes_the_flow_with_no_cache() {
    let reply = GatewayReply::Json {
        body: Box::new(ConnectFlowDescription {
            state: ConnectFlowState::Unscoped,
            client_origin: "https://client.example.test".to_owned(),
            server_id: None,
            server_name: None,
            connected: None,
        }),
        headers: vec![("cache-control".to_owned(), "no-store".to_owned())],
    };
    let response = gateway_response(reply);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(header_text(&response, "cache-control"), "no-store");
    let body: Description = response_as(response).await;
    assert_eq!(body.state, "unscoped");
    assert_eq!(body.client_origin, "https://client.example.test");
}

#[tokio::test]
async fn a_gateway_error_reply_carries_the_oauth_body_and_no_cache_headers() {
    let reply = GatewayReply::Error(OauthError {
        status: 400,
        error: OauthErrorCode::InvalidClient,
        description: "bad".to_owned(),
    });
    let response = gateway_response(reply);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(header_text(&response, "cache-control"), "no-store");
    assert_eq!(header_text(&response, "pragma"), "no-cache");
    assert_eq!(
        response_json(response).await,
        json(r#"{"error":"invalid_client","error_description":"bad"}"#)
    );
}

#[test]
fn a_flow_json_reply_keeps_its_status_and_headers() {
    let mut headers = HeaderMap::new();
    headers.insert("x-test", HeaderValue::from_static("1"));
    let reply = FlowReply {
        status: StatusCode::CREATED,
        headers,
        body: FlowBody::Json(json(r#"{"client_id":"llm_dcrc_x"}"#)),
    };
    let response = flow_reply_response(reply);
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(header_text(&response, "x-test"), "1");
    assert_eq!(header_text(&response, "content-type"), "application/json");
}

#[tokio::test]
async fn a_flow_redirect_reply_has_an_empty_body() {
    let reply = FlowReply {
        status: StatusCode::FOUND,
        headers: HeaderMap::new(),
        body: FlowBody::Redirect,
    };
    let response = flow_reply_response(reply);
    assert_eq!(response.status(), StatusCode::FOUND);
    assert!(response_bytes(response).await.is_empty());
}

#[test]
fn a_redirect_location_keeps_the_safe_set_and_encodes_the_rest() {
    let response = redirect_response(StatusCode::FOUND, "https://c.example/a b?x=1&y=2#z");
    assert_eq!(
        header_text(&response, "location"),
        "https://c.example/a%20b?x=1&y=2#z"
    );
}

#[test]
fn the_request_base_url_comes_from_the_host_header() {
    let context = request_context(&parts("/callback", None), &settings());
    assert_eq!(context.base_url, "http://proxy.example.test");
}

#[test]
fn the_client_ip_comes_from_the_forwarded_header_of_a_trusted_proxy() {
    let mut request_parts = parts("/callback", None);
    request_parts
        .headers
        .insert("x-forwarded-for", HeaderValue::from_static("203.0.113.9"));
    request_parts
        .extensions
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))));
    let trusted = TrustedNetworkSettings {
        proxy_base_url: String::new(),
        use_x_forwarded_for: true,
        trusted_proxy_ranges: None,
        mcp_trusted_proxy_ranges: Some(vec!["127.0.0.1/32".to_owned()]),
        mcp_xff_num_trusted_hops: None,
    };
    let context = request_context(&request_parts, &trusted);
    assert_eq!(context.snapshot.client_ip.as_deref(), Some("203.0.113.9"));
    assert_eq!(context.base_url, "http://proxy.example.test");
}

#[test]
fn a_request_view_carries_the_path_query_and_cookies() {
    let context = request_context(&parts("/authorize?flow=h", Some("a=1; a=2")), &settings());
    let view = &context.view;
    assert_eq!(view.base_url, "http://proxy.example.test");
    assert_eq!(view.path, "/authorize");
    assert_eq!(view.query.as_deref(), Some("flow=h"));
    assert_eq!(view.cookie("a"), Some("2"));
}

#[test]
fn query_values_report_every_missing_field() {
    let context = request_context(&parts("/authorize?a=1", None), &settings());
    let values = QueryValues::from(query_parameters(context.snapshot.uri.query()));
    assert_eq!(values.text("a"), Some("1"));
    assert_eq!(values.text("b"), None);
    let error = values
        .require(&["a", "b", "c"])
        .expect_err("two of the fields are missing");
    let OauthBrowserError::MissingQuery { fields } = error else {
        panic!("the error names the missing query fields");
    };
    assert_eq!(fields, vec!["b", "c"]);
}

#[test]
fn an_empty_text_is_absent() {
    assert_eq!(non_empty(None), None);
    assert_eq!(non_empty(Some("")), None);
    assert_eq!(non_empty(Some("x")), Some("x"));
}
