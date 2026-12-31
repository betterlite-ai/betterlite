#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::http::StatusCode;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_config::loader::ConfigLoader;
use betterlite_http::proxy::base_builder;
use betterlite_http_fixture::server::serve_each;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::future::join;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::adapters::{FOUNDRY, TEXT, VECTOR, check_body, routes, sagemaker_request};
use super::{ErrorEnvelope, FixtureError, executor_and_shared, installed, post, reply, serve};
use crate::state::ServerState;

const TITAN: &str = "bedrock/amazon.titan-embed-text-v1";
const SAGE: &str = "sagemaker/hf";
const REPLY: &str = r#"{"embedding":[0.25,0.5],"inputTextTokenCount":1}"#;
const KEYS: &str =
    "aws_access_key_id: route-id, aws_secret_access_key: secret, aws_session_token: session";
const ENDPOINT: &str = "aws_bedrock_runtime_endpoint";
const REGION: &str = "AWS_REGION";
const NAME: &str = "AWS_REGION_NAME";
const BOTH: &[(&str, &str)] = &[(NAME, "eu-west-1"), (REGION, "us-east-1")];
const EXPLICIT: &str = ", aws_region_name: eu-west-1";
const INVOKE: &str = "/model/amazon.titan-embed-text-v1/invoke";
const INVOCATIONS: &str = "/endpoints/hf/invocations";
const REDIRECT: &str = r#"{"model":"emb","input":"hello","aws_bedrock_runtime_endpoint":"http://127.0.0.1:1","aws_region_name":"other"}"#;

#[rstest]
#[case::bedrock_explicit(TITAN, EXPLICIT, BOTH, "eu-west-1")]
#[case::bedrock_standard(TITAN, "", BOTH, "us-east-1")]
#[case::bedrock_name(TITAN, "", &[(NAME, "ap-south-1"), (REGION, "")], "ap-south-1")]
#[case::bedrock_default(TITAN, "", &[], "us-west-2")]
#[case::sage_explicit(SAGE, EXPLICIT, BOTH, "eu-west-1")]
#[case::sage_standard(SAGE, "", BOTH, "us-east-1")]
#[case::sage_name(SAGE, "", &[(NAME, "ap-south-1")], "ap-south-1")]
#[case::sage_default(SAGE, "", &[(NAME, "")], "us-west-2")]
#[tokio::test]
async fn regional_signatures(
    #[case] model: &str,
    #[case] explicit: &str,
    #[case] environment: &[(&str, &str)],
    #[case] region: &str,
) {
    let (service, prefix, path, answer) = if model == TITAN {
        ("bedrock", "bedrock-runtime", INVOKE, REPLY)
    } else {
        ("sagemaker", "runtime.sagemaker", INVOCATIONS, VECTOR)
    };
    let host = format!("{prefix}.{region}.amazonaws.com");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let reader = Arc::new(RecordingReader::default());
    let mut values: BTreeMap<_, _> = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    if model == SAGE {
        values.insert(ENDPOINT.to_uppercase(), "http://127.0.0.1:2".to_owned());
    }
    *reader.answers.lock().unwrap() = values;
    let state = regional_state(model, explicit, (&host, &listener), Arc::clone(&reader));
    let upstream = sagemaker_request(listener, reply("200 OK", &[], answer));
    let call = post(routes(state), REDIRECT, StatusCode::OK);
    let ((head, sent), _) = timeout(Duration::from_secs(10), join(upstream, call))
        .await
        .unwrap();
    assert!(head.starts_with(&format!("POST {path} HTTP/1.1")));
    assert!(head.contains(&format!("host: {host}")));
    assert!(head.contains("Credential=route-id/"));
    assert!(head.contains("x-amz-security-token: session"));
    assert!(head.contains(&format!("/{region}/{service}/aws4_request")));
    let body = if model == TITAN {
        r#"{"inputText":"hello"}"#
    } else {
        r#"{"inputs":"hello"}"#
    };
    check_body(&sent, body);
    check_reads(&reader, model, explicit);
}

fn check_reads(reader: &RecordingReader, model: &str, explicit: &str) {
    let mut expected = Vec::new();
    if explicit.is_empty() {
        expected.extend([NAME, REGION]);
    }
    if model == TITAN {
        expected.push("AWS_BEDROCK_RUNTIME_ENDPOINT");
    }
    let mut reads = reader.reads.lock().unwrap().clone();
    reads.retain(|name| name.starts_with("AWS_"));
    assert_eq!(reads, expected);
}

fn regional_state(
    model: &str,
    explicit: &str,
    (host, listener): (&str, &TcpListener),
    reader: Arc<RecordingReader>,
) -> Arc<ServerState> {
    let override_url = if model == SAGE {
        format!(", {ENDPOINT}: http://127.0.0.1:3")
    } else {
        String::new()
    };
    let row = format!("model: {model}, {KEYS}{explicit}{override_url}");
    let source = format!("model_list:\n- model_name: emb\n  litellm_params: {{{row}}}");
    let lookup = BTreeMap::from([
        (NAME.to_owned(), "eu-west-1".to_owned()),
        (REGION.to_owned(), "stale".to_owned()),
        (ENDPOINT.to_uppercase(), "http://127.0.0.1:4".to_owned()),
    ]);
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let (mut chat, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    shared.live_secrets = live_with_reader(reader, None, Arc::default());
    chat.client.client = base_builder()
        .no_proxy()
        .tls_danger_accept_invalid_certs(true)
        .resolve(host, listener.local_addr().unwrap())
        .build()
        .unwrap();
    Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)))
}

#[tokio::test]
async fn bedrock_catalog_endpoints() {
    let mock = serve_each(vec![reply("200 OK", &[], REPLY); 4]).unwrap();
    let base = format!("http://{}", mock.address);
    let params = format!("model: {TITAN}, {KEYS}");
    let first = format!("{ENDPOINT}: {base}/one");
    let list = format!(
        "- model_name: emb
  litellm_params: {{{params}, {first}}}
- model_name: second
  litellm_params: {{{params}, {ENDPOINT}: {base}/two}}
- model_name: third
  litellm_params: {{{params}, {first}, api_base: {base}/base}}
- model_name: fourth
  litellm_params: {{{params}}}
- model_name: empty
  litellm_params: {{{params}, {ENDPOINT}: ''}}"
    );
    let state = installed(&list.replace("/one", "/old"), &list);
    let env = &state.shared.live_secrets.environment;
    env.lock()
        .await
        .insert(ENDPOINT.to_uppercase(), format!("{base}/env"));
    let app = routes(state);
    let ask =
        async |name: &str| post(app.clone(), &TEXT.replace("emb", name), StatusCode::OK).await;
    ask("emb").await;
    ask("second").await;
    ask("third").await;
    ask("fourth").await;
    let empty = TEXT.replace("emb", "empty");
    let _error = post(app, &empty, StatusCode::INTERNAL_SERVER_ERROR).await;
    let sent = mock.finish().unwrap();
    let lines: Vec<_> = sent.iter().map(|item| item.line.clone()).collect();
    assert_eq!(
        lines,
        ["one", "two", "base", "env"].map(|path| format!("POST /{path}{INVOKE} HTTP/1.1"))
    );
    check_body(&sent[0].body, r#"{"inputText":"hello"}"#);
}

struct Issuer(AtomicUsize, bool);
struct Grant(Option<&'static str>);
impl CallableTokenProvider for Grant {
    fn token(&self) -> Result<TokenReply, ProviderFailure> {
        let token = self.0.ok_or_else(|| ProviderFailure {
            class: "ClientAuthenticationError".to_owned(),
            message: "private-secret".to_owned(),
        })?;
        Ok(TokenReply::Text(SecretString::from(token)))
    }
}
type Provider<'source> = Result<Arc<dyn CallableTokenProvider + 'source>, SourceFailure>;
impl CredentialSources for Issuer {
    fn client_secret<'source>(&'source self, record: &ClientSecretRecord) -> Provider<'source> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(record.tenant_id, "tenant");
        assert_eq!(record.client_id, "client");
        assert_eq!(record.client_secret.expose_secret(), "private-secret");
        assert_eq!(record.scope, "custom");
        assert!(!format!("{record:?}").contains("private-secret"));
        Ok(Arc::new(Grant((!self.1).then_some("acquired"))))
    }
    fn sdk_refresh<'source>(&'source self, scope: &str) -> Provider<'source> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(scope, "custom");
        Ok(Arc::new(Grant(Some("refreshed"))))
    }
    fn username_password<'source>(
        &'source self,
        record: &UsernamePasswordRecord,
    ) -> Provider<'source> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(record.username, "user");
        assert_eq!(record.password.expose_secret(), "password");
        Ok(Arc::new(Grant(Some("user-token"))))
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert_eq!(input.azure_ad_token.expose_secret(), "oidc/test");
        Ok(SecretString::from("exchanged"))
    }
    fn default_credential<'source>(
        &'source self,
        _: &'source str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'source>> {
        panic!("no default grant expected")
    }
}

const PRINCIPAL: &str = "tenant_id: tenant, client_id: client, client_secret: private-secret";
const USER: &str = "client_id: client, azure_username: user, azure_password: password";
const OIDC: &str = "tenant_id: tenant, client_id: client, azure_ad_token: oidc/test";
const GLOBAL: &str = "api_key: global";
const REFRESH: &str = "enable_azure_ad_token_refresh: true";

#[rstest]
#[case::deployment(&format!("{PRINCIPAL}, api_key: own"), GLOBAL, "env", "own", 0)]
#[case::global(PRINCIPAL, GLOBAL, "env", "global", 0)]
#[case::environment(PRINCIPAL, "", "env", "env", 0)]
#[case::principal(PRINCIPAL, "", "", "acquired", 1)]
#[case::password(USER, "", "", "user-token", 1)]
#[case::oidc(OIDC, REFRESH, "", "exchanged", 1)]
#[case::refresh("azure_ad_token: old", REFRESH, "", "refreshed", 1)]
#[case::disabled("azure_ad_token: old", "", "", "old", 0)]
#[tokio::test]
async fn foundry_grants(
    #[case] auth: &str,
    #[case] settings: &str,
    #[case] environment: &str,
    #[case] expected: &str,
    #[case] calls: usize,
) {
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let issuer = Arc::new(Issuer(AtomicUsize::default(), false));
    let row = format!(
        "model: azure_ai/embed, api_base: http://{}, azure_scope: custom, {auth}",
        mock.address
    );
    let list = format!(
        "- model_name: other\n  litellm_params: {{model: azure_ai/other, api_key: wrong}}\n- model_name: emb\n  litellm_params: {{{row}}}"
    );
    let yaml = format!("model_list:\n{list}\nlitellm_settings: {{{settings}}}");
    let lookup = BTreeMap::from([("AZURE_AI_API_KEY".to_owned(), environment.to_owned())]);
    let loader = ConfigLoader { lookup };
    let config = loader.load(&yaml).unwrap();
    let (chat, shared) = executor_and_shared(&config, loader.lookup.clone(), None);
    *shared.live_secrets.environment.lock().await = loader.lookup;
    let entries = serde_saphyr::from_str(&list).unwrap();
    assert!(shared.router.install(super::router_over(&config, entries)));
    let mut server = ServerState::new(&config, Arc::new(chat), Arc::new(shared));
    server.azure_runtime.sources = Some(Arc::<Issuer>::clone(&issuer));
    let answer = post(routes(Arc::new(server)), TEXT, StatusCode::OK).await;
    let text = String::from_utf8(answer).unwrap();
    assert!(!text.contains("private-secret"));
    assert_eq!(issuer.0.load(Ordering::SeqCst), calls);
    let sent = mock.finish().unwrap();
    let header = format!("authorization: Bearer {expected}\r\n");
    assert!(sent.head.contains(&header));
    check_body(&sent.body, r#"{"model":"embed","input":"hello"}"#);
}

#[tokio::test]
async fn failed_grant_stops_before_embedding() {
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let base = mock.address;
    let row =
        format!("model: azure_ai/embed, api_base: http://{base}, azure_scope: custom, {PRINCIPAL}");
    let yaml = format!("model_list:\n- model_name: emb\n  litellm_params: {{{row}}}");
    let config = super::config_for(&yaml);
    let mut state = super::state_for(&config);
    let issuer = Arc::new(Issuer(AtomicUsize::default(), true));
    Arc::get_mut(&mut state).unwrap().azure_runtime.sources = Some(Arc::<Issuer>::clone(&issuer));
    let body = post(routes(state), TEXT, StatusCode::UNAUTHORIZED).await;
    let decoded: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(decoded.error.error_type, "authentication_error");
    assert_eq!(decoded.error.code, "401");
    assert_eq!(decoded.error.param, None);
    assert!(!String::from_utf8(body).unwrap().contains("private-secret"));
    assert_eq!(issuer.0.load(Ordering::SeqCst), 1);
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}
