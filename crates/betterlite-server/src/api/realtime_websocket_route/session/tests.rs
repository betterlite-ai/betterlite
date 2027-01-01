#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::Routes;
use super::super::provider::Provider;
use super::super::resources::Resources;
use super::{RowTransport, Session, connection_options, scope};
use crate::app::inference::pre_call::pre_call_step;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use axum::http::{HeaderMap, Request};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::realtime_backend_transport::protocol::client_wants_beta;
use betterlite_core::api::realtime_contracts::cache::RealtimeRequestBodyCache;
use betterlite_core::api::realtime_websocket_route::{Query, Templates};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rstest::rstest;
use secrecy::ExposeSecret as _;

const DEFAULT_TOKEN: &str =
    "router_settings:\n  default_litellm_params: {azure_ad_token: default-token}\n";
const DEFAULT_TRANSPORT: &str = "router_settings:\n  default_litellm_params: {azure_ad_token: default-token, realtime_protocol: GA, api_version: 2025-04-01-preview}\n";
const ROW_TRANSPORT: &str = r#"{"azure_ad_token":"row-token","realtime_protocol":"beta"}"#;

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

fn loaded(source: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    state_for(&config)
}

fn session_over(state: &Arc<ServerState>) -> Session {
    let routes = Routes {
        server: Arc::clone(state),
        pre_call: pre_call_step(state),
        templates: Templates::default(),
        bodies: RealtimeRequestBodyCache::default(),
        provider: Provider::build(state),
    };
    let (parts, ()) = Request::new(()).into_parts();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    Session {
        routes: Arc::new(routes),
        resources: Resources::take(state, key, &parts),
        request: parts,
        query: Query::parse("model=voice"),
        model: "voice".to_owned(),
    }
}

// the selected row's realtime_protocol, api_version and azure_ad_token reach the connect params, so an Azure row on beta dials beta with no client beta header
#[tokio::test]
async fn row_transport_reaches_the_connect_params() {
    let state = loaded(
        "model_list:\n  - model_name: voice\n    litellm_params: {model: openai/gpt-realtime, api_key: sk-voice}\n",
    );
    let session = session_over(&state);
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

// _arealtime reads {**row, **kwargs} after the pick, so an Azure row with no key dials with what the router's defaults put in the kwargs over the row's own; the loader takes none of these keys on a row, so the live entry gets them
#[rstest]
#[case::row("", ROW_TRANSPORT, ["row-token", "beta", "2024-10-01-preview"])]
#[case::router_default(DEFAULT_TOKEN, r#"{"realtime_protocol":"beta"}"#, ["default-token", "beta", "2024-10-01-preview"])]
#[case::default_over_row(DEFAULT_TOKEN, ROW_TRANSPORT, ["default-token", "beta", "2024-10-01-preview"])]
#[case::default_transport(DEFAULT_TRANSPORT, ROW_TRANSPORT, ["default-token", "GA", "2025-04-01-preview"])]
#[tokio::test]
async fn azure_transport_reaches_the_connect_through_the_pick(
    #[case] settings: &str,
    #[case] live: &str,
    #[case] expected: [&str; 3],
) {
    let state = loaded(&format!(
        "{settings}model_list:\n  - model_name: voice\n    litellm_params: {{model: azure/gpt-realtime, api_base: 'https://azure.example', api_version: 2024-10-01-preview}}\n"
    ));
    let mut parts = RouterParts::from_config(&state.config, false, RouterConstruction::default());
    let added: JsonObject = serde_json::from_str(live).unwrap();
    parts.entries[0].litellm_params.extend(added);
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let session = session_over(&state);
    let data: Object = serde_json::from_str(r#"{"model":"voice"}"#).unwrap();
    let (deployment, params) = Box::pin(session.connect_setup(&data)).await.unwrap();
    assert!(deployment.api_key.is_none());
    assert!(params.api_key.is_none());
    let dialed = params.azure_ad_token.as_ref().unwrap();
    let [token, protocol, version] = expected;
    assert_eq!(dialed.expose_secret(), token);
    assert_eq!(params.realtime_protocol.as_deref(), Some(protocol));
    assert_eq!(params.api_version.as_deref(), Some(version));
}

const DEFAULT_ENDPOINT: &str = "router_settings:\n  default_litellm_params: {api_base: 'https://default.example', api_key: sk-default}\n";

// the router's default endpoint and key both reach _arealtime over the row's, so the row's key never goes to the default endpoint
#[rstest]
#[case::row("", ["https://row.example", "sk-row"])]
#[case::router_default(DEFAULT_ENDPOINT, ["https://default.example", "sk-default"])]
#[tokio::test]
async fn router_default_endpoint_carries_its_own_key(
    #[case] settings: &str,
    #[case] expected: [&str; 2],
) {
    let state = loaded(&format!(
        "{settings}model_list:\n  - model_name: voice\n    litellm_params: {{model: openai/gpt-realtime, api_base: 'https://row.example', api_key: sk-row}}\n"
    ));
    let construction = RouterConstruction::default();
    let router = &state.shared.router;
    assert!(
        router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
    let session = session_over(&state);
    let data: Object = serde_json::from_str(r#"{"model":"voice"}"#).unwrap();
    let (_, params) = Box::pin(session.connect_setup(&data)).await.unwrap();
    let [base, key] = expected;
    assert_eq!(params.api_base.as_deref(), Some(base));
    assert_eq!(params.api_key.as_ref().unwrap().expose_secret(), key);
}
