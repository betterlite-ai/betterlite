#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::Routes;
use super::super::provider::Provider;
use super::super::resources::Resources;
use super::{RowTransport, Session, connection_options, scope};
use crate::app::inference::pre_call::pre_call_step;
use crate::routes::tests::state_for;
use axum::http::{HeaderMap, Request};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::realtime_backend_transport::protocol::client_wants_beta;
use betterlite_core::api::realtime_contracts::cache::RealtimeRequestBodyCache;
use betterlite_core::api::realtime_websocket_route::{Query, Templates};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use secrecy::ExposeSecret as _;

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

// the selected row's realtime_protocol, api_version and azure_ad_token reach the connect params, so an Azure row on beta dials beta with no client beta header
#[tokio::test]
async fn row_transport_reaches_the_connect_params() {
    let source = "model_list:\n  - model_name: voice\n    litellm_params: {model: openai/gpt-realtime, api_key: sk-voice}\n";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    let routes = Routes {
        server: Arc::clone(&state),
        pre_call: pre_call_step(&state),
        templates: Templates::default(),
        bodies: RealtimeRequestBodyCache::default(),
        provider: Provider::build(&state),
    };
    let (parts, ()) = Request::new(()).into_parts();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let session = Session {
        routes: Arc::new(routes),
        resources: Resources::take(&state, key, &parts),
        request: parts,
        query: Query::parse("model=voice"),
        model: "voice".to_owned(),
    };
    let row: RowTransport = serde_json::from_str(
        r#"{"api_base":"https://azure.example","api_version":"2024-10-01-preview","realtime_protocol":"beta","timeout":9,"azure_ad_token":"ad-token"}"#,
    )
    .unwrap();
    let deployment = state.executor.deployments[0].clone();
    let params = session
        .parameters(&Object::new(), &deployment, &row)
        .unwrap();
    assert_eq!(params.realtime_protocol.as_deref(), Some("beta"));
    assert_eq!(params.api_version.as_deref(), Some("2024-10-01-preview"));
    assert_eq!(params.api_base.as_deref(), Some("https://azure.example"));
    assert_eq!(params.timeout, Some(9.0_f64));
    // the Azure branch dials with this token when no api key comes before it
    let token = params.azure_ad_token.as_ref().unwrap();
    assert_eq!(token.expose_secret(), "ad-token");
}
