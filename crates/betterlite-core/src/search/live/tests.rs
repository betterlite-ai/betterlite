#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::search::records::SearchResponse;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tokio::sync::Mutex as AsyncMutex;

use super::{LiveSearch, asearch_live};
use crate::api::search_providers::registry::error::SearchConfigError;
use crate::search::SearchRequest;
use crate::search::error::{SearchCallError, SearchFailure};
use crate::search::support::{Harness, json, request};

const BRAVE_ANSWER: &str =
    r#"{"web":{"results":[{"title":"w","url":"https://w.test","description":"web"}]}}"#;
const KEY_NAME: &str = "BRAVE_API_KEY";
const BASE_NAME: &str = "BRAVE_API_BASE";

fn reader(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

// only the key goes to the manager, so the base comes from the live map the test points at its upstream
fn live(recording: &Arc<RecordingReader>, base: &str) -> LiveSecrets {
    let environment = BTreeMap::from([(BASE_NAME.to_owned(), base.to_owned())]);
    live_with_reader(
        Arc::clone(recording),
        Some(vec![KEY_NAME.to_owned()]),
        Arc::new(AsyncMutex::new(environment)),
    )
}

fn brave_search(query: &str) -> SearchRequest {
    let mut search = request(query, "");
    search.api_key = None;
    search.api_base = None;
    search
}

async fn search_live(
    search: &SearchRequest,
    secrets: &LiveSecrets,
    startup: &BTreeMap<String, String>,
) -> Result<SearchResponse, SearchFailure<SearchConfigError>> {
    Harness::new()
        .run(async |transport, log| {
            let live = LiveSearch {
                secrets,
                environment: startup,
                transport,
            };
            asearch_live(search, &live, log).await
        })
        .await
}

async fn sent_token(secrets: &LiveSecrets) -> String {
    let served =
        serve(reply("200 OK", &[], BRAVE_ANSWER), Duration::ZERO).expect("the fixture serves");
    secrets
        .environment
        .lock()
        .await
        .insert(BASE_NAME.to_owned(), format!("http://{}", served.address));
    search_live(&brave_search(r#""rust""#), secrets, &BTreeMap::new())
        .await
        .unwrap();
    let head = served.finish().expect("the fixture answers").head;
    subscription_token(&head).to_owned()
}

fn subscription_token(head: &str) -> &str {
    head.lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("x-subscription-token"))
        .map_or("", |(_, value)| value.trim())
}

#[tokio::test]
async fn live_search_sends_the_key_only_the_reader_answers() {
    let recording = reader(&[(KEY_NAME, "sk-vault-brave")]);
    let secrets = live(&recording, "http://127.0.0.1:9");
    assert_eq!(sent_token(&secrets).await, "sk-vault-brave");
    assert_eq!(reads(&recording), [KEY_NAME]);
}

#[tokio::test]
async fn live_search_reads_a_changed_answer_on_the_next_call() {
    let recording = reader(&[(KEY_NAME, "sk-before")]);
    let secrets = live(&recording, "http://127.0.0.1:9");
    assert_eq!(sent_token(&secrets).await, "sk-before");
    recording
        .answers
        .lock()
        .unwrap()
        .insert(KEY_NAME.to_owned(), "sk-after".to_owned());
    assert_eq!(sent_token(&secrets).await, "sk-after");
    assert_eq!(reads(&recording), [KEY_NAME, KEY_NAME]);
}

#[tokio::test]
async fn live_search_never_takes_the_key_from_the_startup_copy() {
    let recording = reader(&[]);
    let secrets = live(&recording, "http://127.0.0.1:9");
    let startup = BTreeMap::from([(KEY_NAME.to_owned(), "sk-startup".to_owned())]);
    let failure = search_live(&brave_search(r#""rust""#), &secrets, &startup)
        .await
        .unwrap_err();
    assert!(matches!(failure.error, SearchCallError::Http(_)));
    assert!(failure.to_string().contains("BRAVE_API_KEY is not set"));
    assert_eq!(reads(&recording), [KEY_NAME]);
}

#[tokio::test]
async fn live_search_checks_live_base() {
    let served = serve(reply("200 OK", &[], BRAVE_ANSWER), Duration::ZERO).unwrap();
    let base = format!("http://{}", served.address);
    let recording = reader(&[(KEY_NAME, "vault-brave"), (BASE_NAME, &base)]);
    let secrets = live_with_reader(Arc::clone(&recording), None, Arc::default());
    let mut search = brave_search(r#""rust""#);
    search.api_base = Some(base);
    search_live(&search, &secrets, &BTreeMap::new())
        .await
        .unwrap();
    let sent = served.finish().unwrap();
    assert_eq!(subscription_token(&sent.head), "vault-brave");
    assert_eq!(reads(&recording), [KEY_NAME, BASE_NAME]);
}

#[tokio::test]
async fn live_search_rejects_stale_base() {
    let served = serve(reply("200 OK", &[], BRAVE_ANSWER), Duration::ZERO).unwrap();
    let base = format!("http://{}", served.address);
    let startup = BTreeMap::from([(BASE_NAME.to_owned(), base.clone())]);
    let recording = reader(&[(KEY_NAME, "vault-brave")]);
    let secrets = live_with_reader(Arc::clone(&recording), None, Arc::default());
    let mut search = brave_search(r#""rust""#);
    search.api_base = Some(base);
    let failure = search_live(&search, &secrets, &startup).await.unwrap_err();
    assert!(
        failure
            .to_string()
            .contains("refusing to send the server-configured BRAVE_API_KEY")
    );
    assert!(!failure.to_string().contains("vault-brave"));
    assert_eq!(reads(&recording), [KEY_NAME, BASE_NAME]);
    assert!(matches!(served.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn live_search_refuses_a_query_before_any_read() {
    let recording = reader(&[(KEY_NAME, "sk-vault-brave")]);
    let secrets = live(&recording, "http://127.0.0.1:9");
    let mut search = brave_search(r#""rust""#);
    search.query = json("7");
    let failure = search_live(&search, &secrets, &BTreeMap::new())
        .await
        .unwrap_err();
    assert!(matches!(failure.error, SearchCallError::Query(_)));
    assert!(matches!(failure.class, ErrorClass::BadRequest(_)));
    assert!(reads(&recording).is_empty());
}
