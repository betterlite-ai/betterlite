#![cfg(test)]

use super::Faults;
use betterlite_server_mcp::mcp::dcr_flows::{CredentialSource, FaultRenderer as _, UpstreamReply};
use betterlite_server_mcp::mcp::oauth_routes::ports::FlowBody;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::auth_flows::UpstreamForm as _;
use betterlite_server_mcp::mcp::dcr_flows::UpstreamHttp as _;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::UpstreamOauthClient;
use crate::routes::tests::{empty_config, state_for};
use crate::shared_ports::tests::support::refused_port;

type Seen = Arc<Mutex<Vec<(HeaderMap, String)>>>;

const REGISTRATION: &str = r#"{"client_name":"cli","redirect_uris":["http://127.0.0.1/cb"]}"#;
const REGISTERED: &str = r#"{"client_id":"registered"}"#;

async fn record(
    State(seen): State<Seen>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, [(HeaderName, &'static str); 1], &'static str) {
    seen.lock().unwrap().push((headers, body));
    (
        StatusCode::CREATED,
        [(CONTENT_TYPE, "application/json")],
        REGISTERED,
    )
}

async fn upstream(tasks: &mut JoinSet<()>, seen: &Seen) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/upstream", post(record))
        .with_state(Arc::clone(seen));
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    format!("http://{address}/upstream")
}

fn oauth_client() -> UpstreamOauthClient {
    UpstreamOauthClient {
        client: state_for(&empty_config()).shared.http.clone(),
        deadline: Duration::from_secs(5),
    }
}

#[tokio::test]
async fn post_json_sends_the_json_headers_and_reads_the_reply() {
    let seen = Seen::default();
    let mut tasks = JoinSet::new();
    let url = upstream(&mut tasks, &seen).await;
    let registration: Json = serde_json::from_str(REGISTRATION).unwrap();
    let reply = oauth_client().post_json(&url, &registration).await.unwrap();
    assert_eq!(reply.status, 201);
    assert_eq!(reply.body, REGISTERED);
    assert_eq!(reply.content_type.as_deref(), Some("application/json"));
    let requests = seen.lock().unwrap();
    let (received, sent) = &requests[0];
    assert_eq!(received[CONTENT_TYPE], "application/json");
    assert_eq!(received[ACCEPT], "application/json");
    assert_eq!(sent, REGISTRATION);
}

#[tokio::test]
async fn post_form_sends_the_given_headers_and_an_encoded_form() {
    let seen = Seen::default();
    let mut tasks = JoinSet::new();
    let url = upstream(&mut tasks, &seen).await;
    let auth = [(
        "Authorization".to_owned(),
        SecretString::from("Basic Y2xpZW50OnNlY3JldA=="),
    )];
    let form = [
        (
            "grant_type".to_owned(),
            SecretString::from("authorization_code"),
        ),
        ("code".to_owned(), SecretString::from("a b&c")),
    ];
    let reply = oauth_client().post_form(&url, &auth, &form).await.unwrap();
    assert_eq!(reply.status, 201);
    assert_eq!(reply.body, REGISTERED);
    let requests = seen.lock().unwrap();
    let (received, sent) = &requests[0];
    assert_eq!(received[CONTENT_TYPE], "application/x-www-form-urlencoded");
    assert_eq!(received[AUTHORIZATION], "Basic Y2xpZW50OnNlY3JldA==");
    assert_eq!(sent, "grant_type=authorization_code&code=a+b%26c");
}

#[tokio::test]
async fn a_refused_connection_is_a_transport_failure() {
    let refused = refused_port();
    let url = format!("http://{}/upstream", refused.address);
    let registration: Json = serde_json::from_str(REGISTRATION).unwrap();
    let client = oauth_client();
    client.post_json(&url, &registration).await.unwrap_err();
    client.post_form(&url, &[], &[]).await.unwrap_err();
}

#[test]
fn credential_source_decides_whose_client_was_rejected() {
    let reply = UpstreamReply {
        status: 401,
        body:
            r#"{"error":"invalid_client","error_description":"expired","error_uri":"https://idp"}"#
                .to_owned(),
        content_type: None,
    };
    let gateway = Faults.token_rejection(&reply, CredentialSource::GatewayStored, "docs");
    assert_eq!(gateway.reply.status, StatusCode::BAD_GATEWAY);
    assert!(!gateway.invalid_grant);
    let caller = Faults.token_rejection(&reply, CredentialSource::CallerSupplied, "docs");
    assert_eq!(caller.reply.status, StatusCode::UNAUTHORIZED);
    assert!(!caller.invalid_grant);
    assert_eq!(caller.reply.headers["cache-control"], "no-store");
    assert_eq!(caller.reply.headers["pragma"], "no-cache");
    let FlowBody::Json(body) = caller.reply.body else {
        panic!("missing rejection body");
    };
    assert_eq!(body, serde_json::from_str::<Json>(&reply.body).unwrap());
    assert_eq!(
        Faults.dcr_rejection(&reply, "docs"),
        (400, Json::Text("invalid_client: expired".to_owned()))
    );
}

#[test]
fn bridge_refresh_distinguishes_invalid_grants_from_protocol_errors() {
    let rejected = UpstreamReply {
        status: 400,
        body: r#"{"error":"invalid_grant"}"#.to_owned(),
        content_type: None,
    };
    let outcome = Faults.token_rejection(&rejected, CredentialSource::GatewayStored, "docs");
    assert!(outcome.invalid_grant);
    assert_eq!(outcome.reply.status, StatusCode::BAD_REQUEST);
    let reply = Faults.protocol_fault("missing token");
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    let FlowBody::Json(body) = reply.body else {
        panic!("missing protocol fault");
    };
    let expected = r#"{"error":"server_error","error_description":"missing token"}"#;
    assert_eq!(body, serde_json::from_str::<Json>(expected).unwrap());
}

use crate::app::mcp::state::McpState;
use betterlite_server_mcp::mcp::oauth_routes::ports::{OauthFlows as _, RequestParts, ResolveArgs};

#[derive(serde::Deserialize)]
struct Registration {
    redirect_uris: Vec<String>,
}

#[tokio::test]
async fn upstream_callback_includes_the_server_root() {
    let seen = Seen::default();
    let mut tasks = JoinSet::new();
    let url = upstream(&mut tasks, &seen).await;
    let input = format!(
        r#"{{"server_id":"docs","name":"Docs","transport":"http","auth_type":"true_passthrough","authorization_url":"https://idp.test/authorize","registration_url":"{url}"}}"#
    );
    let server = serde_json::from_str(&input).unwrap();
    let mut config = empty_config();
    config.sections.request_root_paths.server_root_path = "/edge".to_owned();
    let state = state_for(&config);
    let area = McpState::shared(&state);
    let request = RequestParts {
        method: "GET".to_owned(),
        uri: "https://gateway.test/authorize".parse().unwrap(),
        headers: HeaderMap::new(),
        client_ip: None,
    };
    let args = ResolveArgs {
        request: &request,
        server: &server,
        redirect_uri: "http://127.0.0.1:8080/cb",
        code_challenge: Some("challenge"),
        code_challenge_method: Some("S256"),
    };
    let resolved = area.oauth.flows.resolve_ephemeral_dcr_client(args).await;
    assert_eq!(resolved.unwrap().unwrap().client_id, "registered");
    let requests = seen.lock().unwrap();
    let sent: Registration = serde_json::from_str(&requests.first().unwrap().1).unwrap();
    assert_eq!(sent.redirect_uris, ["https://gateway.test/edge/callback"]);
}
