#![cfg(test)]

use axum::http::StatusCode;
use betterlite_config::sections::key_access::{KeyGeneration, Settings as KeyAccessSettings};
use serde::Serialize;

use crate::key_rotation_write::token::{CustomKeyPolicy, KeyLengths, SystemRandom, get_new_token};

use super::*;

#[derive(Serialize)]
struct NewKeyFields {
    new_key: String,
}

#[test]
fn production_policy_reads_disable_custom_api_keys() {
    let disabled = KeyAccessSettings {
        disable_custom_api_keys: true,
        key_generation: KeyGeneration::default(),
    };
    let custom = SecretString::from("sk-disabled-custom-key-value");
    assert!(matches!(
        CustomKeyPolicy::check(&disabled, Some(&custom)),
        Err(TokenError::CustomKeyDisabled)
    ));
    CustomKeyPolicy::check(&KeyAccessSettings::default(), Some(&custom)).unwrap();
    CustomKeyPolicy::check(&disabled, None).unwrap();
}

#[test]
fn token_errors_keep_their_http_failures() {
    let forbidden = TokenError::CustomKeyDisabled
        .http_failure()
        .expect("a disabled custom key is a 403");
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);
    let missing = TokenError::MissingPrefix
        .http_failure()
        .expect("a missing prefix is a 400");
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    let short = TokenError::TooShort { minimum: 16 }
        .http_failure()
        .expect("a short key is a 400");
    assert_eq!(short.status, StatusCode::BAD_REQUEST);
    let JsonData::Object(detail) = &short.detail else {
        panic!("the detail is a JSON object");
    };
    assert_eq!(
        detail.get("error"),
        Some(&JsonData::String(
            TokenError::TooShort { minimum: 16 }.to_string()
        ))
    );
    assert!(
        TokenError::GeneratedLength { length: 16 }
            .http_failure()
            .is_none(),
        "a bad length is the route handler's 500"
    );
}

#[test]
fn token_messages_keep_their_requirements_without_litellms_name() {
    let disabled = TokenError::CustomKeyDisabled.to_string();
    let prefix = TokenError::MissingPrefix.to_string();
    let short = TokenError::TooShort { minimum: 16 }.to_string();
    assert_eq!(
        disabled,
        "custom API keys are disabled for this proxy, so the key cannot be supplied by the caller"
    );
    assert_eq!(
        prefix,
        "a new key must start with 'sk-' so it cannot be mistaken for a stored key hash"
    );
    assert_eq!(short, "a new key must be at least 16 characters long");
    assert!(!disabled.to_lowercase().contains("litellm"));
    assert!(!prefix.to_lowercase().contains("litellm"));
    assert!(!short.to_lowercase().contains("litellm"));
}

#[test]
fn system_random_draws_os_entropy() {
    let lengths = KeyLengths {
        minimum_custom_key_length: 16,
        generated_key_length: 16,
    };
    let policy = TestPolicy { allow: true };
    let first = get_new_token(None, &policy, &lengths, &SystemRandom).expect("the first key");
    let second = get_new_token(None, &policy, &lengths, &SystemRandom).expect("the second key");
    assert_ne!(first.expose_secret(), second.expose_secret());
}

async fn run_error<T>(fields: T) -> (RotationError, Recorder)
where
    T: Serialize,
{
    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(fields)
        .run(&recorder)
        .await
        .err()
        .expect("the token check fails");
    (error, recorder)
}

#[tokio::test]
async fn custom_policy_before_prefix_length() {
    let policy_recorder = Recorder::default();
    let policy_error = Run::new()
        .with_data(NewKeyFields {
            new_key: String::from("not-prefixed-key-value"),
        })
        .execute_with(
            &policy_recorder,
            &TestPolicy { allow: false },
            &FixedRandom { byte: 0 },
        )
        .await
        .err()
        .expect("the custom key policy denies the key");
    assert!(matches!(
        policy_error,
        RotationError::Token(TokenError::CustomKeyDisabled)
    ));
    assert_eq!(
        policy_recorder.names(),
        ["output_token_estimates", "batch_limits", "end_user_budget"],
        "the body guards run before the token checks and nothing after them does"
    );

    let (prefix_error, prefix_recorder) = run_error(NewKeyFields {
        new_key: String::from("not-prefixed-key-value"),
    })
    .await;
    assert!(matches!(
        prefix_error,
        RotationError::Token(TokenError::MissingPrefix)
    ));
    assert!(!ran(&prefix_recorder, "update_hook"));

    let (length_error, _) = run_error(NewKeyFields {
        new_key: String::from("sk-short"),
    })
    .await;
    assert!(matches!(
        length_error,
        RotationError::Token(TokenError::TooShort { minimum: 16 })
    ));
}

#[tokio::test]
async fn new_key_prefix_and_length_boundaries() {
    let minimum = format!("sk-{}", "a".repeat(13));
    let recorder = Recorder::default();
    let response = Run::new()
        .with_data(NewKeyFields {
            new_key: minimum.clone(),
        })
        .run(&recorder)
        .await
        .expect("exactly the minimum length rotates");
    assert_eq!(raw_response_key(&response), minimum);
    let data = find_update(&recorder);
    assert_eq!(
        data.get("token"),
        Some(&JsonData::String(hash_token(&minimum))),
        "the caller's key is hashed"
    );
    assert_eq!(
        data.get("key_name"),
        Some(&JsonData::String(abbreviate_api_key(
            &SecretString::from(minimum.clone()),
            16
        )))
    );

    let short = format!("sk-{}", "a".repeat(12));
    let (short_error, _) = run_error(NewKeyFields { new_key: short }).await;
    assert!(matches!(
        short_error,
        RotationError::Token(TokenError::TooShort { minimum: 16 })
    ));

    let (prefix_error, _) = run_error(NewKeyFields {
        new_key: "a".repeat(32),
    })
    .await;
    assert!(matches!(
        prefix_error,
        RotationError::Token(TokenError::MissingPrefix)
    ));
}

#[tokio::test]
async fn generated_secret_length() {
    let recorder = Recorder::default();
    let response = Run::new()
        .run(&recorder)
        .await
        .expect("the default length rotates");
    let expected = format!("sk-{}", zero_bytes(16));
    assert_eq!(raw_response_key(&response), expected);
    assert_eq!(expected.len(), 25);

    let configured_recorder = Recorder::default();
    let mut run = Run::new();
    run.config.generated_key_length = 32;
    let configured_response = run
        .run(&configured_recorder)
        .await
        .expect("the configured length rotates");
    let longer = format!("sk-{}", zero_bytes(32));
    assert_eq!(raw_response_key(&configured_response), longer);
    assert_eq!(longer.len(), 46);

    let seeded_response = Run::new()
        .execute_with(
            &Recorder::default(),
            &TestPolicy { allow: true },
            &FixedRandom { byte: 65 },
        )
        .await
        .expect("a nonzero random byte rotates");
    assert_eq!(
        raw_response_key(&seeded_response),
        format!("sk-{}", URL_SAFE_NO_PAD.encode([65_u8; 16]))
    );
}

#[tokio::test]
async fn rotation_always_sets_key_name() {
    let recorder = Recorder::default();
    let response = Run::new()
        .run(&recorder)
        .await
        .expect("the rotation succeeds");
    let raw = raw_response_key(&response);
    let data = find_update(&recorder);
    let expected = abbreviate_api_key(&SecretString::from(raw.clone()), 16);
    assert_eq!(data.get("key_name"), Some(&JsonData::String(expected)));
    assert!(
        matches!(data.get("key_name"), Some(JsonData::String(name)) if name.starts_with("sk-...")),
        "rotation never consults DISABLE_KEY_NAME"
    );
    assert_eq!(find_queue(&recorder).key, raw);
}
