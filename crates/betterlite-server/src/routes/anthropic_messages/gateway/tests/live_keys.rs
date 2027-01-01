#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use betterlite_core::edenai_messages::descriptor;
use betterlite_core::json_messages_policy::JsonMessagesPolicy;
use betterlite_core::messages_host_binding::MessagesHostConfig;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve_each;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_provider::api::messages_native_prepare::anthropic_send::send::TargetCall;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::http_transport::TlsVerification;
use betterlite_secret_managers::secret_read_dispatch::reqwest_exchange::ReqwestExchange;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_read_dispatch::vault_http::VaultHttpTransport;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_secret_managers::vault::HashicorpSecretManager;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::time::Instant;

use super::super::live_keys::sources;
use super::{GatewayMessagesDispatch, MESSAGE, answering, clock, load, no_interceptors, object};
use crate::messages_call::outcome::MessagesDispatch as _;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;

const CLAUDE: &str = "anthropic/claude-3-haiku-20240307";
const KEY: &str = "ANTHROPIC_API_KEY";

struct Gateway {
    state: ServerState,
    dispatch: GatewayMessagesDispatch,
    reader: Arc<RecordingReader>,
    data: JsonMap,
}

fn gateway(model: &str, base: &str, key: Option<&str>, hosted: &[&str]) -> Gateway {
    let credential = key.map_or_else(String::new, |value| format!(r#","api_key":"{value}""#));
    let params = format!(r#"{{"model":"{model}","api_base":"{base}"{credential}}}"#);
    let config = load(&format!(
        "model_list:\n  - model_name: live\n    litellm_params: {params}\n"
    ));
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let reader = Arc::new(RecordingReader::default());
    shared.live_secrets = live_with_reader(
        Arc::clone(&reader),
        Some(hosted.iter().map(|name| (*name).to_owned()).collect()),
        Arc::default(),
    );
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let mut data = object(&params);
    data.extend(object(
        r#"{"max_tokens":16,"messages":[{"role":"user","content":"hello"}]}"#,
    ));
    Gateway {
        dispatch: GatewayMessagesDispatch::new(&state, no_interceptors(), clock()),
        state,
        reader,
        data,
    }
}

fn assert_credential(request: &Request, expected: &str) {
    let credentials: Vec<_> = request
        .head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| {
            name.eq_ignore_ascii_case("x-api-key") || name.eq_ignore_ascii_case("authorization")
        })
        .map(|(name, value)| format!("{}: {}", name.to_ascii_lowercase(), value.trim()))
        .collect();
    assert_eq!(credentials, [expected]);
}

fn install_vault(secrets: &LiveSecrets, address: SocketAddr, name: &str) {
    let environment = BTreeMap::from([
        ("HCP_VAULT_ADDR".to_owned(), format!("http://{address}")),
        ("HCP_VAULT_TOKEN".to_owned(), "fixture-token".to_owned()),
    ]);
    let transport = VaultHttpTransport {
        exchange: Arc::new(ReqwestExchange::default()),
        tls: TlsVerification::Enabled,
    };
    let vault = Arc::new(
        HashicorpSecretManager::new(&environment, transport, Arc::new(Instant::now)).unwrap(),
    );
    let reader = Arc::clone(&vault);
    *secrets.lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Vault(reader),
        writer: Some(vault),
        system: Some(KeyManagementSystem::HashicorpVault),
        settings: Some(SecretManagerSettings::default()),
        hosted_keys: Some(vec![name.to_owned()]),
        access_mode: SecretAccessMode::ReadOnly,
    }));
}

#[rstest]
#[case::anthropic(CLAUDE, KEY, "x-api-key: vault-only")]
#[case::deepseek("deepseek/deepseek-chat", "DEEPSEEK_API_KEY", "x-api-key: vault-only")]
#[case::eden(
    "edenai/google/gemini-2.5-pro",
    "EDENAI_API_KEY",
    "authorization: Bearer vault-only"
)]
#[tokio::test]
async fn live_keys_uncached_vault(#[case] model: &str, #[case] name: &str, #[case] header: &str) {
    let vault = answering(r#"{"data":{"data":{"key":"vault-only"}}}"#);
    let upstream = answering(MESSAGE);
    let setup = gateway(
        model,
        &format!("http://{}", upstream.address),
        None,
        &[name],
    );
    install_vault(&setup.state.shared.live_secrets, vault.address, name);
    setup.dispatch.dispatch(setup.data, None).await.unwrap();
    assert_eq!(
        vault.finish().unwrap().line,
        format!("GET /v1/secret/data/{name} HTTP/1.1")
    );
    assert_credential(&upstream.finish().unwrap(), header);
    assert!(setup.reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_keys_rotate_on_next_call() {
    let response = reply("200 OK", &[("content-type", "application/json")], MESSAGE);
    let upstream = serve_each(vec![response.clone(), response]).unwrap();
    let setup = gateway(
        CLAUDE,
        &format!("http://{}", upstream.address),
        None,
        &[KEY],
    );
    setup
        .reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), "first".to_owned());
    setup
        .dispatch
        .dispatch(setup.data.clone(), None)
        .await
        .unwrap();
    setup
        .reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), "second".to_owned());
    setup.dispatch.dispatch(setup.data, None).await.unwrap();
    let requests = upstream.finish().unwrap();
    let [first, second] = requests.as_slice() else {
        panic!("expected both calls");
    };
    assert_credential(first, "x-api-key: first");
    assert_credential(second, "x-api-key: second");
    assert_eq!(*setup.reader.reads.lock().unwrap(), [KEY, KEY]);
}

#[rstest]
#[case::deepseek("deepseek/deepseek-chat", "DEEPSEEK_API_KEY", &["DEEPSEEK_API_KEY"], "x-api-key: managed")]
#[case::tencent("tencent/hunyuan-turbos", KEY, &["TENCENT_API_KEY", KEY], "x-api-key: managed")]
#[case::minimax("minimax/MiniMax-M2", "MINIMAX_API_KEY", &["MINIMAX_API_KEY"], "x-api-key: managed")]
#[case::eden("edenai/google/gemini-2.5-pro", "EDENAI_API_KEY", &["EDENAI_API_KEY", "EDENAI_API_BASE"], "authorization: Bearer managed")]
#[case::token(CLAUDE, "ANTHROPIC_AUTH_TOKEN", &[KEY, "ANTHROPIC_AUTH_TOKEN"], "authorization: Bearer managed")]
#[tokio::test]
async fn live_keys_host_header(
    #[case] model: &str,
    #[case] name: &str,
    #[case] expected: &[&str],
    #[case] header: &str,
) {
    let upstream = answering(MESSAGE);
    let setup = gateway(
        model,
        &format!("http://{}", upstream.address),
        None,
        expected,
    );
    setup
        .reader
        .answers
        .lock()
        .unwrap()
        .insert(name.to_owned(), "managed".to_owned());
    setup.dispatch.dispatch(setup.data, None).await.unwrap();
    assert_credential(&upstream.finish().unwrap(), header);
    assert_eq!(setup.reader.reads.lock().unwrap().as_slice(), expected);
}

#[tokio::test]
async fn live_keys_eden_empty_key() {
    let upstream = answering(MESSAGE);
    let names = ["EDENAI_API_KEY", "EDENAI_API_BASE"];
    let mut setup = gateway(
        "edenai/google/gemini-2.5-pro",
        &format!("http://{}", upstream.address),
        None,
        &names,
    );
    setup
        .reader
        .answers
        .lock()
        .unwrap()
        .insert("EDENAI_API_KEY".to_owned(), String::new());
    setup.data.extend(object(
        r#"{"extra_headers":{"Authorization":"Bearer forwarded"}}"#,
    ));
    setup.dispatch.dispatch(setup.data, None).await.unwrap();
    assert_eq!(
        *setup.reader.reads.lock().unwrap(),
        ["EDENAI_API_KEY", "EDENAI_API_KEY", "EDENAI_API_BASE"]
    );
    assert_credential(
        &upstream.finish().unwrap(),
        "authorization: Bearer forwarded",
    );
}

#[tokio::test]
async fn live_keys_unhosted_environment() {
    let upstream = answering(MESSAGE);
    let setup = gateway(
        CLAUDE,
        &format!("http://{}", upstream.address),
        None,
        &["OTHER"],
    );
    setup
        .state
        .shared
        .live_secrets
        .environment
        .lock()
        .await
        .insert(KEY.to_owned(), "live".to_owned());
    setup.dispatch.dispatch(setup.data, None).await.unwrap();
    assert_credential(&upstream.finish().unwrap(), "x-api-key: live");
    assert!(setup.reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_keys_explicit_row() {
    let upstream = answering(MESSAGE);
    let setup = gateway(
        CLAUDE,
        &format!("http://{}", upstream.address),
        Some("row-key"),
        &[KEY, "ANTHROPIC_API_BASE"],
    );
    setup.dispatch.dispatch(setup.data, None).await.unwrap();
    assert_credential(&upstream.finish().unwrap(), "x-api-key: row-key");
    assert!(setup.reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_keys_lookup_failure() {
    let setup = gateway(CLAUDE, "https://unused.test", None, &[]);
    let host = setup.dispatch.parts.host.as_ref().unwrap().current();
    let mut policy = JsonMessagesPolicy {
        descriptor: descriptor(),
    };
    "oidc/circleci/audience".clone_into(&mut policy.descriptor.config.api_key_env);
    let config = MessagesHostConfig::Json(Box::new(policy));
    let input = TargetCall {
        model: "test",
        provider: "edenai",
        headers: IndexMap::new(),
        optional_params: &IndexMap::new(),
        messages: &[],
        api_key: None,
        api_base: None,
    };
    let Err(failure) = sources(&host, &config, &input).await else {
        panic!("a failed credential lookup must stop preparation");
    };
    assert_eq!(failure.class, "Exception");
    assert_eq!(
        failure.message,
        SecretLookupError::CircleCiTokenMissing.to_string()
    );
    assert!(setup.reader.reads.lock().unwrap().is_empty());
}
