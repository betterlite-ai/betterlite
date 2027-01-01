#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::{CallCredential, read_name};
use crate::search::credentials::ServerCredential;

const PARALLEL: ServerCredential = ServerCredential {
    key_vars: &["PARALLEL_AI_API_KEY", "PARALLEL_API_KEY"],
    base_var: Some("PARALLEL_AI_API_BASE"),
    default_base: Some("https://api.parallel.ai"),
};
const TAVILY: ServerCredential = ServerCredential {
    key_vars: &["TAVILY_API_KEY"],
    base_var: Some("TAVILY_API_BASE"),
    default_base: Some("https://api.tavily.com"),
};
const NO_CALL: CallCredential<'static> = CallCredential {
    api_key: None,
    api_base: None,
};
const CIRCLE_NAME: &str = "oidc/circleci/audience";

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

fn live(
    recording: &Arc<RecordingReader>,
    hosted_keys: Option<Vec<String>>,
    environment: &[(&str, &str)],
) -> LiveSecrets {
    live_with_reader(
        Arc::clone(recording),
        hosted_keys,
        Arc::new(AsyncMutex::new(map(environment))),
    )
}

#[tokio::test]
async fn live_caller_key_reads_no_key_name() {
    let recording = reader(&[("PARALLEL_AI_API_KEY", "sk-server")]);
    let secrets = live(&recording, None, &[]);
    let key = SecretString::from("sk-caller");
    let call = CallCredential {
        api_key: Some(&key),
        api_base: None,
    };
    let mut answers = BTreeMap::new();
    let answered = PARALLEL
        .read_key(&call, &secrets, &mut answers)
        .await
        .unwrap();
    assert!(!answered);
    assert!(answers.is_empty());
    assert!(reads(&recording).is_empty());
}

#[rstest]
#[case::first_answers(
    &[("PARALLEL_AI_API_KEY", "sk-first"), ("PARALLEL_API_KEY", "sk-second")],
    &["PARALLEL_AI_API_KEY"],
    "sk-first"
)]
#[case::second_answers(
    &[("PARALLEL_API_KEY", "sk-second")],
    &["PARALLEL_AI_API_KEY", "PARALLEL_API_KEY"],
    "sk-second"
)]
#[case::empty_first_moves_on(
    &[("PARALLEL_AI_API_KEY", ""), ("PARALLEL_API_KEY", "sk-second")],
    &["PARALLEL_AI_API_KEY", "PARALLEL_API_KEY"],
    "sk-second"
)]
#[case::boolean_first_moves_on(
    &[("PARALLEL_AI_API_KEY", "True"), ("PARALLEL_API_KEY", "sk-second")],
    &["PARALLEL_AI_API_KEY", "PARALLEL_API_KEY"],
    "sk-second"
)]
#[tokio::test]
async fn live_key_walk_stops_at_the_first_answer(
    #[case] manager: &[(&str, &str)],
    #[case] asked: &[&str],
    #[case] key: &str,
) {
    let recording = reader(manager);
    let secrets = live(&recording, None, &[]);
    let mut answers = BTreeMap::new();
    let answered = PARALLEL
        .read_key(&NO_CALL, &secrets, &mut answers)
        .await
        .unwrap();
    assert!(answered);
    assert_eq!(answers, map(&[("PARALLEL_AI_API_KEY", key)]));
    assert_eq!(reads(&recording), asked);
}

#[rstest]
#[case::empty("")]
#[case::boolean("False")]
#[tokio::test]
async fn live_map_skips_unusable_keys(#[case] primary: &str) {
    let recording = reader(&[("PARALLEL_API_KEY", "fallback")]);
    let secrets = live(
        &recording,
        Some(vec!["PARALLEL_API_KEY".to_owned()]),
        &[("PARALLEL_AI_API_KEY", primary)],
    );
    let mut answers = BTreeMap::new();
    assert!(
        PARALLEL
            .read_key(&NO_CALL, &secrets, &mut answers)
            .await
            .unwrap()
    );
    assert_eq!(answers, map(&[("PARALLEL_AI_API_KEY", "fallback")]));
    assert_eq!(reads(&recording), ["PARALLEL_API_KEY"]);
}

#[tokio::test]
async fn live_empty_caller_key_walks_the_names() {
    let recording = reader(&[]);
    let secrets = live(&recording, None, &[]);
    let key = SecretString::from("");
    let call = CallCredential {
        api_key: Some(&key),
        api_base: None,
    };
    let mut answers = BTreeMap::new();
    let answered = PARALLEL
        .read_key(&call, &secrets, &mut answers)
        .await
        .unwrap();
    assert!(!answered);
    assert!(answers.is_empty());
    assert_eq!(
        reads(&recording),
        ["PARALLEL_AI_API_KEY", "PARALLEL_API_KEY"]
    );
}

#[rstest]
#[case::unset_base(None, false, &["TAVILY_API_BASE"])]
#[case::empty_base(Some(""), false, &["TAVILY_API_BASE"])]
#[case::caller_base_meets_a_server_key(Some("https://api.tavily.com"), true, &["TAVILY_API_BASE"])]
#[case::caller_base_with_a_caller_key(Some("https://api.tavily.com"), false, &[])]
#[tokio::test]
async fn live_base_is_read_where_litellm_reads_it(
    #[case] api_base: Option<&str>,
    #[case] server_key: bool,
    #[case] asked: &[&str],
) {
    let recording = reader(&[("TAVILY_API_BASE", "https://vault.example")]);
    let secrets = live(&recording, None, &[]);
    let call = CallCredential {
        api_key: None,
        api_base,
    };
    let mut answers = BTreeMap::new();
    let answered = TAVILY
        .read_base(&call, server_key, &secrets, &mut answers)
        .await
        .unwrap();
    assert_eq!(answered, !asked.is_empty());
    assert_eq!(reads(&recording), asked);
    assert_eq!(answers.len(), asked.len());
}

#[tokio::test]
async fn live_hosted_key_comes_from_the_reader_and_the_base_from_the_map() {
    let recording = reader(&[
        ("TAVILY_API_KEY", "sk-vault"),
        ("TAVILY_API_BASE", "https://vault.example"),
    ]);
    let secrets = live(
        &recording,
        Some(vec!["TAVILY_API_KEY".to_owned()]),
        &[
            ("TAVILY_API_KEY", "sk-map"),
            ("TAVILY_API_BASE", "https://map.example"),
        ],
    );
    let mut answers = BTreeMap::new();
    let server_key = TAVILY
        .read_key(&NO_CALL, &secrets, &mut answers)
        .await
        .unwrap();
    let base_answered = TAVILY
        .read_base(&NO_CALL, server_key, &secrets, &mut answers)
        .await
        .unwrap();
    assert!(server_key);
    assert!(base_answered);
    assert_eq!(
        answers,
        map(&[
            ("TAVILY_API_KEY", "sk-vault"),
            ("TAVILY_API_BASE", "https://map.example"),
        ])
    );
    assert_eq!(reads(&recording), ["TAVILY_API_KEY"]);
}

#[tokio::test]
async fn live_lookup_failure_names_the_variable() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    };
    let circle = ServerCredential {
        key_vars: &[CIRCLE_NAME],
        base_var: None,
        default_base: None,
    };
    let mut answers = BTreeMap::new();
    let failure = circle
        .read_key(&NO_CALL, &secrets, &mut answers)
        .await
        .unwrap_err();
    assert_eq!(failure.name, CIRCLE_NAME);
    assert!(matches!(
        failure.source,
        SecretLookupError::CircleCiTokenMissing
    ));
    assert!(failure.to_string().contains(CIRCLE_NAME));
    let named = read_name(&secrets, CIRCLE_NAME, &mut answers)
        .await
        .unwrap_err();
    assert_eq!(named.name, CIRCLE_NAME);
    assert!(answers.is_empty());
}

#[tokio::test]
async fn live_key_walk_failure_names_the_name_that_failed() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    };
    let walk = ServerCredential {
        key_vars: &["UNSET_SEARCH_API_KEY", CIRCLE_NAME],
        base_var: None,
        default_base: None,
    };
    let mut answers = BTreeMap::new();
    let failure = walk
        .read_key(&NO_CALL, &secrets, &mut answers)
        .await
        .unwrap_err();
    assert_eq!(failure.name, CIRCLE_NAME);
    assert!(failure.to_string().contains(CIRCLE_NAME));
    assert!(!failure.to_string().contains("UNSET_SEARCH_API_KEY"));
    assert!(answers.is_empty());
}

#[tokio::test]
async fn live_read_name_drops_an_unset_or_empty_answer() {
    let recording = reader(&[("TAVILY_API_BASE", "")]);
    let secrets = live(&recording, None, &[]);
    let mut answers = BTreeMap::new();
    let empty = read_name(&secrets, "TAVILY_API_BASE", &mut answers)
        .await
        .unwrap();
    let unset = read_name(&secrets, "TAVILY_API_KEY", &mut answers)
        .await
        .unwrap();
    assert!(!empty);
    assert!(!unset);
    assert!(answers.is_empty());
}
