#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::vertex_credential_sources::credential_source::{
    ConfiguredCredentials, CredentialSource,
};
use betterlite_config::vertex::VertexDispatchSettings;
use betterlite_http_fixture::error::FixtureError;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatDispatch as _, VertexChatFailure,
    VertexChatRequest, VertexEntry,
};
use betterlite_openai::chat_content::RefuseDownloads;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::gemini_http::call::VertexLlm;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use betterlite_vertex::token_refresh::CredentialRefresh;
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use super::execution::{composed, dispatch_settings, request};
use super::request_headers::{ANSWER, recorded};
use super::{CountingExecutor, client};
use crate::vertex_dispatch::live_reads::{CredentialsCause, LiveReadError};
use crate::vertex_dispatch::runtime::VertexChatRuntime;

const STUDIO_MODEL: &str = "gemini/gemini-2.5-flash";
const VERTEX_MODEL: &str = "gemini-2.5-flash";
const SERVICE_ACCOUNT: &str = r#"{"type": "service_account", "project_id": "oracle-project", "private_key": "oracle-key", "client_email": "vault@oracle-project.iam.gserviceaccount.com", "universe_domain": "oracle.example"}"#;

type LiveMap = Arc<AsyncMutex<BTreeMap<String, String>>>;

fn pairs(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// composed() over a read_only Vault manager that holds the answers, beside the live environment map the overlay writes
fn live_runtime(
    answers: &[(&str, &str)],
    hosted: Option<&[&str]>,
    environment: &[(&str, &str)],
) -> (
    VertexChatRuntime<RefuseDownloads>,
    Arc<RecordingReader>,
    LiveMap,
) {
    let reader = Arc::new(RecordingReader {
        answers: Mutex::new(pairs(answers)),
        reads: Mutex::new(Vec::new()),
    });
    let map: LiveMap = Arc::new(AsyncMutex::new(pairs(environment)));
    let mut runtime = composed();
    runtime.secrets = live_with_reader(
        Arc::clone(&reader),
        hosted.map(|names| names.iter().map(|name| (*name).to_owned()).collect()),
        Arc::clone(&map),
    );
    (runtime, reader, map)
}

fn asked(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// a deployment that pins none of the chain's values, so each link the entry reaches is read
fn unpinned(entry: VertexEntry, model: &str, api_base: Option<String>) -> VertexChatRequest {
    let mut call = request(model, false);
    call.entry = entry;
    call.project = None;
    call.location = None;
    call.credentials = None;
    call.api_base = api_base;
    call
}

async fn dispatched(
    runtime: &VertexChatRuntime<RefuseDownloads>,
    call: &VertexChatRequest,
    settings: &VertexDispatchSettings,
) -> Result<VertexChatAnswer, VertexChatFailure> {
    let transport = client();
    runtime
        .dispatch(VertexChatCall {
            request: call,
            settings,
            client: &transport,
        })
        .await
}

#[tokio::test]
async fn live_a_hosted_gemini_key_is_sent_and_a_rotated_one_reaches_the_next_call() {
    let hosted = ["GEMINI_API_KEY"];
    let answers = [("GEMINI_API_KEY", "vault-gemini-key")];
    let (runtime, reader, _) = live_runtime(&answers, Some(&hosted), &[]);
    let settings = dispatch_settings();
    let (first_base, first) = recorded(ANSWER);
    let first_call = unpinned(VertexEntry::Beta, STUDIO_MODEL, Some(first_base));
    dispatched(&runtime, &first_call, &settings)
        .await
        .expect("the first call answers");
    let first_head = first.finish().expect("the first request").head;
    assert!(
        first_head.contains("x-goog-api-key: vault-gemini-key"),
        "{first_head}"
    );
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            String::from("GEMINI_API_KEY"),
            String::from("rotated-gemini-key"),
        );
    let (second_base, second) = recorded(ANSWER);
    let second_call = unpinned(VertexEntry::Beta, STUDIO_MODEL, Some(second_base));
    dispatched(&runtime, &second_call, &settings)
        .await
        .expect("the second call answers");
    let second_head = second.finish().expect("the second request").head;
    assert!(
        second_head.contains("x-goog-api-key: rotated-gemini-key"),
        "{second_head}"
    );
    assert_eq!(asked(&reader), ["GEMINI_API_KEY", "GEMINI_API_KEY"]);
}

// get_api_key_from_env reads GOOGLE_API_KEY first, so a set one never sends GEMINI_API_KEY to the manager
#[tokio::test]
async fn live_a_google_key_in_the_map_wins_before_the_gemini_key_is_asked() {
    let hosted = ["GEMINI_API_KEY"];
    let answers = [("GEMINI_API_KEY", "vault-gemini-key")];
    let environment = [("GOOGLE_API_KEY", "map-google-key")];
    let (runtime, reader, _) = live_runtime(&answers, Some(&hosted), &environment);
    let (base, serving) = recorded(ANSWER);
    let call = unpinned(VertexEntry::Beta, STUDIO_MODEL, Some(base));
    dispatched(&runtime, &call, &dispatch_settings())
        .await
        .expect("the call answers");
    let head = serving.finish().expect("the request").head;
    assert!(head.contains("x-goog-api-key: map-google-key"), "{head}");
    assert!(asked(&reader).is_empty());
}

// _complete_vertex_ai_beta: project, location and credentials, then the key chain, then GEMINI_API_BASE
#[rstest]
#[case::palm_key(None, &[("PALM_API_KEY", "palm-key")], &["VERTEXAI_PROJECT", "VERTEXAI_LOCATION", "VERTEXAI_CREDENTIALS", "GOOGLE_API_KEY", "GEMINI_API_KEY", "PALM_API_KEY", "GEMINI_API_BASE"], "palm-key")]
#[case::call_key(Some("call-key"), &[], &["VERTEXAI_PROJECT", "VERTEXAI_LOCATION", "VERTEXAI_CREDENTIALS", "GEMINI_API_BASE"], "call-key")]
#[case::module_key(None, &[], &["VERTEXAI_PROJECT", "VERTEXAI_LOCATION", "VERTEXAI_CREDENTIALS", "GOOGLE_API_KEY", "GEMINI_API_KEY", "PALM_API_KEY", "GEMINI_API_BASE"], "settings-key")]
#[tokio::test]
async fn live_the_beta_chain_reads_its_names_in_order(
    #[case] call_key: Option<&str>,
    #[case] answers: &[(&str, &str)],
    #[case] expected: &[&str],
    #[case] sent: &str,
) {
    let (runtime, reader, _) = live_runtime(answers, None, &[]);
    let (base, serving) = recorded(ANSWER);
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("GEMINI_API_BASE"), base);
    let mut settings = dispatch_settings();
    settings.generic_api_key = Some(SecretString::from("settings-key"));
    let mut call = unpinned(VertexEntry::Beta, STUDIO_MODEL, None);
    call.api_key = call_key.map(SecretString::from);
    dispatched(&runtime, &call, &settings)
        .await
        .expect("the call answers");
    let head = serving.finish().expect("the request").head;
    assert!(head.contains(&format!("x-goog-api-key: {sent}")), "{head}");
    assert_eq!(asked(&reader), expected);
}

// the earlier tier of each normal-entry link that stops its get_secret read
#[derive(Clone, Copy)]
enum Given {
    Nothing,
    PinnedProject,
    SettingsLocation,
    DeploymentBase,
}

#[rstest]
#[case::nothing(Given::Nothing, &["VERTEXAI_PROJECT", "VERTEXAI_LOCATION", "VERTEXAI_CREDENTIALS", "VERTEXAI_API_BASE"])]
#[case::pinned_project(Given::PinnedProject, &["VERTEXAI_LOCATION", "VERTEXAI_CREDENTIALS", "VERTEXAI_API_BASE"])]
#[case::settings_location(Given::SettingsLocation, &["VERTEXAI_PROJECT", "VERTEXAI_CREDENTIALS", "VERTEXAI_API_BASE"])]
#[case::deployment_base(Given::DeploymentBase, &["VERTEXAI_PROJECT", "VERTEXAI_LOCATION", "VERTEXAI_CREDENTIALS"])]
#[tokio::test]
async fn live_a_vertex_chain_reads_only_the_names_its_tiers_leave_unset(
    #[case] given: Given,
    #[case] expected: &[&str],
) {
    let (base, serving) = recorded(ANSWER);
    let answers = [
        ("VERTEXAI_PROJECT", "oracle-project"),
        ("VERTEXAI_LOCATION", "us-central1"),
        ("VERTEXAI_API_BASE", base.as_str()),
    ];
    let (runtime, reader, _) = live_runtime(&answers, None, &[]);
    let mut settings = dispatch_settings();
    let mut call = unpinned(VertexEntry::Normal, VERTEX_MODEL, None);
    match given {
        Given::Nothing => {}
        Given::PinnedProject => call.project = Some(String::from("oracle-project")),
        Given::SettingsLocation => settings.location = Some(String::from("us-central1")),
        Given::DeploymentBase => call.api_base = Some(base),
    }
    dispatched(&runtime, &call, &settings)
        .await
        .expect("the call answers");
    serving.finish().expect("the request reached the read base");
    assert_eq!(asked(&reader), expected);
}

#[tokio::test]
async fn live_vertexai_credentials_from_the_manager_sign_the_call() {
    let hosted = ["VERTEXAI_CREDENTIALS"];
    let answers = [("VERTEXAI_CREDENTIALS", SERVICE_ACCOUNT)];
    let (mut runtime, reader, _) = live_runtime(&answers, Some(&hosted), &[]);
    let counting = Arc::new(CountingExecutor::new());
    let executor: Arc<dyn CredentialExecutor> = Arc::<CountingExecutor>::clone(&counting);
    let cache = Arc::new(CredentialCache::new(Arc::new(SystemClock), executor));
    let refresh = Arc::new(CredentialRefresh::new(
        Arc::clone(&cache),
        TaskTracker::new(),
    ));
    runtime.llm = VertexLlm { cache, refresh };
    let (base, serving) = recorded(ANSWER);
    let mut call = unpinned(VertexEntry::Normal, VERTEX_MODEL, Some(base));
    call.project = Some(String::from("oracle-project"));
    call.location = Some(String::from("us-central1"));
    dispatched(&runtime, &call, &dispatch_settings())
        .await
        .expect("the signed call answers");
    let head = serving.finish().expect("the request").head;
    assert!(
        head.contains("authorization: Bearer oracle-access-token"),
        "{head}"
    );
    let loaded = counting
        .credentials
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let [Some(ConfiguredCredentials::Source(CredentialSource::ServiceAccount(account)))] =
        loaded.as_slice()
    else {
        panic!("the manager's service account reaches the credential load");
    };
    assert_eq!(
        account.client_email,
        "vault@oracle-project.iam.gserviceaccount.com"
    );
    assert_eq!(asked(&reader), ["VERTEXAI_CREDENTIALS"]);
}

// the overlay writes the live map after startup, and the next call reads GEMINI_API_BASE from it
#[tokio::test]
async fn live_a_gemini_base_written_after_the_build_is_the_next_calls_base() {
    let hosted = ["GEMINI_API_KEY"];
    let answers = [("GEMINI_API_KEY", "vault-gemini-key")];
    let (runtime, _, map) = live_runtime(&answers, Some(&hosted), &[]);
    let (base, serving) = recorded(ANSWER);
    map.lock()
        .await
        .insert(String::from("GEMINI_API_BASE"), base);
    let call = unpinned(VertexEntry::Beta, STUDIO_MODEL, None);
    dispatched(&runtime, &call, &dispatch_settings())
        .await
        .expect("the call reaches the written base");
    let head = serving.finish().expect("the request").head;
    assert!(head.contains("x-goog-api-key: vault-gemini-key"), "{head}");
}

// a boolean where a text belongs and an unreadable manager document both stop the call before any upstream request
#[rstest]
#[case::boolean_project(&[("VERTEXAI_PROJECT", "True")], &[], "VERTEXAI_PROJECT", "true")]
#[case::unreadable_credentials(&[], &[("VERTEXAI_CREDENTIALS", r#"{"type": "authorized_user", "client_id": "leaked-client"}"#)], "VERTEXAI_CREDENTIALS", "leaked-client")]
#[tokio::test]
async fn live_a_failed_read_answers_500_naming_only_the_variable(
    #[case] environment: &[(&str, &str)],
    #[case] answers: &[(&str, &str)],
    #[case] named: &str,
    #[case] hidden: &str,
) {
    let hosted = ["VERTEXAI_CREDENTIALS"];
    let (runtime, _, _) = live_runtime(answers, Some(&hosted), environment);
    let (base, serving) = recorded(ANSWER);
    let call = unpinned(VertexEntry::Normal, VERTEX_MODEL, Some(base));
    let failure = dispatched(&runtime, &call, &dispatch_settings()).await;
    let Err(VertexChatFailure::Rejected {
        status, message, ..
    }) = failure
    else {
        panic!("a failed read is a rejection");
    };
    assert_eq!(status, 500);
    assert!(message.contains(named), "{message}");
    assert!(!message.to_lowercase().contains(hidden), "{message}");
    assert!(matches!(serving.finish(), Err(FixtureError::NoRequest)));
}

// a lookup failure carries the variable's name and the lookup's cause, never an answered value
#[test]
fn live_read_errors_name_the_variable() {
    let lookup = LiveReadError::Text(SecretTextError::Lookup {
        name: String::from("VERTEXAI_CREDENTIALS"),
        source: SecretLookupError::CircleCiTokenMissing,
    });
    assert_eq!(
        lookup.to_string(),
        "the secret VERTEXAI_CREDENTIALS could not be read"
    );
    let key = LiveReadError::Key {
        source: SecretLookupError::CircleCiTokenMissing,
    };
    assert!(key.to_string().contains("GOOGLE_API_KEY or GEMINI_API_KEY"));
}

// serde quotes the scalar it refused, so the warn chain under a credentials failure ends at serde's category and position
#[test]
fn live_a_refused_credential_scalar_stays_out_of_the_warn_chain() {
    let document = r#"{"type": "service_account", "private_key": 4242, "client_email": "vault@oracle-project.iam.gserviceaccount.com"}"#;
    let refused = ConfiguredCredentials::from_text(String::from(document))
        .expect_err("an integer private_key is refused");
    let error = LiveReadError::Credentials {
        source: CredentialsCause::from(refused),
    };
    let cause = error
        .source()
        .expect("the credentials failure keeps a cause");
    let text = cause.to_string();
    assert!(
        text.starts_with("the document did not decode: a data error at line 1, column "),
        "{text}"
    );
    assert!(!text.contains("4242"), "{text}");
    assert!(cause.source().is_none());
}

// a type no Google auth SDK builder takes is the manager's text too, so the warn chain says only that the type has none
#[rstest]
#[case::gdch("gdch_service_account")]
#[case::external_authorized_user("external_account_authorized_user")]
fn live_an_unbuilt_credential_type_stays_out_of_the_warn_chain(#[case] kind: &str) {
    let document = format!(r#"{{"type": "{kind}", "project_id": "oracle-project"}}"#);
    let refused =
        ConfiguredCredentials::from_text(document).expect_err("no builder takes the type");
    let error = LiveReadError::Credentials {
        source: CredentialsCause::from(refused),
    };
    let cause = error
        .source()
        .expect("the credentials failure keeps a cause");
    assert_eq!(
        cause.to_string(),
        "the document names a credential type with no Google auth SDK builder"
    );
    assert!(!error.to_string().contains(kind));
    assert!(cause.source().is_none());
}
