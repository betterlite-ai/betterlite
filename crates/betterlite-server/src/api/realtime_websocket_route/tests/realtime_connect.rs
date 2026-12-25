use axum::http::Method;
use indexmap::IndexMap;

use super::support::{SESSION_CREATED, Setup, harness, object};
use crate::pre_call::route_type::RouteType;

const CONNECT: &str = "/v1/realtime?model=realtime-a&intent=conversation&ignored=x";

// the first offered protocol is echoed, the pre-call gets a POST over the original URL, and only model and intent go upstream
#[tokio::test]
async fn realtime_connect_accepts_with_the_first_protocol_and_runs_the_session() {
    let route = harness(Setup::default());
    route
        .handshake(CONNECT, &[("sec-websocket-protocol", " realtime, second ")])
        .await;
    assert_eq!(
        route.entries(),
        [
            "authorize realtime-a".to_owned(),
            "accept Some(\"realtime\")".to_owned(),
            "pre_call".to_owned(),
            "session".to_owned(),
            format!("send {SESSION_CREATED}"),
            "release budget".to_owned(),
            "release parallel call-1".to_owned(),
        ]
    );
    let pre_calls = route.pre_calls();
    assert_eq!(pre_calls[0].method, Method::POST);
    assert_eq!(pre_calls[0].uri, CONNECT);
    assert_eq!(pre_calls[0].route_type, RouteType::Realtime);
    assert_eq!(pre_calls[0].model.as_deref(), Some("realtime-a"));
    assert_eq!(
        pre_calls[0].data,
        object(
            r#"{"model":"realtime-a","query_params":{"model":"realtime-a","intent":"conversation"}}"#
        )
    );
    let sessions = route.sessions();
    assert_eq!(sessions[0].model, "realtime-a");
    let explicit = IndexMap::from([
        ("model".to_owned(), "realtime-a".to_owned()),
        ("intent".to_owned(), "conversation".to_owned()),
    ]);
    assert_eq!(sessions[0].query_params, explicit);
    assert_eq!(
        sessions[0].data,
        object(
            r#"{"model":"realtime-a","query_params":{"model":"realtime-a","intent":"conversation"},"litellm_call_id":"call-1"}"#
        )
    );
}

// without a protocol header the 101 names no subprotocol
#[tokio::test]
async fn realtime_connect_without_a_protocol_names_none() {
    let route = harness(Setup::default());
    route.handshake(CONNECT, &[]).await;
    assert_eq!(route.entries()[1], "accept None");
}
