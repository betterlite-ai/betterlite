use std::sync::{Arc, PoisonError};

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;

use super::support::{
    Recorded, environment_key, fake_clock, json, logger, params, replying, request,
};
use crate::humanloop::logger::{ChatCompletionPrompt, HumanloopError};
use crate::humanloop::settings::API_KEY_VARIABLE;

const HEADER: &str = "X-Api-Key";
const PROMPT_BODY: &str =
    r#"{"model": "gpt-4o", "template": [{"role":"system","content":"Hello"}]}"#;

fn answer(reader: &RecordingReader, value: &str) {
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(API_KEY_VARIABLE.to_owned(), value.to_owned());
}

fn vault(value: &str) -> (Arc<RecordingReader>, LiveSecrets) {
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, value);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![API_KEY_VARIABLE.to_owned()]),
        Arc::default(),
    );
    (reader, secrets)
}

fn reads(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn sent_keys(recorded: &Recorded) -> Vec<Option<String>> {
    recorded
        .lock()
        .expect("lock")
        .iter()
        .map(|fetch| fetch.headers.get(HEADER).cloned())
        .collect()
}

#[tokio::test]
async fn live_key_a_manager_held_key_reaches_the_fetch() {
    let clock = fake_clock();
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let (reader, secrets) = vault("hl-vault-key");
    let logger = logger(transport, &clock, secrets, None);
    let dynamic = json("{}");
    logger
        .get_chat_completion_prompt(request(Some("pr_abc123"), None, &dynamic))
        .await
        .expect("the prompt compiles");
    assert_eq!(sent_keys(&recorded), vec![Some("hl-vault-key".to_owned())]);
    assert_eq!(reads(&reader), vec![API_KEY_VARIABLE]);
}

#[tokio::test]
async fn live_key_a_changed_answer_reaches_the_next_prompt() {
    let clock = fake_clock();
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let (reader, secrets) = vault("hl-vault-key");
    let logger = logger(transport, &clock, secrets, None);
    let dynamic = json("{}");
    logger
        .get_chat_completion_prompt(request(Some("pr_abc123"), None, &dynamic))
        .await
        .expect("the first prompt compiles");
    answer(&reader, "hl-rotated-key");
    logger
        .get_chat_completion_prompt(request(Some("pr_second"), None, &dynamic))
        .await
        .expect("the second prompt compiles");
    assert_eq!(
        sent_keys(&recorded),
        vec![
            Some("hl-vault-key".to_owned()),
            Some("hl-rotated-key".to_owned())
        ]
    );
    assert_eq!(reads(&reader), vec![API_KEY_VARIABLE, API_KEY_VARIABLE]);
}

#[tokio::test]
async fn live_key_a_dynamic_key_records_no_read() {
    let clock = fake_clock();
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let (reader, secrets) = vault("hl-vault-key");
    let logger = logger(transport, &clock, secrets, None);
    let dynamic = json(r#"{"humanloop_api_key": "request-key"}"#);
    logger
        .get_chat_completion_prompt(request(Some("pr_abc123"), None, &dynamic))
        .await
        .expect("the prompt compiles");
    assert_eq!(sent_keys(&recorded), vec![Some("request-key".to_owned())]);
    assert!(reads(&reader).is_empty());
}

#[tokio::test]
async fn live_key_removing_the_key_bypasses_a_cached_prompt() {
    let clock = fake_clock();
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let secrets = environment_key(Some("hl-key"));
    let environment = Arc::clone(&secrets.environment);
    let logger = logger(transport, &clock, secrets, None);
    let dynamic = json(r#"{"humanloop_api_key": ""}"#);
    let first = logger
        .get_chat_completion_prompt(request(Some("pr_cached"), None, &dynamic))
        .await
        .unwrap();
    assert_eq!(first.model, "gpt-4o");
    environment.lock().await.remove(API_KEY_VARIABLE);
    let second = logger
        .get_chat_completion_prompt(request(Some("pr_cached"), None, &dynamic))
        .await
        .unwrap();
    assert_eq!(second.model, "humanloop/gpt-3.5");
    assert_eq!(sent_keys(&recorded), vec![Some("hl-key".to_owned())]);
}

#[tokio::test]
async fn live_key_no_key_anywhere_passes_the_messages_through() {
    let clock = fake_clock();
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = logger(transport, &clock, environment_key(None), None);
    let dynamic = json("{}");
    let outcome = logger
        .get_chat_completion_prompt(request(Some("pr_abc123"), None, &dynamic))
        .await
        .expect("the messages pass through");
    assert_eq!(
        outcome,
        ChatCompletionPrompt {
            model: "humanloop/gpt-3.5".to_owned(),
            messages: vec![json(r#"{"role": "user", "content": "caller message"}"#)],
            non_default_params: params(r#"{"temperature": 0.9, "top_p": 0.5}"#),
        }
    );
    assert!(recorded.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn live_key_a_missing_prompt_id_reads_the_key_first() {
    let clock = fake_clock();
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let (reader, secrets) = vault("hl-vault-key");
    let logger = logger(transport, &clock, secrets, None);
    let dynamic = json("{}");
    let error = logger
        .get_chat_completion_prompt(request(None, None, &dynamic))
        .await
        .expect_err("prompt_id is required");
    assert!(matches!(error, HumanloopError::MissingPromptId));
    assert_eq!(reads(&reader), vec![API_KEY_VARIABLE]);
    assert!(recorded.lock().expect("lock").is_empty());
}

#[rstest]
#[case::empty_text_is_a_key("", Some(""))]
#[case::a_boolean_is_no_key("true", None)]
#[tokio::test]
async fn live_key_the_map_value_decides_the_fetch(#[case] value: &str, #[case] sent: Option<&str>) {
    let clock = fake_clock();
    let (transport, recorded) = replying(200, PROMPT_BODY);
    let logger = logger(transport, &clock, environment_key(Some(value)), None);
    let dynamic = json("{}");
    logger
        .get_chat_completion_prompt(request(Some("pr_abc123"), None, &dynamic))
        .await
        .expect("the call answers");
    let expected: Vec<Option<String>> = sent.map(|key| Some(key.to_owned())).into_iter().collect();
    assert_eq!(sent_keys(&recorded), expected);
}
