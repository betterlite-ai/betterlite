#![cfg(test)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::http::StatusCode;
use betterlite_azure::azure_client_secret::SecretSnapshot;
use betterlite_azure::azure_default_chain::grant::{ClientSecretRecord, UsernamePasswordRecord};
use betterlite_azure::credentials::source::{
    CallableTokenProvider, CredentialSources, ProviderFailure, SourceFailure, TokenReply,
};
use betterlite_azure::oidc_exchange::OidcExchangeInput;
use betterlite_config::loader::ConfigLoader;
use betterlite_http::proxy::base_builder;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve_each;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::future::join;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::sync::{OnceCell, oneshot};
use tokio::time::{sleep, timeout};

use super::adapters::{FOUNDRY, TEXT, VECTOR, check_body, routes, sagemaker_request};
use super::{ErrorEnvelope, FixtureError, executor_and_shared, installed, post, reply, serve};
use crate::api::ocr_wiring::azure::Sources;
use crate::health_readiness::tests::support::capture_logs;
use crate::server::chat_setup::provider_call::embedding::tests::{IdentityEndpoint, mock_grants};
use crate::state::ServerState;
use crate::state::azure_runtime::EmbeddingSources;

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

#[rstest]
#[case::startup(false)]
#[case::catalog(true)]
#[tokio::test]
async fn empty_base_never_redirects(#[case] catalog: bool) {
    let fallback = serve(reply("200 OK", &[], REPLY), Duration::ZERO).unwrap();
    let base = format!("http://{}", fallback.address);
    let params = format!("model: {TITAN}, {KEYS}, api_base: '', {ENDPOINT}: {base}");
    let list = format!("- model_name: emb\n  litellm_params: {{{params}}}");
    let state = if catalog {
        installed(&list, &list)
    } else {
        super::state_for(&super::config_for(&format!("model_list:\n{list}")))
    };
    let _error = post(routes(state), TEXT, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(matches!(fallback.finish(), Err(FixtureError::NoRequest)));
}

#[derive(Default)]
pub(super) struct Issuer {
    calls: AtomicUsize,
    fail: bool,
    defaults: AtomicUsize,
}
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
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(record.tenant_id, "tenant");
        assert_eq!(record.client_id, "client");
        assert_eq!(record.client_secret.expose_secret(), "private-secret");
        assert_eq!(record.scope, "custom");
        assert!(!format!("{record:?}").contains("private-secret"));
        Ok(Arc::new(Grant((!self.fail).then_some("acquired"))))
    }
    fn sdk_refresh<'source>(&'source self, scope: &str) -> Provider<'source> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if scope == "invalid" {
            return Err(SourceFailure {
                class: "ValueError".to_owned(),
                message: "invalid filter".to_owned(),
                status: None,
            });
        }
        assert_eq!(scope, "custom");
        Ok(Arc::new(Grant(Some("refreshed"))))
    }
    fn username_password<'source>(
        &'source self,
        record: &UsernamePasswordRecord,
    ) -> Provider<'source> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(record.client_id, "client");
        assert_eq!(record.scope, "custom");
        assert_eq!(record.username, "user");
        assert_eq!(record.password.expose_secret(), "password");
        Ok(Arc::new(Grant(Some("user-token"))))
    }
    fn oidc(&self, input: &OidcExchangeInput) -> Result<SecretString, SourceFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert_eq!(input.azure_ad_token.expose_secret(), "oidc/test");
        Ok(SecretString::from("exchanged"))
    }
    fn default_credential<'source>(
        &'source self,
        scope: &'source str,
    ) -> Option<Arc<dyn CallableTokenProvider + 'source>> {
        self.defaults.fetch_add(1, Ordering::SeqCst);
        assert_eq!(scope, "invalid");
        Some(Arc::new(Grant(Some("fallback"))))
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
    let issuer = Arc::new(Issuer::default());
    let row = format!(
        "model: azure_ai/embed, api_base: http://{}, azure_scope: custom, {auth}",
        mock.address
    );
    let list = format!(
        "- model_name: other\n  litellm_params: {{model: azure_ai/other, api_key: wrong}}\n- model_name: emb\n  litellm_params: {{{row}}}"
    );
    let yaml = format!("model_list:\n{list}\nlitellm_settings: {{{settings}}}");
    let lookup = BTreeMap::from([("AZURE_AI_API_KEY".to_owned(), "stale".to_owned())]);
    let loader = ConfigLoader { lookup };
    let config = loader.load(&yaml).unwrap();
    let (chat, shared) = executor_and_shared(&config, loader.lookup, None);
    shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert("AZURE_AI_API_KEY".to_owned(), environment.to_owned());
    let entries = serde_saphyr::from_str(&list).unwrap();
    assert!(shared.router.install(super::router_over(&config, entries)));
    let mut server = ServerState::new(&config, Arc::new(chat), Arc::new(shared));
    server.azure_runtime.sources = Some(Arc::<Issuer>::clone(&issuer));
    let answer = post(routes(Arc::new(server)), TEXT, StatusCode::OK).await;
    let text = String::from_utf8(answer).unwrap();
    assert!(!text.contains("private-secret"));
    assert_eq!(issuer.calls.load(Ordering::SeqCst), calls);
    check_tokens(vec![mock.finish().unwrap()], &[expected]);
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
    let issuer = Arc::new(Issuer {
        calls: AtomicUsize::default(),
        fail: true,
        defaults: AtomicUsize::default(),
    });
    Arc::get_mut(&mut state).unwrap().azure_runtime.sources = Some(Arc::<Issuer>::clone(&issuer));
    let body = post(routes(state), TEXT, StatusCode::UNAUTHORIZED).await;
    let decoded: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(decoded.error.error_type, "authentication_error");
    assert_eq!(decoded.error.code, "401");
    assert_eq!(decoded.error.param, None);
    assert!(!String::from_utf8(body).unwrap().contains("private-secret"));
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

const API_KEY: &str = "AZURE_AI_API_KEY";
const AD_TOKEN: &str = "AZURE_AD_TOKEN";

#[tokio::test]
async fn live_foundry_keys_rotate_before_grants() {
    let mock = serve_each(vec![reply("200 OK", &[], FOUNDRY); 2]).unwrap();
    let row = format!(
        "model: azure_ai/embed, api_base: http://{}, {PRINCIPAL}",
        mock.address
    );
    let lookup = BTreeMap::from([(API_KEY.to_owned(), "stale".to_owned())]);
    let yaml = format!("model_list:\n- model_name: emb\n  litellm_params: {{{row}}}");
    let config = ConfigLoader { lookup }.load(&yaml).unwrap();
    let mut state = super::state_for(&config);
    let issuer = Arc::new(Issuer::default());
    Arc::get_mut(&mut state).unwrap().azure_runtime.sources = Some(Arc::<Issuer>::clone(&issuer));
    let app = routes(Arc::clone(&state));
    let send_with_key = async |value: &str| {
        let live = &state.shared.live_secrets;
        live.environment
            .lock()
            .await
            .insert(API_KEY.to_owned(), value.to_owned());
        let _answer = post(app.clone(), TEXT, StatusCode::OK).await;
    };
    send_with_key("first").await;
    send_with_key("second").await;
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 0);
    check_tokens(mock.finish().unwrap(), &["first", "second"]);
}

pub(super) fn check_tokens(sent: Vec<Request>, expected: &[&str]) {
    assert_eq!(sent.len(), expected.len());
    for (request, token) in sent.into_iter().zip(expected) {
        assert!(
            request
                .head
                .contains(&format!("authorization: Bearer {token}\r\n"))
        );
        check_body(&request.body, r#"{"model":"embed","input":"hello"}"#);
    }
}

#[tokio::test]
async fn inherited_token_rotates_and_disappears() {
    let mock = serve_each(vec![reply("200 OK", &[], FOUNDRY); 3]).unwrap();
    let base = format!("model: azure_ai/embed, api_base: http://{}", mock.address);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{{base}}}\n- model_name: pinned\n  litellm_params: {{{base}, azure_ad_token: selected}}"
    );
    let lookup = BTreeMap::from([(AD_TOKEN.to_owned(), "stale".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&format!("model_list:\n{list}"))
        .unwrap();
    let (chat, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let reader = Arc::new(RecordingReader::default());
    shared.live_secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let state = ServerState::new(&config, Arc::new(chat), Arc::new(shared));
    let app = routes(Arc::new(state));
    let send_with_token = async |value: &str| {
        reader
            .answers
            .lock()
            .unwrap()
            .insert(AD_TOKEN.to_owned(), value.to_owned());
        let _answer = post(app.clone(), TEXT, StatusCode::OK).await;
    };
    send_with_token("from-manager").await;
    send_with_token("rotated").await;
    let _pinned = post(app.clone(), &TEXT.replace("emb", "pinned"), StatusCode::OK).await;
    reader.answers.lock().unwrap().clear();
    let _missing = post(app, TEXT, StatusCode::UNAUTHORIZED).await;
    check_tokens(
        mock.finish().unwrap(),
        &["from-manager", "rotated", "selected"],
    );
    let reads = reader.reads.lock().unwrap();
    assert_eq!(
        reads
            .iter()
            .filter(|name| name.as_str() == AD_TOKEN)
            .count(),
        3
    );
}

#[rstest]
#[case::keep_supplied(", azure_ad_token: supplied", "supplied", 0)]
#[case::use_default("", "fallback", 1)]
#[tokio::test]
async fn refresh_value_error(#[case] auth: &str, #[case] expected: &str, #[case] defaults: usize) {
    let mock = serve_each(vec![reply("200 OK", &[], FOUNDRY)]).unwrap();
    let row = format!(
        "model: azure_ai/embed, api_base: http://{}, azure_scope: invalid{auth}",
        mock.address
    );
    let yaml = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{{row}}}\nlitellm_settings: {{{REFRESH}}}"
    );
    let config = super::config_for(&yaml);
    let mut state = super::state_for(&config);
    let issuer = Arc::new(Issuer::default());
    Arc::get_mut(&mut state).unwrap().azure_runtime.sources = Some(Arc::<Issuer>::clone(&issuer));
    let _answer = post(routes(state), TEXT, StatusCode::OK).await;
    assert_eq!(issuer.calls.load(Ordering::SeqCst), 1);
    assert_eq!(issuer.defaults.load(Ordering::SeqCst), defaults);
    check_tokens(mock.finish().unwrap(), &[expected]);
}

#[rstest]
#[case::invalid_filter("invalid-chain", StatusCode::OK)]
#[case::failed_token("environmentcredential", StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn only_construction_value_error_retains_token(
    #[case] filter: &str,
    #[case] status: StatusCode,
) {
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let lookup = BTreeMap::from([("AZURE_TOKEN_CREDENTIALS".to_owned(), filter.to_owned())]);
    let state = sdk_route(mock.address, SUPPLIED, ConfigLoader { lookup }, &endpoint).await;
    let _answer = post(routes(state), TEXT, status).await;
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 0);
    if status == StatusCode::OK {
        check_tokens(vec![mock.finish().unwrap()], &["supplied"]);
    } else {
        assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
    }
}

fn native_state(
    base: SocketAddr,
    credentials: &[(&str, &str)],
    endpoint: &Arc<IdentityEndpoint>,
) -> Arc<ServerState> {
    let rows = credentials.iter().map(|(name, auth)| {
        format!("- model_name: {name}\n  litellm_params: {{model: azure_ai/embed, api_base: http://{base}, azure_scope: custom, {auth}}}")
    }).collect::<Vec<_>>().join("\n");
    let config = super::config_for(&format!("model_list:\n{rows}"));
    let mut state = super::state_for(&config);
    let grants = mock_grants(&state, endpoint);
    Arc::get_mut(&mut state).unwrap().azure_runtime.grants = OnceCell::new_with(Some(grants));
    state
}

#[tokio::test]
async fn production_password_grant() {
    let mock = serve_each(vec![reply("200 OK", &[], FOUNDRY)]).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = native_state(mock.address, &[("emb", USER)], &endpoint);
    let _answer = post(routes(state), TEXT, StatusCode::OK).await;
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 1);
    check_tokens(mock.finish().unwrap(), &["password-token"]);
}

const FEDERATED: &str = "tenant_id: tenant, client_id: client, azure_ad_token: oidc/env/FIRST";

#[rstest]
#[case::service_principal(PRINCIPAL, &PRINCIPAL.replace("private-secret", "other-secret"))]
#[case::oidc(FEDERATED, &FEDERATED.replace("FIRST", "SECOND"))]
#[tokio::test]
async fn production_tokens_reuse_isolate_and_expire(#[case] first: &str, #[case] second: &str) {
    let mock = serve_each(vec![reply("200 OK", &[], FOUNDRY); 5]).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let rows = [("emb", first), ("next", second)];
    let state = native_state(mock.address, &rows, &endpoint);
    *state.shared.live_secrets.environment.lock().await = BTreeMap::from([
        ("FIRST".to_owned(), "first".to_owned()),
        ("SECOND".to_owned(), "second".to_owned()),
    ]);
    let app = routes(state);
    let send_at = async |name: &str, now: u32, posts: usize| {
        endpoint.now.store(now, Ordering::SeqCst);
        let _answer = post(app.clone(), &TEXT.replace("emb", name), StatusCode::OK).await;
        assert_eq!(endpoint.posts.load(Ordering::SeqCst), posts);
    };
    send_at("emb", 1, 1).await;
    send_at("emb", 2, 1).await;
    send_at("next", 3, 2).await;
    send_at("emb", 4, 2).await;
    send_at("emb", 3602, 3).await;
    check_tokens(
        mock.finish().unwrap(),
        &["first-0", "first-0", "second-1", "first-0", "first-2"],
    );
}

#[tokio::test]
async fn oidc_rate_limit_keeps_status_only() {
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = native_state(mock.address, &[("emb", FEDERATED)], &endpoint);
    let env = &state.shared.live_secrets.environment;
    env.lock()
        .await
        .insert("FIRST".to_owned(), "refused".to_owned());
    let body = post(routes(state), TEXT, StatusCode::TOO_MANY_REQUESTS).await;
    let decoded: ErrorEnvelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(decoded.error.code, "429");
    assert_eq!(decoded.error.error_type, "throttling_error");
    assert!(!String::from_utf8(body).unwrap().contains("private-secret"));
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 1);
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn grant_timeout_retains_capacity_until_exit() {
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let (release, wait) = mpsc::sync_channel(1);
    *endpoint.wait.lock().unwrap() = Some(wait);
    let auth = format!("{PRINCIPAL}, timeout: 0.5");
    let state = native_state(mock.address, &[("emb", &auth)], &endpoint);
    let slots = &state.azure_runtime.capacity;
    assert_eq!(slots.available_permits(), 4);
    let _others = slots.try_acquire_many(3).unwrap();
    let app = routes(Arc::clone(&state));
    let expect_timeout = async || {
        let call = post(app.clone(), TEXT, StatusCode::REQUEST_TIMEOUT);
        let _error = timeout(Duration::from_secs(3), call).await.unwrap();
        assert_eq!(endpoint.posts.load(Ordering::SeqCst), 1);
        assert_eq!(slots.available_permits(), 0);
    };
    expect_timeout().await;
    // The next request must time out in the queue while the first grant still owns its slot.
    expect_timeout().await;
    release.send(()).unwrap();
    let _free = timeout(Duration::from_secs(3), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::workload("WorkloadIdentityCredential", "ValueError")]
#[case::secret("ClientSecretCredential", "KeyError")]
#[case::password("UsernamePasswordCredential", "TypeError")]
#[case::managed_missing_client(MANAGED, "KeyError")]
#[tokio::test]
async fn sdk_construction_preserves_error_class(#[case] credential: &str, #[case] class: &str) {
    let lookup = BTreeMap::from([
        ("AZURE_CREDENTIAL".to_owned(), credential.to_owned()),
        ("AZURE_TENANT_ID".to_owned(), "tenant".to_owned()),
        (AUTHORITY_HOST.to_owned(), HTTPS_AUTHORITY.to_owned()),
        (TOKEN_FILE.to_owned(), "workload-file".to_owned()),
        (
            "AZURE_TOKEN_CREDENTIALS".to_owned(),
            "environmentcredential".to_owned(),
        ),
    ]);
    let loader = ConfigLoader { lookup };
    let config = loader.load("").unwrap();
    let resolver = Sources {
        server: super::state_for(&config),
        environment: loader.lookup,
        values: SecretSnapshot::default(),
    };
    let endpoint = Arc::new(IdentityEndpoint::default());
    let grants = mock_grants(&resolver.server, &endpoint);
    let sources = EmbeddingSources {
        live: resolver,
        grants,
        end: sleep(Duration::from_secs(30)).deadline(),
    };
    let Err(failure) = sources.sdk_refresh("custom") else {
        panic!("SDK construction must fail before token acquisition");
    };
    assert_eq!(failure.class, class);
    assert_eq!(failure.status, None);
    assert_eq!(failure.message, "Azure credential unavailable");
    assert!(sources.default_credential("custom").is_some());
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn invalid_principal_never_contacts_identity_or_embeddings() {
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let invalid = PRINCIPAL.replace("tenant_id: tenant", "tenant_id: bad/tenant");
    let state = native_state(mock.address, &[("emb", &invalid)], &endpoint);
    let error = post(routes(state), TEXT, StatusCode::UNAUTHORIZED).await;
    assert!(!String::from_utf8(error).unwrap().contains("private-secret"));
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 0);
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}

fn sdk_loader(
    credential: &str,
    variable: &str,
    path: &str,
) -> ConfigLoader<BTreeMap<String, String>> {
    let lookup = BTreeMap::from([
        ("AZURE_CREDENTIAL".to_owned(), credential.to_owned()),
        ("AZURE_TENANT_ID".to_owned(), "tenant".to_owned()),
        (CLIENT_ID.to_owned(), "client".to_owned()),
        (variable.to_owned(), path.to_owned()),
    ]);
    ConfigLoader { lookup }
}

const SUPPLIED: &str = "azure_ad_token: supplied";
const DEFAULT_CHAIN: &str = "DefaultAzureCredential";
const DEPLOYMENT: &str = "DeploymentIdentityCredential";
const MANAGED: &str = "ManagedIdentityCredential";
const CLIENT_ID: &str = "AZURE_CLIENT_ID";
const TOKEN_FILE: &str = "AZURE_FEDERATED_TOKEN_FILE";
const AUTHORITY_HOST: &str = "AZURE_AUTHORITY_HOST";
const POD_HOST: &str = "AZURE_POD_IDENTITY_AUTHORITY_HOST";
const HTTP_AUTHORITY: &str = "http://login.microsoftonline.us";
const HTTPS_AUTHORITY: &str = "https://login.microsoftonline.us";
const BARE_AUTHORITY: &str = "login.microsoftonline.us";

async fn sdk_route(
    base: SocketAddr,
    options: &str,
    loader: ConfigLoader<BTreeMap<String, String>>,
    endpoint: &Arc<IdentityEndpoint>,
) -> Arc<ServerState> {
    let row =
        format!("model: azure_ai/embed, api_base: http://{base}, azure_scope: custom, {options}");
    let yaml = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{{row}}}\nlitellm_settings: {{{REFRESH}}}"
    );
    let config = loader.load(&yaml).unwrap();
    let mut state = super::state_in(&config, loader.lookup.clone());
    *state.shared.live_secrets.environment.lock().await = loader.lookup;
    let grants = mock_grants(&state, endpoint);
    Arc::get_mut(&mut state).unwrap().azure_runtime.grants = OnceCell::new_with(Some(grants));
    state
}

#[rstest]
#[case::missing("missing", None, "OSError", StatusCode::UNAUTHORIZED)]
#[case::invalid_material("invalid", None, "ValueError", StatusCode::OK)]
#[case::password_required("encrypted", None, "TypeError", StatusCode::UNAUTHORIZED)]
#[case::unexpected_password("plain", Some("unexpected"), "TypeError", StatusCode::UNAUTHORIZED)]
#[case::incorrect_password("encrypted", Some("wrong"), "ValueError", StatusCode::OK)]
#[tokio::test]
async fn certificate_refresh_distinguishes_io_from_value_error(
    #[case] path: &str,
    #[case] password: Option<&str>,
    #[case] class: &str,
    #[case] status: StatusCode,
) {
    let mut loader = sdk_loader("CertificateCredential", "AZURE_CERTIFICATE_PATH", path);
    if let Some(value) = password {
        loader
            .lookup
            .insert("AZURE_CERTIFICATE_PASSWORD".to_owned(), value.to_owned());
    }
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = sdk_route(mock.address, SUPPLIED, loader, &endpoint).await;
    let resolver = Sources {
        server: Arc::clone(&state),
        environment: state.shared.live_secrets.environment.lock().await.clone(),
        values: SecretSnapshot::default(),
    };
    let grants = Arc::clone(state.azure_runtime.grants.get().unwrap());
    let construction = state.shared.http.tracker.spawn_blocking(move || {
        let sources = EmbeddingSources {
            live: resolver,
            grants,
            end: sleep(Duration::from_secs(30)).deadline(),
        };
        let Err(failure) = sources.sdk_refresh("custom") else {
            panic!("expected certificate construction to fail");
        };
        failure.class
    });
    assert_eq!(construction.await.unwrap(), class);
    let _answer = post(routes(state), TEXT, status).await;
    assert_eq!(endpoint.certificate_reads.load(Ordering::SeqCst), 2);
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 0);
    if status == StatusCode::OK {
        check_tokens(vec![mock.finish().unwrap()], &["supplied"]);
    } else {
        assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
    }
}

#[tokio::test]
async fn sdk_certificate_uses_injected_reader_and_id() {
    let loader = sdk_loader("CertificateCredential", "AZURE_CERTIFICATE_PATH", "plain");
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = sdk_route(mock.address, SUPPLIED, loader, &endpoint).await;
    let _answer = post(routes(state), TEXT, StatusCode::OK).await;
    assert_eq!(endpoint.certificate_reads.load(Ordering::SeqCst), 1);
    assert_eq!(endpoint.issued_ids.load(Ordering::SeqCst), 1);
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 1);
    check_tokens(vec![mock.finish().unwrap()], &["certificate-token"]);
}

#[tokio::test]
async fn sdk_arc_uses_injected_host_and_clock() {
    let mut loader = sdk_loader(DEFAULT_CHAIN, "IDENTITY_ENDPOINT", "http://arc.test/token");
    loader.lookup.remove(CLIENT_ID);
    loader
        .lookup
        .insert("IMDS_ENDPOINT".to_owned(), "http://imds.test".to_owned());
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = sdk_route(mock.address, SUPPLIED, loader, &endpoint).await;
    let _answer = post(routes(state), TEXT, StatusCode::OK).await;
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 2);
    assert_eq!(endpoint.clock_reads.load(Ordering::SeqCst), 1);
    check_tokens(vec![mock.finish().unwrap()], &["arc-token"]);
}

#[rstest]
#[case::direct(MANAGED, SUPPLIED, None)]
#[case::fallback("WorkloadIdentityCredential", "timeout: 10", None)]
#[case::managed_http(MANAGED, SUPPLIED, Some(HTTP_AUTHORITY))]
#[case::deployment_http(DEPLOYMENT, SUPPLIED, Some(HTTP_AUTHORITY))]
#[case::inferred_http("", SUPPLIED, Some(HTTP_AUTHORITY))]
#[tokio::test]
async fn sdk_imds_uses_injected_id_and_scheduler(
    #[case] credential: &str,
    #[case] options: &str,
    #[case] authority: Option<&str>,
) {
    // Without AZURE_FEDERATED_TOKEN_FILE the workload provider fails construction.
    let mut loader = sdk_loader(credential, POD_HOST, "http://imds.test");
    if credential.is_empty() {
        loader.lookup.remove("AZURE_CREDENTIAL");
    }
    if let Some(host) = authority {
        loader
            .lookup
            .insert(AUTHORITY_HOST.to_owned(), host.to_owned());
    }
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = sdk_route(mock.address, options, loader, &endpoint).await;
    let _answer = post(routes(state), TEXT, StatusCode::OK).await;
    assert_eq!(endpoint.workload_reads.load(Ordering::SeqCst), 0);
    assert_eq!(endpoint.issued_ids.load(Ordering::SeqCst), 1);
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 2);
    assert_eq!(
        endpoint.delays.lock().unwrap().as_slice(),
        [Duration::from_secs(3)]
    );
    check_tokens(vec![mock.finish().unwrap()], &["imds-token"]);
}

#[rstest]
#[case::chain(DEFAULT_CHAIN)]
#[case::single("WorkloadIdentityCredential")]
#[tokio::test]
async fn sdk_refresh_uses_injected_transport_and_clock(#[case] credential: &str) {
    let loader = sdk_loader(credential, TOKEN_FILE, "workload-file");
    let mock = serve_each(vec![reply("200 OK", &[], FOUNDRY); 3]).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = sdk_route(mock.address, SUPPLIED, loader, &endpoint).await;
    let app = routes(state);
    let _first = post(app.clone(), TEXT, StatusCode::OK).await;
    endpoint.now.store(1, Ordering::SeqCst);
    let _second = post(app.clone(), TEXT, StatusCode::OK).await;
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 2);
    endpoint.now.store(3601, Ordering::SeqCst);
    let _renewed = post(app, TEXT, StatusCode::OK).await;
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 3);
    assert!(endpoint.exchange_clock_reads.load(Ordering::SeqCst) >= 3);
    check_tokens(
        mock.finish().unwrap(),
        &["workload-0", "workload-1", "workload-2"],
    );
}

const HOSTED: &[(&str, &str)] = &[
    ("IDENTITY_ENDPOINT", "http://hosted.test/token"),
    ("IDENTITY_HEADER", "hosted-header"),
];
const MANAGED_ONLY: &[(&str, &str)] = &[("AZURE_TOKEN_CREDENTIALS", "managedidentitycredential")];
const RETAINED: (&str, usize) = ("supplied", 0);
const WORKLOAD: (&str, usize) = ("workload-0", 1);
const IMDS: (&str, usize) = ("imds-token", 2);

#[rstest]
#[case::bare("WorkloadIdentityCredential", BARE_AUTHORITY, None, &[], WORKLOAD)]
#[case::chain(DEFAULT_CHAIN, "login.microsoftonline.us/ ", None, &[], WORKLOAD)]
#[case::http("WorkloadIdentityCredential", HTTP_AUTHORITY, None, &[], RETAINED)]
#[case::insecure_chain(DEFAULT_CHAIN, HTTP_AUTHORITY, None, &[], RETAINED)]
#[case::missing_client(DEFAULT_CHAIN, HTTPS_AUTHORITY, Some(CLIENT_ID), &[], RETAINED)]
#[case::managed(MANAGED, HTTP_AUTHORITY, None, &[], RETAINED)]
#[case::deployment(DEPLOYMENT, HTTP_AUTHORITY, None, &[], RETAINED)]
#[case::managed_bare(MANAGED, BARE_AUTHORITY, None, &[], WORKLOAD)]
#[case::deployment_bare(DEPLOYMENT, BARE_AUTHORITY, None, &[], WORKLOAD)]
#[case::default_no_file(DEFAULT_CHAIN, HTTP_AUTHORITY, Some(TOKEN_FILE), &[], RETAINED)]
#[case::hosted_deployment(DEPLOYMENT, HTTP_AUTHORITY, None, HOSTED, RETAINED)]
#[case::managed_only(DEFAULT_CHAIN, HTTPS_AUTHORITY, Some(CLIENT_ID), MANAGED_ONLY, IMDS)]
#[case::hosted_managed(MANAGED, HTTP_AUTHORITY, None, HOSTED, ("hosted-token", 1))]
#[tokio::test]
async fn workload_construction_checks_authority_and_identity(
    #[case] credential: &str,
    #[case] authority: &str,
    #[case] omit: Option<&str>,
    #[case] extra: &[(&str, &str)],
    #[case] expected: (&str, usize),
) {
    let mut loader = sdk_loader(credential, TOKEN_FILE, "workload-file");
    let environment = &mut loader.lookup;
    environment.extend(
        extra
            .iter()
            .map(|&(key, value)| (key.to_owned(), value.to_owned())),
    );
    environment.insert(AUTHORITY_HOST.to_owned(), authority.to_owned());
    if let Some(name) = omit {
        environment.remove(name);
    }
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    let state = sdk_route(mock.address, SUPPLIED, loader, &endpoint).await;
    let _answer = post(routes(state), TEXT, StatusCode::OK).await;
    let (token, requests) = expected;
    check_tokens(vec![mock.finish().unwrap()], &[token]);
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), requests);
    if expected == IMDS {
        assert_eq!(endpoint.imds_timeouts.lock().unwrap().len(), requests);
        assert_eq!(endpoint.issued_ids.load(Ordering::SeqCst), 1);
    }
    let exchanges = endpoint.exchanges.lock().unwrap();
    if expected == WORKLOAD {
        assert_eq!(
            exchanges.as_slice(),
            ["https://login.microsoftonline.us/tenant/oauth2/v2.0/token"]
        );
    } else {
        assert!(exchanges.is_empty());
        assert_eq!(endpoint.workload_reads.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn imds_retry_cannot_outlive_the_grant_deadline() {
    let loader = sdk_loader(MANAGED, POD_HOST, "http://imds.test");
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let endpoint = Arc::new(IdentityEndpoint::default());
    endpoint.slow_imds.store(true, Ordering::SeqCst);
    let state = sdk_route(mock.address, "timeout: 0.5", loader, &endpoint).await;
    let slots = &state.azure_runtime.capacity;
    let _others = slots.try_acquire_many(3).unwrap();
    let app = routes(Arc::clone(&state));
    let _error = post(app.clone(), TEXT, StatusCode::REQUEST_TIMEOUT).await;
    let free = timeout(Duration::from_secs(2), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    drop(free);
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 1);
    let delays = endpoint.delays.lock().unwrap().clone();
    assert_eq!(delays.len(), 1);
    assert!(!delays[0].is_zero());
    assert!(endpoint.imds_timeouts.lock().unwrap()[0] <= Duration::from_millis(500));
    state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert(API_KEY.to_owned(), "live".to_owned());
    let _answer = post(app, TEXT, StatusCode::OK).await;
    check_tokens(vec![mock.finish().unwrap()], &["live"]);
}

#[tokio::test]
async fn sdk_workload_failure_redacts_the_chain_warning() {
    let loader = sdk_loader(DEFAULT_CHAIN, TOKEN_FILE, "rejected-file");
    let config = loader.load("").unwrap();
    let resolver = Sources {
        server: super::state_for(&config),
        environment: loader.lookup,
        values: SecretSnapshot::default(),
    };
    let endpoint = Arc::new(IdentityEndpoint::default());
    let grants = mock_grants(&resolver.server, &endpoint);
    let task = resolver.server.shared.http.tracker.clone();
    let logs = task
        .spawn_blocking(move || {
            let sources = EmbeddingSources {
                live: resolver,
                grants,
                end: sleep(Duration::from_secs(30)).deadline(),
            };
            let (buffer, _guard) = capture_logs(tracing::Level::WARN);
            let provider = sources.sdk_refresh("custom").unwrap();
            let failure = provider.token().unwrap_err();
            assert_eq!(failure.class, "ClientAuthenticationError");
            assert!(!failure.message.contains("private-assertion"));
            buffer.contents()
        })
        .await
        .unwrap();
    assert_eq!(endpoint.posts.load(Ordering::SeqCst), 1);
    assert_eq!(endpoint.workload_reads.load(Ordering::SeqCst), 1);
    assert!(logs.contains("WorkloadIdentityCredential"));
    assert!(!logs.contains("private-assertion"));
}

#[rstest]
#[case::key(API_KEY)]
#[case::token(AD_TOKEN)]
#[tokio::test(flavor = "multi_thread")]
async fn stalled_secret_read_keeps_grant_slot(#[case] name: &str) {
    let mock = serve(reply("200 OK", &[], FOUNDRY), Duration::ZERO).unwrap();
    let params = format!(
        "model: azure_ai/embed, api_base: http://{}, timeout: 0.5",
        mock.address
    );
    let config = super::config_for(&format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{{params}}}"
    ));
    let (chat, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let reader = Arc::new(RecordingReader::default());
    shared.live_secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![name.to_owned()]),
        Arc::default(),
    );
    let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
    let slots = &state.azure_runtime.capacity;
    let _others = slots.try_acquire_many(3).unwrap();
    let (ready, locked) = oneshot::channel();
    let (release, wait) = mpsc::sync_channel(1);
    let manager = Arc::clone(&reader);
    let holder = state.shared.http.tracker.spawn_blocking(move || {
        let _guard = manager.answers.lock().unwrap();
        ready.send(()).unwrap();
        wait.recv_timeout(Duration::from_secs(8)).unwrap();
    });
    locked.await.unwrap();
    let app = routes(Arc::clone(&state));
    let expect_timeout = async || {
        let call = post(app.clone(), TEXT, StatusCode::REQUEST_TIMEOUT);
        let _answer = timeout(Duration::from_secs(3), call).await.unwrap();
        assert_eq!(slots.available_permits(), 0);
        assert_eq!(reader.reads.lock().unwrap().as_slice(), [name]);
    };
    expect_timeout().await;
    expect_timeout().await;
    release.send(()).unwrap();
    holder.await.unwrap();
    let _free = timeout(Duration::from_secs(3), slots.acquire())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(mock.finish(), Err(FixtureError::NoRequest)));
}
