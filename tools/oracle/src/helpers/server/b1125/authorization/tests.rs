#![cfg(test)]

use super::matches;
use crate::websocket_oracle::WebSocketCase;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_vertex::credential_sources::handles::CLOUD_PLATFORM_SCOPE;
use betterlite_vertex::credential_sources::sdk::{CredentialBuilders as _, GoogleAuth, HttpPolicy};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Deserialize)]
struct Models {
    model_list: [Deployment; 1],
}

#[derive(Deserialize)]
struct Deployment {
    litellm_params: VertexParams,
}

#[derive(Deserialize)]
struct VertexParams {
    vertex_credentials: SecretString,
}

async fn signed_header(case: &WebSocketCase) -> String {
    let models: Models = serde_saphyr::from_str(&case.config).unwrap();
    let [deployment] = models.model_list;
    let credentials = deployment.litellm_params.vertex_credentials;
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let google = GoogleAuth {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        policy: HttpPolicy::default(),
    };
    let source = google
        .service_account(
            credentials.expose_secret(),
            &[CLOUD_PLATFORM_SCOPE.to_owned()],
        )
        .unwrap();
    let token = source.access_token().await.unwrap();
    format!("Bearer {}", token.expose_secret())
}

#[rstest]
#[case::disconnect(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/cases/api/vertex-media/live-disconnect.yaml")))]
#[case::tool_turn(include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/cases/api/vertex-media/live-tool-turn.yaml")))]
#[tokio::test]
async fn vertex_live_authorization(#[case] input: &str) {
    let mut case: WebSocketCase = serde_saphyr::from_str(input).unwrap();
    assert!(case.http.is_empty());
    let header = signed_header(&case).await;
    assert!(matches(&case, Some(&header)));
    assert!(!matches(&case, None));
    assert!(!matches(&case, Some("Bearer oracle-token")));
    assert!(!matches(&case, Some(&format!("{header}extra"))));
    case.expected_upstream_auth = Some(header.clone());
    assert!(!matches(&case, Some(&header)));
    let mut account = case.expected_upstream_jwt.take().unwrap();
    assert!(matches(&case, Some(&header)));
    assert!(!matches(&case, Some("Bearer oracle-token")));
    let token = header.strip_prefix("Bearer ").unwrap();
    account.scope.clear();
    assert!(!account.accepts(token));
    account.scope.push_str(CLOUD_PLATFORM_SCOPE);
    account.key_id.clear();
    assert!(!account.accepts(token));
}
