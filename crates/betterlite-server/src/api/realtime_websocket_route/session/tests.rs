#![cfg(test)]

use super::super::attempt::connection_options;
use super::scope;
use axum::http::HeaderMap;
use betterlite_core::api::realtime_backend_transport::protocol::client_wants_beta;
use betterlite_models::decisions::Json;

#[test]
fn connection_inputs() {
    let mut headers = HeaderMap::new();
    headers.insert("openai-beta", "realtime=v1".parse().unwrap());
    assert!(client_wants_beta(&scope(&headers)));
    let data = serde_json::from_str(r#"{"model":"a","guardrails":["first","second"],"api_base":"http://localhost","timeout":8,"user":"me"}"#).unwrap();
    let options = connection_options(&data).unwrap();
    assert_eq!(options.api_base.as_deref(), Some("http://localhost"));
    assert_eq!(options.user.as_deref(), Some("me"));
    assert_eq!(options.timeout, Some(8.0_f64));
    assert_eq!(
        options.guardrails,
        Some(Json::List(vec![
            Json::Text("first".to_owned()),
            Json::Text("second".to_owned())
        ]))
    );
}
