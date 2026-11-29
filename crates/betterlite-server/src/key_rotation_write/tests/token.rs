#![cfg(test)]

use super::*;

#[tokio::test]
async fn custom_policy_before_prefix_length() {
    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(json!({"new_key": "not-prefixed-key-value"}))
        .execute_with(
            &recorder,
            &TestPolicy { allow: false },
            &FixedRandom { byte: 0 },
        )
        .await
        .err()
        .expect("the custom key policy denies the key");
    assert!(matches!(
        error,
        RotationError::Token(TokenError::CustomKeyDisabled)
    ));
    assert_eq!(
        recorder.names(),
        vec!["output_token_estimates", "batch_limits", "end_user_budget"],
        "the body guards run before the token checks and nothing after them does"
    );

    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(json!({"new_key": "not-prefixed-key-value"}))
        .run(&recorder)
        .await
        .err()
        .expect("the prefix check fails");
    assert!(matches!(
        error,
        RotationError::Token(TokenError::MissingPrefix)
    ));
    assert!(!ran(&recorder, "update_hook"));

    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(json!({"new_key": "sk-short"}))
        .run(&recorder)
        .await
        .err()
        .expect("the length check fails");
    assert!(matches!(
        error,
        RotationError::Token(TokenError::TooShort { minimum: 16 })
    ));
}

#[tokio::test]
async fn new_key_prefix_and_length_boundaries() {
    let minimum = format!("sk-{}", "a".repeat(13));
    let recorder = Recorder::default();
    let response = Run::new()
        .with_data(json!({"new_key": minimum.clone()}))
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
    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(json!({"new_key": short}))
        .run(&recorder)
        .await
        .err()
        .expect("one character under the minimum fails");
    assert!(matches!(
        error,
        RotationError::Token(TokenError::TooShort { minimum: 16 })
    ));

    let recorder = Recorder::default();
    let error = Run::new()
        .with_data(json!({"new_key": "a".repeat(32)}))
        .run(&recorder)
        .await
        .err()
        .expect("a key without the prefix fails");
    assert!(matches!(
        error,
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

    let recorder = Recorder::default();
    let mut run = Run::new();
    run.config.generated_key_length = 32;
    let response = run
        .run(&recorder)
        .await
        .expect("the configured length rotates");
    let longer = format!("sk-{}", zero_bytes(32));
    assert_eq!(raw_response_key(&response), longer);
    assert_eq!(longer.len(), 46);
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
    assert_eq!(find_queue(&recorder).2, raw);
}
