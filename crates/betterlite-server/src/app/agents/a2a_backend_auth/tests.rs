#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_foundry::credentials::error::CredentialsError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, AppAuth as _, HopAuth as _,
};
use betterlite_proxy::agent_endpoints::databricks_oauth::error::DatabricksOauthError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use super::databricks::DatabricksAppAuth;
use super::entra::EntraHopAuth;
use super::error::BackendAuthError;

const TOKEN_REPLY: &str = r#"{"access_token":"dbx-token","expires_in":3600}"#;
const MISSING_SECRET: &str =
    "Databricks App OAuth config is missing required field(s): client_secret";
const ENTRA_UNRESOLVED: &str = "Azure AI agent Entra ID credentials did not resolve to a token. ";

fn live(environment: &[(&str, &str)]) -> LiveSecrets {
    let entries = environment
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect::<BTreeMap<String, String>>();
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(entries)),
    }
}

fn databricks(environment: &[(&str, &str)]) -> DatabricksAppAuth {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    DatabricksAppAuth::new(client, live(environment)).unwrap()
}

fn token_endpoint(status: &str, body: &str) -> Serving {
    serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap()
}

fn oauth_params(endpoint: &Serving, secret: &str) -> AgentParams {
    let text = format!(
        r#"{{"databricks_oauth":{{"client_id":"oracle-client","client_secret":"{secret}","workspace_url":"http://{}"}}}}"#,
        endpoint.address
    );
    serde_json::from_str(&text).unwrap()
}

fn bearer(value: &str) -> Vec<(String, String)> {
    vec![("Authorization".to_owned(), value.to_owned())]
}

#[tokio::test]
async fn databricks_answers_the_bearer_pair_for_a_full_block() {
    let endpoint = token_endpoint("200 OK", TOKEN_REPLY);
    let params = oauth_params(&endpoint, "oracle-secret");
    let header = databricks(&[]).resolve(&params).await.unwrap();
    assert_eq!(header, Some(bearer("Bearer dbx-token")));
    let sent = endpoint.finish().unwrap();
    assert!(sent.line.starts_with("POST /oidc/v1/token "));
    assert!(sent.body.contains("grant_type=client_credentials"));
}

#[rstest]
#[case::without_block(r#"{"model":"agent"}"#)]
#[case::null_block(r#"{"databricks_oauth":null}"#)]
#[tokio::test]
async fn databricks_answers_none_without_a_block(#[case] params: &str) {
    let agent_params = serde_json::from_str::<AgentParams>(params).unwrap();
    let header = databricks(&[]).resolve(&agent_params).await.unwrap();
    assert_eq!(header, None);
}

#[tokio::test]
async fn databricks_resolves_an_os_environ_secret_through_the_lookup() {
    let endpoint = token_endpoint("200 OK", TOKEN_REPLY);
    let params = oauth_params(&endpoint, "os.environ/ORACLE_DATABRICKS_SECRET");
    let auth = databricks(&[("ORACLE_DATABRICKS_SECRET", "from-environment")]);
    let header = auth.resolve(&params).await.unwrap();
    assert_eq!(header, Some(bearer("Bearer dbx-token")));
    let sent = endpoint.finish().unwrap();
    let credentials = STANDARD.encode("oracle-client:from-environment");
    assert!(sent.head.contains(&format!("Basic {credentials}")));
}

#[tokio::test]
async fn databricks_fetches_the_token_once_for_two_calls() {
    let endpoint = token_endpoint("200 OK", TOKEN_REPLY);
    let params = oauth_params(&endpoint, "oracle-secret");
    let auth = databricks(&[]);
    let copy = auth.clone();
    let first = copy.resolve(&params).await.unwrap();
    // the endpoint answers one request, so a second fetch would wait for a reply that never comes
    let second = timeout(Duration::from_secs(10), auth.resolve(&params))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first, Some(bearer("Bearer dbx-token")));
    assert_eq!(second, first);
    endpoint.finish().unwrap();
}

#[rstest]
#[case::absent_secret(
    r#"{"databricks_oauth":{"client_id":"oracle-client","workspace_url":"http://127.0.0.1:1"}}"#
)]
#[case::unset_reference(
    r#"{"databricks_oauth":{"client_id":"oracle-client","client_secret":"os.environ/ORACLE_UNSET_SECRET","workspace_url":"http://127.0.0.1:1"}}"#
)]
#[tokio::test]
async fn databricks_passes_the_missing_field_error_through(#[case] params: &str) {
    let agent_params = serde_json::from_str::<AgentParams>(params).unwrap();
    let error = databricks(&[]).resolve(&agent_params).await.unwrap_err();
    assert!(matches!(
        error,
        BackendAuthError::Databricks(DatabricksOauthError::MissingFields(_))
    ));
    assert_eq!(error.to_string(), MISSING_SECRET);
}

#[tokio::test]
async fn databricks_passes_the_token_status_error_through() {
    let endpoint = token_endpoint("401 Unauthorized", "{}");
    let params = oauth_params(&endpoint, "oracle-secret");
    let error = databricks(&[]).resolve(&params).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Databricks App OAuth token request failed with status 401"
    );
    endpoint.finish().unwrap();
}

#[rstest]
#[case::raw_token(
    r#"{"azure_ad_token":"entra-token"}"#,
    None,
    Some("Bearer entra-token")
)]
#[case::environment_token(
    r#"{"azure_ad_token":"os.environ/ORACLE_ENTRA_TOKEN"}"#,
    None,
    Some("Bearer from-environment")
)]
#[case::empty_provider(
    r#"{"azure_ad_token":"entra-token"}"#,
    Some(""),
    Some("Bearer entra-token")
)]
#[case::bridge_agent(r#"{"azure_ad_token":"entra-token"}"#, Some("openai"), None)]
#[case::no_entra_params(r#"{"api_key":"sk-agent"}"#, None, None)]
#[tokio::test]
async fn entra_hop_answers_the_bearer_only_for_a_hop_agent(
    #[case] params: &str,
    #[case] provider: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let hop = EntraHopAuth {
        secrets: live(&[("ORACLE_ENTRA_TOKEN", "from-environment")]),
    };
    let agent_params = serde_json::from_str::<AgentParams>(params).unwrap();
    let header = hop.resolve(&agent_params, provider).await.unwrap();
    assert_eq!(header, expected.map(bearer));
}

#[tokio::test]
async fn entra_hop_passes_the_unresolved_token_error_through() {
    let hop = EntraHopAuth { secrets: live(&[]) };
    let params =
        serde_json::from_str::<AgentParams>(r#"{"client_secret":"entra-secret"}"#).unwrap();
    let error = hop.resolve(&params, None).await.unwrap_err();
    assert!(matches!(
        error,
        BackendAuthError::Entra(CredentialsError::AgentTokenUnresolved { .. })
    ));
    assert!(error.to_string().starts_with(ENTRA_UNRESOLVED));
}

// B141's deviation: the hop holds no Azure credential source, so a token Azure would mint fails closed
#[rstest]
#[case::client_secret(
    r#"{"tenant_id":"oracle-tenant","client_id":"oracle-client","client_secret":"entra-secret"}"#,
    "no client secret source is configured"
)]
#[case::username_password(
    r#"{"client_id":"oracle-client","azure_username":"oracle-user","azure_password":"entra-password"}"#,
    "no username and password source is configured"
)]
#[case::federated_token(
    r#"{"azure_ad_token":"oidc/entra-assertion","tenant_id":"oracle-tenant","client_id":"oracle-client"}"#,
    "no OIDC source is configured"
)]
#[tokio::test]
async fn entra_hop_refuses_a_token_azure_would_mint(#[case] params: &str, #[case] message: &str) {
    let hop = EntraHopAuth { secrets: live(&[]) };
    let agent_params = serde_json::from_str::<AgentParams>(params).unwrap();
    let error = hop.resolve(&agent_params, None).await.unwrap_err();
    assert!(matches!(
        error,
        BackendAuthError::Entra(CredentialsError::Source(_))
    ));
    assert_eq!(error.to_string(), message);
}
