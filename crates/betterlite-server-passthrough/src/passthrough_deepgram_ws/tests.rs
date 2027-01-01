#![cfg(test)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use tower::ServiceExt as _;

use super::{DeepgramDeps, ModelAuth, ModelSocketAuth, deepgram_listen_route, deepgram_router};
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_openai_routes::socket::{RouteSocket, SocketServePort, WebSocketRelayPort};
use crate::passthrough_openai_routes::testing::{ScriptedSocket, SocketEvent};
use crate::passthrough_openai_routes::tests::testing::{
    RecordingRelay, RecordingServe, credentials, user_key,
};

const MISSING_KEY: &str =
    "Required 'DEEPGRAM_API_KEY' in environment to make pass-through calls to Deepgram.";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct StaticModelAuth {
    key: Option<UserAPIKeyAuth>,
    models: Mutex<Vec<String>>,
}

impl StaticModelAuth {
    fn new(key: Option<UserAPIKeyAuth>) -> Self {
        Self {
            key,
            models: Mutex::new(Vec::new()),
        }
    }

    fn models(&self) -> Vec<String> {
        lock(&self.models).clone()
    }
}

#[async_trait]
impl ModelSocketAuth for StaticModelAuth {
    async fn authenticate(&self, _socket: &dyn RouteSocket, model: &str) -> ModelAuth {
        lock(&self.models).push(model.to_owned());
        self.key.as_ref().map_or(ModelAuth::Closed, |key| {
            ModelAuth::Key(Box::new(key.clone()))
        })
    }
}

fn catalog(names: &[&str]) -> Arc<ModelCatalog> {
    let entries: Vec<String> = names
        .iter()
        .map(|name| {
            format!("{name:?}: {{\"litellm_provider\": \"deepgram\", \"input_cost_per_second\": 0.0001}}")
        })
        .collect();
    let json = format!("{{{}}}", entries.join(", "));
    Arc::new(
        ModelCatalog::parse(json.as_bytes(), UnknownFields::Warn).expect("the test catalog parses"),
    )
}

fn relay() -> Arc<RecordingRelay> {
    Arc::new(RecordingRelay::new())
}

fn deps(
    environment: &[(&str, &str)],
    auth: Arc<StaticModelAuth>,
    relay: Arc<RecordingRelay>,
    catalog: Arc<ModelCatalog>,
    sockets: Arc<dyn SocketServePort>,
) -> DeepgramDeps {
    let auth_port: Arc<dyn ModelSocketAuth> = auth;
    let relay_port: Arc<dyn WebSocketRelayPort> = relay;
    DeepgramDeps {
        sockets,
        auth: auth_port,
        relay: relay_port,
        credentials: Arc::new(SharedEndpointRouter::from(credentials(environment))),
        catalog,
    }
}

fn unserved() -> Arc<RecordingServe> {
    Arc::new(RecordingServe::new(Arc::new(ScriptedSocket::new(
        "/deepgram/listen",
        "",
        None,
    ))))
}

#[tokio::test]
async fn deepgram_route_relays_a_priced_target() {
    let socket = Arc::new(ScriptedSocket::new(
        "/deepgram/v1/listen",
        "model=nova-3",
        None,
    ));
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(
        &[("DEEPGRAM_API_KEY", "dg-test")],
        auth,
        Arc::clone(&relay),
        catalog(&["deepgram/streaming/nova-3"]),
        sockets,
    );
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    assert_eq!(socket.events(), vec![SocketEvent::Accepted(None)]);
    let calls = relay.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].target,
        "wss://api.deepgram.com/v1/listen?model=nova-3"
    );
    assert_eq!(
        calls[0]
            .custom_headers
            .get("Authorization")
            .map(String::as_str),
        Some("Token dg-test")
    );
    assert!(!calls[0].forward_headers);
    assert_eq!(calls[0].endpoint.as_deref(), Some("/deepgram/v1/listen"));
    assert!(!calls[0].accept_websocket);
}

#[tokio::test]
async fn deepgram_route_authenticates_with_the_requested_model() {
    let socket = Arc::new(ScriptedSocket::new(
        "/deepgram/listen",
        "model=nova-2&model=nova-3",
        None,
    ));
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(
        &[("DEEPGRAM_API_KEY", "dg-test")],
        Arc::clone(&auth),
        Arc::clone(&relay),
        catalog(&["deepgram/streaming/nova-2"]),
        sockets,
    );
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    assert_eq!(auth.models(), vec!["nova-2".to_owned()]);
    assert_eq!(
        relay.calls()[0].target,
        "wss://api.deepgram.com/v1/listen?model=nova-2"
    );
}

#[tokio::test]
async fn deepgram_route_missing_key_closes_1011_without_accept() {
    let socket = Arc::new(ScriptedSocket::new("/deepgram/listen", "", None));
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(&[], auth, Arc::clone(&relay), catalog(&[]), sockets);
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    assert_eq!(
        socket.events(),
        vec![SocketEvent::Closed {
            code: 1011,
            reason: MISSING_KEY.to_owned(),
        }]
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn deepgram_route_callback_params_close_1008_after_accept() {
    let socket = Arc::new(ScriptedSocket::new(
        "/deepgram/listen",
        "model=nova-3&callback=https%3A%2F%2Fexample.com",
        None,
    ));
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(
        &[("DEEPGRAM_API_KEY", "dg-test")],
        auth,
        Arc::clone(&relay),
        catalog(&["deepgram/streaming/nova-3"]),
        sockets,
    );
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    let events = socket.events();
    assert_eq!(events[0], SocketEvent::Accepted(None));
    assert_eq!(
        events[1],
        SocketEvent::Closed {
            code: 1008,
            reason:
                "Deepgram callback delivery is not supported through the proxy: remove callback"
                    .to_owned(),
        }
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn deepgram_route_unpriced_target_closes_1008() {
    let socket = Arc::new(ScriptedSocket::new("/deepgram/listen", "", None));
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(
        &[("DEEPGRAM_API_KEY", "dg-test")],
        auth,
        Arc::clone(&relay),
        catalog(&[]),
        sockets,
    );
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    let events = socket.events();
    assert_eq!(events[0], SocketEvent::Accepted(None));
    assert_eq!(
        events[1],
        SocketEvent::Closed {
            code: 1008,
            reason: "No streaming price for 'deepgram/streaming/nova-3': add it to the model cost map to enable it"
                .to_owned(),
        }
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn deepgram_route_auth_closed_returns_without_events() {
    let socket = Arc::new(ScriptedSocket::new("/deepgram/listen", "", None));
    let auth = Arc::new(StaticModelAuth::new(None));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(
        &[("DEEPGRAM_API_KEY", "dg-test")],
        auth,
        Arc::clone(&relay),
        catalog(&[]),
        sockets,
    );
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    assert!(socket.events().is_empty());
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn deepgram_route_accepts_the_negotiated_subprotocol() {
    let socket = Arc::new(ScriptedSocket::new(
        "/deepgram/listen",
        "",
        Some("realtime"),
    ));
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(
        &[("DEEPGRAM_API_KEY", "dg-test")],
        auth,
        relay,
        catalog(&["deepgram/streaming/nova-3"]),
        sockets,
    );
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    assert_eq!(
        socket.events(),
        vec![SocketEvent::Accepted(Some("realtime".to_owned()))]
    );
}

#[tokio::test]
async fn deepgram_route_invalid_api_base_closes_1011() {
    let socket = Arc::new(ScriptedSocket::new("/deepgram/listen", "", None));
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let sockets = unserved();
    let deps = deps(
        &[
            ("DEEPGRAM_API_KEY", "dg-test"),
            ("DEEPGRAM_API_BASE", "not a url"),
        ],
        auth,
        Arc::clone(&relay),
        catalog(&[]),
        sockets,
    );
    let socket_handle = Arc::clone(&socket);
    deepgram_listen_route(socket_handle, &deps).await;
    let events = socket.events();
    assert_eq!(events[0], SocketEvent::Accepted(None));
    assert_eq!(
        events[1],
        SocketEvent::Closed {
            code: 1011,
            reason: "the Deepgram listen target could not be built".to_owned(),
        }
    );
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn deepgram_router_serves_both_paths_with_route_auth() {
    let socket = Arc::new(ScriptedSocket::new(
        "/deepgram/v1/listen",
        "model=nova-3",
        None,
    ));
    let serve = Arc::new(RecordingServe::new(Arc::clone(&socket)));
    let serve_handle = Arc::clone(&serve);
    let sockets: Arc<dyn SocketServePort> = serve_handle;
    let auth = Arc::new(StaticModelAuth::new(Some(
        user_key().expect("the test key builds"),
    )));
    let relay = relay();
    let deps = deps(
        &[("DEEPGRAM_API_KEY", "dg-test")],
        auth,
        Arc::clone(&relay),
        catalog(&["deepgram/streaming/nova-3"]),
        sockets,
    );
    let router: Router = deepgram_router(Arc::new(deps));
    let response = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/deepgram/v1/listen?model=nova-3")
                .body(Body::empty())
                .expect("the test request builds"),
        )
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let seen = serve.seen();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].authenticated);
    assert_eq!(relay.calls().len(), 1);
}
