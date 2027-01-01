#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_foundry::credentials::AZURE_AI_AGENTS_SCOPE;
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
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

use super::databricks::DatabricksAppAuth;
use super::entra::EntraHopAuth;
use super::error::BackendAuthError;
use crate::routes::tests::state_for;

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
    let hop = entra_hop(&[("ORACLE_ENTRA_TOKEN", "from-environment")], None).await;
    let agent_params = serde_json::from_str::<AgentParams>(params).unwrap();
    let header = hop.resolve(&agent_params, provider).await.unwrap();
    assert_eq!(header, expected.map(bearer));
    // a hop without an Entra token never builds the server's Azure grants
    assert_eq!(
        hop.server.azure_runtime.grants.initialized(),
        expected.is_some()
    );
}

#[tokio::test]
async fn entra_hop_passes_the_unresolved_token_error_through() {
    let hop = entra_hop(&[], Some(Arc::new(Minted))).await;
    let params =
        serde_json::from_str::<AgentParams>(r#"{"client_secret":"entra-secret"}"#).unwrap();
    let error = hop.resolve(&params, None).await.unwrap_err();
    assert!(matches!(
        error,
        BackendAuthError::Entra(CredentialsError::AgentTokenUnresolved { .. })
    ));
    assert!(error.to_string().starts_with(ENTRA_UNRESOLVED));
}

#[rstest]
#[case::client_secret(
    r#"{"tenant_id":"oracle-tenant","client_id":"oracle-client","client_secret":"entra-secret"}"#,
    "Bearer client-token"
)]
#[case::username_password(
    r#"{"client_id":"oracle-client","azure_username":"oracle-user","azure_password":"entra-password"}"#,
    "Bearer user-token"
)]
#[case::federated_token(
    r#"{"azure_ad_token":"oidc/entra-assertion","tenant_id":"oracle-tenant","client_id":"oracle-client"}"#,
    "Bearer federated-token"
)]
#[tokio::test]
async fn entra_hop_mints_the_bearer_through_azure(#[case] params: &str, #[case] expected: &str) {
    let hop = entra_hop(&[], Some(Arc::new(Minted))).await;
    let agent_params = serde_json::from_str::<AgentParams>(params).unwrap();
    let header = hop.resolve(&agent_params, None).await.unwrap();
    assert_eq!(header, Some(bearer(expected)));
}

async fn entra_hop(
    environment: &[(&str, &str)],
    sources: Option<Arc<dyn CredentialSources + Send + Sync>>,
) -> EntraHopAuth {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let mut server = state_for(&loader.load("").unwrap());
    Arc::get_mut(&mut server).unwrap().azure_runtime.sources = sources;
    let mut live_environment = server.shared.live_secrets.environment.lock().await;
    for &(name, value) in environment {
        live_environment.insert(name.to_owned(), value.to_owned());
    }
    drop(live_environment);
    EntraHopAuth { server }
}

// stands in for azure-identity and checks the grant the hop asks it for
struct Minted;

struct Token(&'static str);

impl CallableTokenProvider for Token {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        Ok(TokenReply::Text(SecretString::from(self.0)))
    }
}

type Provided<'source> = Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure>;

impl CredentialSources for Minted {
    fn client_secret<'source>(&'source self, record: &ClientSecretRecord) -> Provided<'source> {
        assert_eq!(record.tenant_id, "oracle-tenant");
        assert_eq!(record.client_id, "oracle-client");
        assert_eq!(record.client_secret.expose_secret(), "entra-secret");
        assert_eq!(record.scope, AZURE_AI_AGENTS_SCOPE);
        Ok(Arc::new(Token("client-token")))
    }

    fn username_password<'source>(
        &'source self,
        record: &UsernamePasswordRecord,
    ) -> Provided<'source> {
        assert_eq!(record.client_id, "oracle-client");
        assert_eq!(record.username, "oracle-user");
        assert_eq!(record.password.expose_secret(), "entra-password");
        Ok(Arc::new(Token("user-token")))
    }

    fn sdk_refresh<'source>(&'source self, _scope: &str) -> Provided<'source> {
        Err(SourceFailure {
            class: "ValueError".to_owned(),
            status: None,
            message: "the hop never refreshes an SDK token".to_owned(),
        })
    }

    fn default_credential<'source>(
        &'source self,
        _scope: &'source str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'source>> {
        None
    }

    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        assert_eq!(input.azure_ad_token.expose_secret(), "oidc/entra-assertion");
        assert_eq!(input.azure_tenant_id.as_deref(), Some("oracle-tenant"));
        assert_eq!(input.azure_client_id.as_deref(), Some("oracle-client"));
        Ok(SecretString::from("federated-token"))
    }
}
