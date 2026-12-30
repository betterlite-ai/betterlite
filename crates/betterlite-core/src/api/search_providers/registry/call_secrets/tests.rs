#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup as _;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_openai::search::credentials::live::CallCredential;
use betterlite_secret_managers::cyberark::CyberArkSecretManager;
use betterlite_secret_managers::secret_contracts::stored_keys::StoredKeyWriter;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::conjur_http::ConjurHttpTransport;
use betterlite_secret_managers::secret_read_dispatch::http_transport::TlsVerification;
use betterlite_secret_managers::secret_read_dispatch::reqwest_exchange::ReqwestExchange;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_read_dispatch::vault_http::VaultHttpTransport;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_secret_managers::vault::HashicorpSecretManager;
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use super::CallSecrets;

const NO_CALL: CallCredential<'static> = CallCredential {
    api_key: None,
    api_base: None,
};
const CALLER_BASE: &str = "https://caller.example";

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn reader(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(map(pairs));
    Arc::new(recording)
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

fn live(recording: &Arc<RecordingReader>) -> LiveSecrets {
    live_with_reader(
        Arc::clone(recording),
        None,
        Arc::new(AsyncMutex::new(BTreeMap::new())),
    )
}

fn managed(
    system: KeyManagementSystem,
    client: SecretManagerClient,
    writer: Arc<dyn StoredKeyWriter>,
    hosted: &str,
) -> LiveSecrets {
    let lookup = SecretLookup::environment_only();
    *lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        system: Some(system),
        client,
        writer: Some(writer),
        settings: Some(SecretManagerSettings::default()),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: Some(vec![hosted.to_owned()]),
    }));
    LiveSecrets {
        lookup: Arc::new(lookup),
        environment: Arc::new(AsyncMutex::new(map(&[
            ("TAVILY_API_KEY", "map-key"),
            ("TAVILY_API_BASE", "https://map.example"),
        ]))),
    }
}

#[tokio::test]
async fn call_secrets_cold_vault_key() {
    let body = r#"{"data":{"data":{"key":"vault-key"}}}"#;
    let server = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let config = map(&[
        ("HCP_VAULT_ADDR", &format!("http://{}", server.address)),
        ("HCP_VAULT_TOKEN", "test-token"),
    ]);
    let transport = VaultHttpTransport {
        exchange: Arc::new(ReqwestExchange::default()),
        tls: TlsVerification::Enabled,
    };
    let vault =
        Arc::new(HashicorpSecretManager::new(&config, transport, Arc::new(Instant::now)).unwrap());
    let secrets = managed(
        KeyManagementSystem::HashicorpVault,
        SecretManagerClient::Vault(Arc::<HashicorpSecretManager<_>>::clone(&vault)),
        vault,
        "TAVILY_API_KEY",
    );
    let original = secrets.lookup.manager.read().unwrap().clone().unwrap();
    let startup = BTreeMap::new();
    let read = CallSecrets::read("tavily", &NO_CALL, &secrets, &startup)
        .await
        .unwrap();
    assert_eq!(read.lookup("TAVILY_API_KEY").as_deref(), Some("vault-key"));
    assert_eq!(
        read.lookup("TAVILY_API_BASE").as_deref(),
        Some("https://map.example")
    );
    let head = server.finish().unwrap().head;
    assert!(head.starts_with("GET /v1/secret/data/TAVILY_API_KEY "));
    let current = secrets.lookup.manager.read().unwrap().clone().unwrap();
    assert!(Arc::ptr_eq(&original, &current));
}

#[tokio::test]
async fn call_secrets_cold_conjur_base() {
    let server = serve_each(vec![
        reply("200 OK", &[], "token"),
        reply("200 OK", &[], "https://conjur.example"),
    ])
    .unwrap();
    let config = map(&[
        ("CYBERARK_API_BASE", &format!("http://{}", server.address)),
        ("CYBERARK_API_KEY", "test-key"),
    ]);
    let transport = ConjurHttpTransport {
        exchange: Arc::new(ReqwestExchange::default()),
    };
    let conjur =
        Arc::new(CyberArkSecretManager::new(&config, transport, Arc::new(Instant::now)).unwrap());
    let secrets = managed(
        KeyManagementSystem::Cyberark,
        SecretManagerClient::CyberArk(Arc::<CyberArkSecretManager<_>>::clone(&conjur)),
        conjur,
        "TAVILY_API_BASE",
    );
    let startup = BTreeMap::new();
    let read = CallSecrets::read("tavily", &NO_CALL, &secrets, &startup)
        .await
        .unwrap();
    assert_eq!(read.lookup("TAVILY_API_KEY").as_deref(), Some("map-key"));
    assert_eq!(
        read.lookup("TAVILY_API_BASE").as_deref(),
        Some("https://conjur.example")
    );
    let requests = server.finish().unwrap();
    let head = &requests.last().unwrap().head;
    assert!(head.starts_with("GET /secrets/default/variable/TAVILY_API_BASE "));
}

async fn asked(
    provider: &str,
    api_key: Option<&str>,
    api_base: Option<&str>,
    manager: &[(&str, &str)],
) -> Vec<String> {
    let recording = reader(manager);
    let key = api_key.map(SecretString::from);
    let call = CallCredential {
        api_key: key.as_ref(),
        api_base,
    };
    let startup = BTreeMap::new();
    CallSecrets::read(provider, &call, &live(&recording), &startup)
        .await
        .unwrap();
    reads(&recording)
}

#[tokio::test]
async fn call_secrets_caller_values_hide_the_startup_copy() {
    let recording = reader(&[("TAVILY_API_KEY", "sk-vault")]);
    let startup = map(&[
        ("TAVILY_API_KEY", "sk-startup"),
        ("TAVILY_API_BASE", "https://startup.example"),
    ]);
    let key = SecretString::from("sk-caller");
    let call = CallCredential {
        api_key: Some(&key),
        api_base: Some(CALLER_BASE),
    };
    let read = CallSecrets::read("tavily", &call, &live(&recording), &startup)
        .await
        .unwrap();
    assert_eq!(read.lookup("TAVILY_API_KEY"), None);
    assert_eq!(read.lookup("TAVILY_API_BASE"), None);
    assert!(reads(&recording).is_empty());
}

#[tokio::test]
async fn call_secrets_answers_stand_under_the_first_key_name() {
    let recording = reader(&[
        ("PARALLEL_API_KEY", "sk-second"),
        ("PARALLEL_AI_API_BASE", "https://parallel.internal"),
    ]);
    let startup = map(&[("PARALLEL_API_KEY", "sk-startup")]);
    let read = CallSecrets::read("parallel_ai", &NO_CALL, &live(&recording), &startup)
        .await
        .unwrap();
    assert_eq!(
        read.lookup("PARALLEL_AI_API_KEY").as_deref(),
        Some("sk-second")
    );
    assert_eq!(read.lookup("PARALLEL_API_KEY"), None);
    assert_eq!(
        read.lookup("PARALLEL_AI_API_BASE").as_deref(),
        Some("https://parallel.internal")
    );
}

#[rstest]
#[case::dataforseo_location_code("DEFAULT_DATAFORSEO_LOCATION_CODE", "2840")]
#[case::unrelated_name("BETTERLITE_UNRELATED", "kept")]
#[tokio::test]
async fn call_secrets_other_names_answer_from_the_startup_environment(
    #[case] name: &str,
    #[case] value: &str,
) {
    let recording = reader(&[]);
    let startup = map(&[(name, value)]);
    let read = CallSecrets::read("dataforseo", &NO_CALL, &live(&recording), &startup)
        .await
        .unwrap();
    assert_eq!(read.lookup(name).as_deref(), Some(value));
}

#[rstest]
#[case::caller_pair_with_a_base(Some("login:secret"), Some(CALLER_BASE), &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD"], &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD"])]
#[case::server_pair_with_a_base(None, Some(CALLER_BASE), &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD"], &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD", "DATAFORSEO_API_BASE"])]
#[case::plain_key_with_a_base(Some("sk-plain"), Some(CALLER_BASE), &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD"], &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD", "DATAFORSEO_API_BASE"])]
#[case::missing_password_with_a_base(None, Some(CALLER_BASE), &["DATAFORSEO_LOGIN"], &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD"])]
#[case::missing_login_with_a_base(None, Some(CALLER_BASE), &["DATAFORSEO_PASSWORD"], &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD"])]
#[case::caller_pair_without_a_base(Some("login:secret"), None, &[], &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD", "DATAFORSEO_API_BASE"])]
#[tokio::test]
async fn call_secrets_dataforseo_reads_the_login_pair_first(
    #[case] api_key: Option<&str>,
    #[case] api_base: Option<&str>,
    #[case] answered: &[&str],
    #[case] expected: &[&str],
) {
    let manager: Vec<(&str, &str)> = answered.iter().map(|name| (*name, "set")).collect();
    assert_eq!(
        asked("dataforseo", api_key, api_base, &manager).await,
        expected
    );
}

#[rstest]
#[case::caller_key(Some("sk-caller"), &[], &["GOOGLE_PSE_API_BASE", "GOOGLE_PSE_ENGINE_ID"])]
#[case::server_key(None, &[("GOOGLE_PSE_API_KEY", "sk-server")], &["GOOGLE_PSE_API_KEY", "GOOGLE_PSE_API_BASE", "GOOGLE_PSE_ENGINE_ID"])]
#[case::no_key(None, &[], &["GOOGLE_PSE_API_KEY", "GOOGLE_PSE_API_BASE"])]
#[case::empty_caller_key(Some(""), &[], &["GOOGLE_PSE_API_KEY", "GOOGLE_PSE_API_BASE"])]
#[tokio::test]
async fn call_secrets_google_pse_reads_the_engine_id_after_a_key(
    #[case] api_key: Option<&str>,
    #[case] manager: &[(&str, &str)],
    #[case] expected: &[&str],
) {
    assert_eq!(asked("google_pse", api_key, None, manager).await, expected);
}

#[rstest]
#[case::no_call_base(None, &["DUCKDUCKGO_API_BASE"])]
#[case::empty_call_base(Some(""), &["DUCKDUCKGO_API_BASE"])]
#[case::call_base(Some(CALLER_BASE), &[])]
#[tokio::test]
async fn call_secrets_duckduckgo_reads_only_its_base(
    #[case] api_base: Option<&str>,
    #[case] expected: &[&str],
) {
    assert_eq!(asked("duckduckgo", None, api_base, &[]).await, expected);
}

#[tokio::test]
async fn call_secrets_unmapped_provider_reads_nothing() {
    let recording = reader(&[("TAVILY_API_KEY", "sk-vault")]);
    let startup = map(&[("TAVILY_API_KEY", "sk-startup")]);
    let read = CallSecrets::read("nonesuch", &NO_CALL, &live(&recording), &startup)
        .await
        .unwrap();
    assert!(reads(&recording).is_empty());
    assert_eq!(read.lookup("TAVILY_API_KEY"), None);
}

#[rstest]
#[case::perplexity("perplexity", &["PERPLEXITYAI_API_KEY", "PERPLEXITY_API_BASE"], &["PERPLEXITYAI_API_KEY", "PERPLEXITY_API_BASE"])]
#[case::tavily("tavily", &["TAVILY_API_KEY", "TAVILY_API_BASE"], &["TAVILY_API_KEY", "TAVILY_API_BASE"])]
#[case::parallel_ai("parallel_ai", &["PARALLEL_AI_API_KEY", "PARALLEL_API_KEY", "PARALLEL_AI_API_BASE"], &["PARALLEL_AI_API_KEY", "PARALLEL_AI_API_BASE"])]
#[case::exa_ai("exa_ai", &["EXA_API_KEY", "EXA_API_BASE"], &["EXA_API_KEY", "EXA_API_BASE"])]
#[case::brave("brave", &["BRAVE_API_KEY", "BRAVE_API_BASE"], &["BRAVE_API_KEY", "BRAVE_API_BASE"])]
#[case::google_pse("google_pse", &["GOOGLE_PSE_API_KEY", "GOOGLE_PSE_API_BASE"], &["GOOGLE_PSE_API_KEY", "GOOGLE_PSE_API_BASE", "GOOGLE_PSE_ENGINE_ID"])]
#[case::dataforseo("dataforseo", &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD", "DATAFORSEO_API_BASE"], &["DATAFORSEO_LOGIN", "DATAFORSEO_PASSWORD", "DATAFORSEO_API_BASE"])]
#[case::firecrawl("firecrawl", &["FIRECRAWL_API_KEY", "FIRECRAWL_API_BASE"], &["FIRECRAWL_API_KEY", "FIRECRAWL_API_BASE"])]
#[case::fastcrw("fastcrw", &["CRW_API_KEY", "CRW_API_BASE"], &["CRW_API_KEY", "CRW_API_BASE"])]
#[case::searxng("searxng", &["SEARXNG_API_KEY", "SEARXNG_API_BASE"], &["SEARXNG_API_KEY", "SEARXNG_API_BASE"])]
#[case::linkup("linkup", &["LINKUP_API_KEY", "LINKUP_API_BASE"], &["LINKUP_API_KEY", "LINKUP_API_BASE"])]
#[case::duckduckgo("duckduckgo", &["DUCKDUCKGO_API_BASE"], &["DUCKDUCKGO_API_BASE"])]
#[case::searchapi("searchapi", &["SEARCHAPI_API_KEY", "SEARCHAPI_API_BASE"], &["SEARCHAPI_API_KEY", "SEARCHAPI_API_BASE"])]
#[case::serper("serper", &["SERPER_API_KEY", "SERPER_API_BASE"], &["SERPER_API_KEY", "SERPER_API_BASE"])]
#[case::you_com("you_com", &["YOUCOM_API_KEY", "YOUCOM_API_BASE"], &["YOUCOM_API_KEY", "YOUCOM_API_BASE"])]
#[case::apiserpent("apiserpent", &["APISERPENT_API_KEY", "APISERPENT_API_BASE"], &["APISERPENT_API_KEY", "APISERPENT_API_BASE"])]
#[case::tinyfish("tinyfish", &["TINYFISH_API_KEY", "TINYFISH_API_BASE"], &["TINYFISH_API_KEY", "TINYFISH_API_BASE"])]
#[case::nimble("nimble", &["NIMBLE_API_KEY", "NIMBLE_API_BASE"], &["NIMBLE_API_KEY", "NIMBLE_API_BASE"])]
#[tokio::test]
async fn call_secrets_every_provider_reads_its_key_names_then_its_base(
    #[case] provider: &str,
    #[case] unanswered: &[&str],
    #[case] answered: &[&str],
) {
    assert_eq!(asked(provider, None, None, &[]).await, unanswered);
    let manager: Vec<(&str, &str)> = unanswered.iter().map(|name| (*name, "set")).collect();
    assert_eq!(asked(provider, None, None, &manager).await, answered);
}
