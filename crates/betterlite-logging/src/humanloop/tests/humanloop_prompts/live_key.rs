use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tokio::sync::Mutex as AsyncMutex;

use super::support::{
    FakeClock, FakeTransport, PROMPT_BODY, Recorded, fake_clock, json, params, replying, request,
    resolve_settings,
};
use crate::humanloop::logger::{ChatCompletionPrompt, HumanloopError, HumanloopLogger};
use crate::humanloop::settings::API_KEY_VARIABLE;

const KEY_HEADER: &str = "X-Api-Key";

fn reader(key: &str) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording
        .answers
        .lock()
        .expect("the answers lock")
        .insert(API_KEY_VARIABLE.to_owned(), key.to_owned());
    Arc::new(recording)
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().expect("the reads lock").clone()
}

fn managed(recording: &Arc<RecordingReader>) -> LiveSecrets {
    live_with_reader(
        Arc::clone(recording),
        Some(vec![API_KEY_VARIABLE.to_owned()]),
        Arc::default(),
    )
}

fn mapped(variables: &[(&str, &str)]) -> LiveSecrets {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

fn over(
    transport: FakeTransport,
    clock: &FakeClock,
    secrets: LiveSecrets,
) -> HumanloopLogger<FakeTransport, FakeClock> {
    HumanloopLogger::new(
        resolve_settings(None).expect("settings"),
        transport,
        clock.clone(),
        secrets,
    )
}

fn sent_keys(recorded: &Recorded) -> Vec<String> {
    recorded
        .lock()
        .expect("lock")
        .iter()
        .filter_map(|fetch| fetch.headers.get(KEY_HEADER).cloned())
        .collect()
}

async fn prompt(
    logger: &HumanloopLogger<FakeTransport, FakeClock>,
    prompt_id: Option<&str>,
    dynamic: &str,
) -> Result<ChatCompletionPrompt, HumanloopError<io::Error>> {
    let dynamic_params = json(dynamic);
    let variables = params(r#"{"name": "Bob"}"#);
    logger
        .get_chat_completion_prompt(request(prompt_id, Some(&variables), &dynamic_params))
        .await
}

#[tokio::test]
async fn live_key_manager_value_reaches_the_fetch() {
    let recording = reader("hl-vault-key");
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = over(transport, &fake_clock(), managed(&recording));
    prompt(&logger, Some("pr_abc123"), "{}")
        .await
        .expect("the prompt compiles");
    assert_eq!(sent_keys(&recorded), vec!["hl-vault-key".to_owned()]);
    assert_eq!(reads(&recording), vec![API_KEY_VARIABLE.to_owned()]);
}

#[tokio::test]
async fn live_key_changed_answer_reaches_the_next_call() {
    let recording = reader("hl-first-key");
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = over(transport, &fake_clock(), managed(&recording));
    prompt(&logger, Some("pr_first"), "{}")
        .await
        .expect("the first prompt compiles");
    recording
        .answers
        .lock()
        .expect("the answers lock")
        .insert(API_KEY_VARIABLE.to_owned(), "hl-second-key".to_owned());
    prompt(&logger, Some("pr_second"), "{}")
        .await
        .expect("the second prompt compiles");
    assert_eq!(
        sent_keys(&recorded),
        vec!["hl-first-key".to_owned(), "hl-second-key".to_owned()]
    );
}

#[tokio::test]
async fn live_key_dynamic_key_records_no_read() {
    let recording = reader("hl-vault-key");
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = over(transport, &fake_clock(), managed(&recording));
    prompt(
        &logger,
        Some("pr_abc123"),
        r#"{"humanloop_api_key": "request-key"}"#,
    )
    .await
    .expect("the prompt compiles");
    assert_eq!(sent_keys(&recorded), vec!["request-key".to_owned()]);
    assert!(reads(&recording).is_empty());
}

#[tokio::test]
async fn live_key_unset_everywhere_passes_the_messages_through() {
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = over(transport, &fake_clock(), mapped(&[]));
    let outcome = prompt(&logger, Some("pr_abc123"), "{}")
        .await
        .expect("the request passes through");
    assert_eq!(
        outcome.messages,
        vec![json(r#"{"role": "user", "content": "caller message"}"#)]
    );
    assert!(recorded.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn live_key_is_read_before_the_prompt_id_check() {
    let recording = reader("hl-vault-key");
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = over(transport, &fake_clock(), managed(&recording));
    let error = prompt(&logger, None, "{}")
        .await
        .expect_err("the prompt id is missing");
    assert!(matches!(error, HumanloopError::MissingPromptId));
    assert_eq!(reads(&recording), vec![API_KEY_VARIABLE.to_owned()]);
    assert!(recorded.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn live_key_empty_text_fetches_and_a_bool_passes_through() {
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = over(transport, &fake_clock(), mapped(&[(API_KEY_VARIABLE, "")]));
    prompt(&logger, Some("pr_abc123"), "{}")
        .await
        .expect("the empty key fetches");
    assert_eq!(sent_keys(&recorded), vec![String::new()]);
    let (flag_transport, flag_recorded) = replying(200, PROMPT_BODY);
    let flagged = over(
        flag_transport,
        &fake_clock(),
        mapped(&[(API_KEY_VARIABLE, "true")]),
    );
    prompt(&flagged, Some("pr_abc123"), "{}")
        .await
        .expect("the request passes through");
    assert!(flag_recorded.lock().expect("lock").is_empty());
}
